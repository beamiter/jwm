//! The viewer's untrusted codec runs in the executable's worker mode.
use super::{
    ByteLease, DecodedImage, PREFETCH_IMAGE_BYTES, PREFETCH_WORKING_BYTES, PreparedImage,
    PreparedPixels,
    crop::{CropPlan, MAX_EXPORT_BYTES},
    decode_source, prepare_image, prepare_surface_pixels,
};
use super::{open_image_file, verify_image_source};
use jwm_content_core::FileVersion;
use jwm_content_image::disk_cache::MAX_RASTER_BYTES;
#[cfg(not(test))]
use jwm_content_image::disk_cache::RasterCache;
use jwm_content_image::jpeg_batch_wire::BatchPlan;
use jwm_content_image::jpeg_fd::{self, JpegRect};
use jwm_content_image::region_credit::ByteBudget;
use jwm_content_image::{
    IMAGE_PREVIEW_BYTE_LIMIT, ImageSamples, PreviewFormat, SampleLayout, decode_viewer_samples,
    decode_viewer_thumbnail,
};
use jwm_content_metadata::PhotoMetadata;
use std::{
    fs::File,
    io::{self, Read, Seek, Write},
    os::fd::{AsRawFd, FromRawFd},
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitCode, ExitStatus, Stdio},
    ptr::NonNull,
    sync::{
        LazyLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

const WORKER_OPTION: &str = "--isolated-image-decode";
const IMAGE: &[u8; 4] = b"IMG1";
const METADATA: &[u8; 4] = b"MET1";
const TIFF_SOURCE: &[u8; 4] = b"TIF1";
const JPEG_SOURCE: &[u8; 4] = b"JPS1";
const ERROR: &[u8; 4] = b"ERR1";
const GRAY: &[u8; 4] = b"RAW1";
const GRAY_ALPHA: &[u8; 4] = b"RAW2";
const RGB: &[u8; 4] = b"RAW3";
const RGBA: &[u8; 4] = b"RAW4";
const MAX_ERROR_BYTES: usize = 1024;
const MAX_METADATA_BYTES: usize = 4096;
const FULL_PIXEL_BYTES: u64 = 256 * 1024 * 1024;
const HEADER_BYTES: u64 = 12;
const MAX_WORKERS: usize = 8;
const BACKGROUND_WORKERS: usize = 6;
const THUMBNAIL_EDGE: u32 = 192;
const PREVIEW_EDGE: u32 = 1440;
static ACTIVE_WORKERS: AtomicUsize = AtomicUsize::new(0);
// The codec's entire address-space ceiling is charged, not an optimistic
// estimate from compressed size or the output rectangle. This admits one
// TIFF or sequential JPEG probe/decode across all Viewer instances in this process.
const TIFF_CODEC_BYTES: u64 = 256 * 1024 * 1024;
static TIFF_CODEC_CREDIT: LazyLock<ByteBudget> =
    LazyLock::new(|| ByteBudget::new(TIFF_CODEC_BYTES));

#[derive(Clone, Copy, PartialEq)]
enum Purpose {
    Display,
    CacheSamples,
    Thumbnail,
    Preview,
    Metadata,
    Crop(CropPlan),
    Region(super::region::Plan),
    TiffProbe,
    TiffRegion(super::region::Plan),
    JpegProbe,
    JpegBatch(u64),
}

impl Purpose {
    fn fitted_edge(self) -> Option<u32> {
        match self {
            Self::Thumbnail => Some(THUMBNAIL_EDGE),
            Self::Preview => Some(PREVIEW_EDGE),
            _ => None,
        }
    }

    fn is_tiff(self) -> bool {
        matches!(self, Self::TiffProbe | Self::TiffRegion(_))
    }

    fn is_jpeg(self) -> bool {
        matches!(self, Self::JpegProbe | Self::JpegBatch(_))
    }

    fn tiff_packet_credit(self) -> Option<u64> {
        if !self.is_tiff() || matches!(self, Self::TiffRegion(plan) if !plan.valid()) {
            return None;
        }
        Some(HEADER_BYTES + self.output_bytes(None).max(MAX_ERROR_BYTES as u64))
    }

    fn output_bytes(self, budget: Option<u64>) -> u64 {
        if let Self::Region(plan) | Self::TiffRegion(plan) = self {
            let (w, h) = plan.dimensions();
            return u64::from(w) * u64::from(h) * 4;
        }
        if let Self::Crop(plan) = self {
            let (width, height) = plan.dimensions();
            return u64::from(width) * u64::from(height) * 4;
        }
        if let Some(edge) = self.fitted_edge() {
            return u64::from(edge).pow(2) * 4;
        }
        if self == Self::TiffProbe {
            return 8;
        }
        if self == Self::JpegProbe {
            return 0;
        }
        if let Self::JpegBatch(bytes) = self {
            return bytes.saturating_sub(HEADER_BYTES);
        }
        if self == Self::Metadata {
            return MAX_METADATA_BYTES as u64;
        }
        budget.map_or(FULL_PIXEL_BYTES, |bytes| {
            (bytes / 2).min(PREFETCH_IMAGE_BYTES)
        })
    }
}

pub(super) fn metadata(
    path: &Path,
    expected: FileVersion,
    cancelled: &AtomicBool,
) -> Result<PhotoMetadata, String> {
    if cancelled.load(Ordering::Relaxed) {
        return Err("已取消读取图片信息。".into());
    }
    let (source, version) = open_image_file(path)?;
    if version != expected {
        return Err(super::CHANGED_IMAGE.into());
    }
    let info = metadata_from_source(&source, version, cancelled)?;
    verify_image_source(&source, path, version)?;
    Ok(info)
}

pub(super) fn metadata_from_source(
    source: &File,
    version: FileVersion,
    cancelled: &AtomicBool,
) -> Result<PhotoMetadata, String> {
    if cancelled.load(Ordering::Relaxed) {
        return Err("已取消读取图片信息。".into());
    }
    if FileVersion::from(&source.metadata().map_err(|error| error.to_string())?) != version {
        return Err(super::CHANGED_IMAGE.into());
    }
    #[cfg(not(test))]
    let Frame::Metadata(info) = decode_isolated(
        source,
        std::ffi::OsStr::new(""),
        None,
        Purpose::Metadata,
        cancelled,
    )?
    else {
        return Err("图片解码器返回了意外的详细信息格式。".into());
    };
    #[cfg(test)]
    let info = jwm_content_metadata::inspect_image(source, version.byte_len())
        .map_err(|error| error.to_string())?;
    if cancelled.load(Ordering::Relaxed) {
        return Err("已取消读取图片信息。".into());
    }
    Ok(info)
}

pub(super) fn region(
    source: &File,
    plan: super::region::Plan,
    cancelled: &AtomicBool,
) -> Result<PreparedImage, String> {
    region_credited(source, plan, cancelled, None)
}

// Includes the child pixel Vec, input row, and published memfd bytes. Does
// not charge allocator overhead, code mappings, or the Cairo canvas itself.
pub(super) fn region_credit_cost(plan: super::region::Plan) -> Option<[u64; 3]> {
    if !plan.valid() {
        return None;
    }
    let rgba = Purpose::Region(plan).output_bytes(None);
    Some([rgba, u64::from(plan.width) * 4 + 4096, rgba + HEADER_BYTES])
}

pub(super) fn region_credited(
    source: &File,
    plan: super::region::Plan,
    cancelled: &AtomicBool,
    credit: Option<ByteLease>,
) -> Result<PreparedImage, String> {
    if cancelled.load(Ordering::Relaxed) {
        return Err("Region cancelled".into());
    }
    let cost = region_credit_cost(plan).ok_or("Region plan invalid")?;
    if credit
        .as_ref()
        .is_some_and(|lease| lease.bytes() < cost.into_iter().sum::<u64>())
    {
        return Err("Region job exceeded reserved bytes".into());
    }
    #[cfg(not(test))]
    {
        match decode_isolated_credited(
            source,
            std::ffi::OsStr::new(""),
            None,
            Purpose::Region(plan),
            cancelled,
            credit,
        )? {
            Frame::Cairo(image) => Ok(image),
            _ => Err("Region decoder layout invalid".into()),
        }
    }
    #[cfg(test)]
    {
        let mut image = super::region::read_cairo_with_len(
            source,
            plan,
            1024 * 1024,
            cancelled,
            source.metadata().map_err(|e| e.to_string())?.len(),
        )?;
        if let Some(mut credit) = credit {
            let retained = credit
                .split_off(image.pixels.as_ref().len() as u64 + HEADER_BYTES)
                .ok_or("Region output exceeded reserved bytes")?;
            image.pixels = PreparedPixels::Charged(Box::new((image.pixels, retained)));
        }
        Ok(image)
    }
}

fn overview(
    source: File,
    path: &Path,
    version: FileVersion,
    cancelled: &AtomicBool,
) -> Result<(PreparedImage, FileVersion), String> {
    let header = super::region::Header::probe(&source)?.ok_or("Region format changed")?;
    let mut image = region(&source, header.overview(), cancelled)?;
    verify_image_source(&source, path, version)?;
    image.region = Some(Box::new(super::region::Source {
        file: std::sync::Arc::new(source),
        path: path.to_owned(),
        version,
        geometry: super::region::Geometry::Raster(header),
    }));
    Ok((image, version))
}
#[cfg(not(test))]
pub(super) fn crop(
    source: &File,
    extension: &std::ffi::OsStr,
    plan: CropPlan,
    cancelled: &AtomicBool,
) -> Result<ImageSamples, String> {
    if !plan.valid() {
        return Err("裁剪范围超过 1600 万像素。".into());
    }
    let frame = decode_isolated(source, extension, None, Purpose::Crop(plan), cancelled)?;
    match frame {
        Frame::Samples(samples)
            if samples.layout == SampleLayout::Rgba
                && (samples.width, samples.height) == plan.dimensions() =>
        {
            Ok(samples)
        }
        _ => Err("图片解码器返回了无效的裁剪区域。".into()),
    }
}

#[cfg(test)]
pub(super) fn crop(
    source: &File,
    extension: &std::ffi::OsStr,
    plan: CropPlan,
    cancelled: &AtomicBool,
) -> Result<ImageSamples, String> {
    if cancelled.load(Ordering::Relaxed) {
        return Err("裁剪导出已取消。".into());
    }
    if super::region::Header::probe(source)
        .ok()
        .flatten()
        .is_some()
    {
        return region_crop(
            source,
            plan,
            cancelled,
            source.metadata().map_err(|e| e.to_string())?.len(),
        );
    }
    plan.apply(&decode_source(
        source,
        image::ImageFormat::from_extension(extension),
        None,
    )?)
}

fn region_crop(
    source: &File,
    plan: CropPlan,
    cancelled: &AtomicBool,
    file_len: u64,
) -> Result<ImageSamples, String> {
    if !plan.valid() {
        return Err("Crop bounds invalid".into());
    }
    let p = plan.pixels;
    let decoded = super::region::read_with_len(
        source,
        super::region::Plan {
            x: p.x,
            y: p.y,
            width: p.width,
            height: p.height,
            step: 1,
        },
        16 * 1024 * 1024,
        cancelled,
        file_len,
    )?;
    let image = image::DynamicImage::ImageRgba8(
        image::RgbaImage::from_raw(decoded.width, decoded.height, decoded.pixels)
            .ok_or("Region crop pixels invalid")?,
    );
    CropPlan {
        pixels: super::crop::Pixels {
            x: 0,
            y: 0,
            width: p.width,
            height: p.height,
        },
        ..plan
    }
    .apply(&image)
}

struct WorkerSlot {
    // Kept alongside the global worker slot until wait/reap completes.
    _codec: Option<ByteLease>,
}

impl WorkerSlot {
    fn acquire(background: bool) -> Result<Self, String> {
        Self::acquire_with_codec(background, None)
    }

    fn acquire_with_codec(background: bool, codec: Option<ByteLease>) -> Result<Self, String> {
        let limit = if background {
            BACKGROUND_WORKERS
        } else {
            MAX_WORKERS
        };
        #[allow(
            deprecated,
            reason = "MSRV 1.92 predates AtomicUsize::try_update (1.95); preserve the bounded atomic update"
        )]
        let acquired = ACTIVE_WORKERS.fetch_update(Ordering::AcqRel, Ordering::Acquire, |active| {
            (active < limit).then_some(active + 1)
        });
        acquired
            .map(|_| Self { _codec: codec })
            .map_err(|_| "图片解码器繁忙，请稍后重试。".into())
    }
}

impl Drop for WorkerSlot {
    fn drop(&mut self) {
        ACTIVE_WORKERS.fetch_sub(1, Ordering::Release);
    }
}

// Preserve the existing successful full-image path. Only an explicit ordinary
// open of a classic TIFF may recover a failed full decode as a navigation-only
// source. Capture, thumbnail, crop and prefetch never use this fallback.
pub(super) fn load_for_view(
    path: &Path,
    expected: Option<FileVersion>,
    cancelled: &AtomicBool,
) -> Result<(super::LoadPresentation, FileVersion), String> {
    let ordinary = |version| {
        decode_for_view(path, None, version, cancelled)
            .map(|(image, version)| (super::LoadPresentation::Pixels(image), version))
    };
    let extension = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let tiff = extension.eq_ignore_ascii_case("tif") || extension.eq_ignore_ascii_case("tiff");
    let jpeg = extension.eq_ignore_ascii_case("jpg") || extension.eq_ignore_ascii_case("jpeg");
    if expected.is_some() || (!tiff && !jpeg) {
        return ordinary(expected);
    }
    let (file, version) = open_image_file(path)?;
    let mut magic = [0; 4];
    if file.read_exact_at(&mut magic, 0).is_err()
        || !(tiff && matches!(&magic, b"II\x2a\x00" | b"MM\x00\x2a")
            || jpeg && magic.starts_with(&[0xff, 0xd8, 0xff]))
    {
        return ordinary(Some(version));
    }
    let original_error = match ordinary(Some(version)) {
        Ok(image) => return Ok(image),
        Err(error) => error,
    };
    verify_image_source(&file, path, version)?;
    if cancelled.load(Ordering::Relaxed) {
        return Err("已取消图片解码。".into());
    }
    let geometry = if jpeg {
        match jpeg_source_info(&file, cancelled) {
            Ok((w, h)) if u64::from(w) * u64::from(h) > 64 * 1024 * 1024 => {
                super::region::Geometry::JpegSequential(w, h)
            }
            _ => return Err(original_error),
        }
    } else {
        match tiff_source_info(&file, cancelled) {
            Ok(info) if u64::from(info.width) * u64::from(info.height) > 16 * 1024 * 1024 => {
                super::region::Geometry::Tiff(info)
            }
            _ => return Err(original_error),
        }
    };
    verify_image_source(&file, path, version)?;
    if cancelled.load(Ordering::Relaxed) {
        return Err("已取消图片解码。".into());
    }
    Ok((
        super::LoadPresentation::RegionsOnly(Box::new(super::region::Source {
            file: std::sync::Arc::new(file),
            path: path.to_owned(),
            version,
            geometry,
        })),
        version,
    ))
}

#[cfg(not(test))]
fn jpeg_source_info(source: &File, cancelled: &AtomicBool) -> Result<(u32, u32), String> {
    match decode_isolated(
        source,
        std::ffi::OsStr::new(""),
        None,
        Purpose::JpegProbe,
        cancelled,
    )? {
        Frame::JpegSource(size) => Ok(size),
        _ => Err("JPEG probe layout invalid".into()),
    }
}

#[cfg(test)]
fn jpeg_source_info(source: &File, cancelled: &AtomicBool) -> Result<(u32, u32), String> {
    jpeg_fd::probe_jpeg_fd(
        source,
        source.metadata().map_err(|e| e.to_string())?.len(),
        cancelled,
    )
    .map_err(|e| format!("JPEG source refused: {e:?}"))
}

pub(super) fn jpeg_batch_plan(
    size: (u32, u32),
    regions: &[super::region::Plan],
) -> Option<BatchPlan> {
    if regions.iter().any(|p| p.step != 1 || !p.valid()) {
        return None;
    }
    let plan = BatchPlan::new(
        size,
        1,
        regions
            .iter()
            .map(|p| JpegRect {
                x: p.x,
                y: p.y,
                width: p.width,
                height: p.height,
            })
            .collect(),
    )?;
    (plan.argument().len() <= 2048).then_some(plan)
}

// The scaled route is only a whole-image 1/8 DCT preview of an oversized
// admitted source, with the existing packet and codec ceilings. Arbitrary
// scaled region requests are still rejected in both parent and child.
pub(super) fn jpeg_overview_plan(size: (u32, u32)) -> Option<BatchPlan> {
    if u64::from(size.0) * u64::from(size.1) <= 64 * 1024 * 1024 {
        return None;
    }
    BatchPlan::new(
        size,
        8,
        vec![JpegRect {
            x: 0,
            y: 0,
            width: size.0.div_ceil(8),
            height: size.1.div_ceil(8),
        }],
    )
}

fn admitted_jpeg_batch(plan: &BatchPlan) -> bool {
    plan.denominator() == 1 || jpeg_overview_plan(plan.size()).as_ref() == Some(plan)
}

pub(super) fn jpeg_overview(
    source: &super::region::Source,
    cancelled: &AtomicBool,
    deadline: Instant,
) -> Result<PreparedImage, String> {
    let super::region::Geometry::JpegSequential(w, h) = source.geometry else {
        return Err("不是 JPEG 分区源。".into());
    };
    let plan = jpeg_overview_plan((w, h)).ok_or("JPEG 整图预览超出预算。")?;
    let check = || {
        if cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline {
            return Err("整图预览已取消或超时。".into());
        }
        verify_image_source(&source.file, &source.path, source.version)
    };
    check()?;
    #[cfg(not(test))]
    let mut images = jpeg_batch_images(decode_isolated_request(
        &source.file,
        std::ffi::OsStr::new(""),
        None,
        Purpose::JpegBatch(plan.packet_bytes() as u64),
        cancelled,
        None,
        DecodeRequest {
            overall: Some(deadline),
            jpeg: Some(&plan),
        },
    )?)?;
    #[cfg(test)]
    let mut images = jpeg_regions(&source.file, &plan, cancelled)?;
    check()?;
    if images.len() != 1 {
        return Err("JPEG 整图预览结果无效。".into());
    }
    let image = images.pop().unwrap();
    if (image.width, image.height) != (w.div_ceil(8), h.div_ceil(8)) {
        return Err("JPEG 整图预览尺寸无效。".into());
    }
    Ok(image)
}

#[cfg(not(test))]
pub(super) fn jpeg_regions(
    source: &File,
    plan: &BatchPlan,
    cancelled: &AtomicBool,
) -> Result<Vec<PreparedImage>, String> {
    jpeg_batch_images(decode_isolated_request(
        source,
        std::ffi::OsStr::new(""),
        None,
        Purpose::JpegBatch(plan.packet_bytes() as u64),
        cancelled,
        None,
        DecodeRequest {
            overall: None,
            jpeg: Some(plan),
        },
    )?)
}

fn jpeg_batch_images(frame: Frame) -> Result<Vec<PreparedImage>, String> {
    match frame {
        Frame::JpegBatch(images) => Ok(images),
        _ => Err("JPEG region layout invalid".into()),
    }
}

#[cfg(test)]
pub(super) fn jpeg_regions(
    source: &File,
    plan: &BatchPlan,
    cancelled: &AtomicBool,
) -> Result<Vec<PreparedImage>, String> {
    let packet = plan.packet_bytes() as u64;
    let mut credit =
        super::tiles::reserve_tiff_packet(packet * 3).ok_or("JPEG region output budget busy")?;
    let _codec = TIFF_CODEC_CREDIT
        .reserve(&[TIFF_CODEC_BYTES])
        .ok_or("JPEG codec budget busy")?;
    let wire = jpeg_decode_wire(
        source,
        source.metadata().map_err(|e| e.to_string())?.len(),
        plan.clone(),
        cancelled,
    )?;
    let mut output = output_file().map_err(|e| e.to_string())?;
    wire.plan
        .write_packet(&mut output, &wire.regions)
        .map_err(|e| e.to_string())?;
    seal_output(&output).map_err(|e| e.to_string())?;
    output.rewind().map_err(|e| e.to_string())?;
    jpeg_batch_images(Frame::JpegBatch(read_jpeg_batch(
        &mut output,
        packet,
        &wire.plan,
        &mut credit,
    )?))
}

#[cfg(not(test))]
fn tiff_source_info(
    source: &File,
    cancelled: &AtomicBool,
) -> Result<jwm_tiff_region::SourceInfo, String> {
    match decode_isolated(
        source,
        std::ffi::OsStr::new(""),
        None,
        Purpose::TiffProbe,
        cancelled,
    )? {
        Frame::TiffSource(info) => Ok(info),
        _ => Err("TIFF probe layout invalid".into()),
    }
}
#[cfg(test)]
fn tiff_source_info(
    source: &File,
    cancelled: &AtomicBool,
) -> Result<jwm_tiff_region::SourceInfo, String> {
    jwm_tiff_region::probe(
        source,
        source.metadata().map_err(|e| e.to_string())?.len(),
        cancelled,
    )
    .map_err(tiff_error)
}

#[cfg(not(test))]
pub(super) fn tiff_region(
    source: &File,
    plan: super::region::Plan,
    cancelled: &AtomicBool,
) -> Result<PreparedImage, String> {
    match decode_isolated(
        source,
        std::ffi::OsStr::new(""),
        None,
        Purpose::TiffRegion(plan),
        cancelled,
    )? {
        Frame::Cairo(image) => Ok(image),
        _ => Err("TIFF region layout invalid".into()),
    }
}
#[cfg(test)]
pub(super) fn tiff_region(
    source: &File,
    plan: super::region::Plan,
    cancelled: &AtomicBool,
) -> Result<PreparedImage, String> {
    let packet = Purpose::TiffRegion(plan)
        .tiff_packet_credit()
        .ok_or("TIFF region plan invalid")?;
    let mut credit =
        super::tiles::reserve_tiff_packet(packet).ok_or("TIFF region output budget busy")?;
    let _codec = TIFF_CODEC_CREDIT
        .reserve(&[TIFF_CODEC_BYTES])
        .ok_or("TIFF codec budget busy")?;
    let pixels = jwm_tiff_region::read_region(
        source,
        source.metadata().map_err(|e| e.to_string())?.len(),
        jwm_tiff_region::Region {
            x: plan.x,
            y: plan.y,
            width: plan.width,
            height: plan.height,
            step: plan.step,
        },
        cancelled,
    )
    .map_err(tiff_error)?;
    let mut image = prepare_surface_pixels(DecodedImage {
        width: pixels.width,
        height: pixels.height,
        pixels: pixels.rgba,
    });
    let retained = credit
        .split_off(image.pixels.as_ref().len() as u64 + HEADER_BYTES)
        .ok_or("TIFF region output exceeded reserved bytes")?;
    image.pixels = PreparedPixels::Charged(Box::new((image.pixels, retained)));
    Ok(image)
}

/// Complete a sampled fit image on the caller's background thread.
pub(super) fn tiff_overview(
    source: &super::region::Source,
    cancelled: &AtomicBool,
    deadline: Instant,
) -> Result<PreparedImage, String> {
    let super::region::Geometry::Tiff(info) = source.geometry else {
        return Err("不是 TIFF 分区源。".into());
    };
    let plan = jwm_tiff_region::plan_overview(info).map_err(tiff_error)?;
    let (width, height) = plan.dimensions();
    let bytes = u64::from(width) * u64::from(height) * 4;
    let check = || {
        if cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline {
            return Err("整图预览已取消或超时。".into());
        }
        verify_image_source(&source.file, &source.path, source.version)
    };
    check()?;
    let credit =
        super::tiles::reserve_tiff_packet(bytes).ok_or("TIFF region output budget busy")?;
    let mut pixels = vec![0; bytes as usize];
    for part in plan.chunks() {
        check()?;
        let region = super::region::Plan {
            x: part.x,
            y: part.y,
            width: part.width,
            height: part.height,
            step: part.step,
        };
        #[cfg(not(test))]
        let Frame::Cairo(image) = decode_isolated_until(
            &source.file,
            std::ffi::OsStr::new(""),
            None,
            Purpose::TiffRegion(region),
            cancelled,
            None,
            Some(deadline),
        )?
        else {
            return Err("TIFF region layout invalid".into());
        };
        #[cfg(test)]
        let image = tiff_region(&source.file, region, cancelled)?;
        check()?;
        let (w, h) = region.dimensions();
        let data = image.pixels.as_ref();
        if (image.width, image.height) != (w, h) || data.len() != (w * h * 4) as usize {
            return Err("TIFF region reply geometry invalid".into());
        }
        for row in 0..h {
            let dst =
                (((region.y / region.step + row) * width + region.x / region.step) * 4) as usize;
            let src = (row * w * 4) as usize;
            pixels[dst..dst + (w * 4) as usize].copy_from_slice(&data[src..src + (w * 4) as usize]);
        }
        // The region packet is dropped before the next independent child.
    }
    check()?;
    Ok(PreparedImage {
        region: None,
        width,
        height,
        pixels: PreparedPixels::Charged(Box::new((PreparedPixels::Heap(pixels), credit))),
    })
}

#[cfg(not(test))]
pub(super) fn decode_for_view(
    path: &Path,
    speculative_budget: Option<u64>,
    expected: Option<FileVersion>,
    cancelled: &AtomicBool,
) -> Result<(PreparedImage, FileVersion), String> {
    if cancelled.load(Ordering::Relaxed) {
        return Err("已取消图片解码。".into());
    }
    let (source, version) = open_image_file(path)?;
    if expected.is_some_and(|expected| expected != version) {
        return Err(super::CHANGED_IMAGE.into());
    }
    if speculative_budget.is_none()
        && super::region::Header::probe(&source)
            .ok()
            .flatten()
            .is_some_and(|header| {
                u64::from(header.width) * u64::from(header.height) > 16 * 1024 * 1024
            })
    {
        return overview(source, path, version, cancelled);
    }
    let cache = if speculative_budget.is_none()
        && version.byte_len() <= IMAGE_PREVIEW_BYTE_LIMIT as u64
        && let Some(cache) = RasterCache::for_user()
    {
        image_format(&source)
            .ok()
            .flatten()
            .map(|format| (cache, format))
    } else {
        None
    };
    if let Some((cache, format)) = &cache
        && let Some(samples) = cache.load_original(version, *format)
    {
        verify_image_source(&source, path, version)?;
        if std::env::var_os("JWM_IMAGE_DISK_CACHE_TRACE").is_some_and(|value| value == "1") {
            eprintln!("JWM Viewer image disk cache hit");
        }
        return Ok((prepare_samples(samples)?, version));
    }
    let frame = decode_isolated(
        &source,
        path.extension().unwrap_or_default(),
        speculative_budget,
        if cache.is_some() {
            Purpose::CacheSamples
        } else {
            Purpose::Display
        },
        cancelled,
    )?;
    verify_image_source(&source, path, version)?;
    let output = match frame {
        Frame::Cairo(image) => image,
        Frame::Samples(samples) => {
            if let Some((cache, format)) = cache
                && !cancelled.load(Ordering::Relaxed)
            {
                cache.store_original(version, format, &samples);
            }
            prepare_samples(samples)?
        }
        Frame::Metadata(_)
        | Frame::TiffSource(_)
        | Frame::JpegSource(_)
        | Frame::JpegBatch(_)
        | Frame::JpegWire(_) => {
            return Err("图片解码器返回了意外的详细信息。".into());
        }
    };
    Ok((output, version))
}

/// A pinned, read-only source from another native surface, including
/// extensionless attachment objects. Never populate the viewer's disk cache.
pub(crate) fn preview_from_file(
    source: &File,
    path: &Path,
    cancelled: &AtomicBool,
) -> Result<PreparedImage, String> {
    if cancelled.load(Ordering::Relaxed) {
        return Err("已取消图片预览。".into());
    }
    #[cfg(not(test))]
    match decode_isolated(
        source,
        path.extension().unwrap_or_default(),
        None,
        Purpose::Preview,
        cancelled,
    )? {
        Frame::Cairo(image) => Ok(image),
        _ => Err("图片预览像素格式无效。".into()),
    }
    #[cfg(test)]
    decode_source(source, image::ImageFormat::from_path(path).ok(), None)
        .map(|image| reduce_thumbnail(image, PREVIEW_EDGE))
}

#[cfg(not(test))]
pub(super) fn thumbnail(
    path: &Path,
    cancelled: &AtomicBool,
) -> Result<(PreparedImage, FileVersion), String> {
    let (source, version) = open_image_file(path)?;
    let frame = decode_isolated(
        &source,
        path.extension().unwrap_or_default(),
        None,
        Purpose::Thumbnail,
        cancelled,
    )?;
    verify_image_source(&source, path, version)?;
    match frame {
        Frame::Cairo(image) => Ok((image, version)),
        _ => Err("缩略图像素格式无效。".into()),
    }
}

#[cfg(test)]
pub(super) fn thumbnail(
    path: &Path,
    _cancelled: &AtomicBool,
) -> Result<(PreparedImage, FileVersion), String> {
    super::decode_versioned_image(path, None)
        .map(|(image, version)| (reduce_thumbnail(image, THUMBNAIL_EDGE), version))
}

#[cfg(test)]
pub(super) fn decode_for_view(
    path: &Path,
    speculative_budget: Option<u64>,
    expected: Option<FileVersion>,
    cancelled: &AtomicBool,
) -> Result<(PreparedImage, FileVersion), String> {
    let (source, version) = open_image_file(path)?;
    if expected.is_some_and(|expected| expected != version) {
        return Err(super::CHANGED_IMAGE.into());
    }
    if speculative_budget.is_none()
        && super::region::Header::probe(&source)
            .ok()
            .flatten()
            .is_some_and(|header| {
                u64::from(header.width) * u64::from(header.height) > 16 * 1024 * 1024
            })
    {
        return overview(source, path, version, cancelled);
    }
    let image = decode_source(
        &source,
        image::ImageFormat::from_path(path).ok(),
        speculative_budget,
    )?;
    verify_image_source(&source, path, version)?;
    Ok((prepare_image(image), version))
}

#[cfg_attr(test, allow(dead_code))]
fn decode_isolated(
    source: &File,
    extension: &std::ffi::OsStr,
    speculative_budget: Option<u64>,
    purpose: Purpose,
    cancelled: &AtomicBool,
) -> Result<Frame, String> {
    decode_isolated_credited(
        source,
        extension,
        speculative_budget,
        purpose,
        cancelled,
        None,
    )
}

fn decode_isolated_credited(
    source: &File,
    extension: &std::ffi::OsStr,
    speculative_budget: Option<u64>,
    purpose: Purpose,
    cancelled: &AtomicBool,
    credit: Option<ByteLease>,
) -> Result<Frame, String> {
    decode_isolated_until(
        source,
        extension,
        speculative_budget,
        purpose,
        cancelled,
        credit,
        None,
    )
}

fn decode_isolated_until(
    source: &File,
    extension: &std::ffi::OsStr,
    speculative_budget: Option<u64>,
    purpose: Purpose,
    cancelled: &AtomicBool,
    credit: Option<ByteLease>,
    overall: Option<Instant>,
) -> Result<Frame, String> {
    decode_isolated_request(
        source,
        extension,
        speculative_budget,
        purpose,
        cancelled,
        credit,
        DecodeRequest {
            overall,
            jpeg: None,
        },
    )
}

struct DecodeRequest<'a> {
    overall: Option<Instant>,
    jpeg: Option<&'a BatchPlan>,
}
fn decode_isolated_request(
    source: &File,
    extension: &std::ffi::OsStr,
    speculative_budget: Option<u64>,
    purpose: Purpose,
    cancelled: &AtomicBool,
    mut credit: Option<ByteLease>,
    request: DecodeRequest<'_>,
) -> Result<Frame, String> {
    let DecodeRequest { overall, jpeg } = request;
    if cancelled.load(Ordering::Relaxed) || overall.is_some_and(|d| Instant::now() >= d) {
        return Err("图片解码已取消或超时。".into());
    }
    let background = speculative_budget.is_some() || purpose == Purpose::Thumbnail;
    let jpeg_packet = match (purpose, jpeg) {
        (Purpose::JpegBatch(bytes), Some(plan))
            if bytes == plan.packet_bytes() as u64
                && admitted_jpeg_batch(plan)
                && plan.argument().len() <= 2048 =>
        {
            Some(bytes)
        }
        (Purpose::JpegBatch(_), _) | (_, Some(_)) => return Err("JPEG region plan invalid".into()),
        _ => None,
    };
    let slot = if purpose.is_jpeg() {
        if speculative_budget.is_some() || credit.is_some() {
            return Err("JPEG requires shared packet admission".into());
        }
        // The sealed packet, read buffer, and private per-tile copies
        // coexist; reserve all three before launching the child.
        let packet = jpeg_packet
            .unwrap_or(HEADER_BYTES)
            .max(HEADER_BYTES + MAX_ERROR_BYTES as u64);
        credit = Some(
            super::tiles::reserve_tiff_packet(packet.checked_mul(3).ok_or("JPEG packet overflow")?)
                .ok_or("JPEG region output budget busy")?,
        );
        let codec = TIFF_CODEC_CREDIT
            .reserve(&[TIFF_CODEC_BYTES])
            .ok_or("JPEG codec budget busy")?;
        WorkerSlot::acquire_with_codec(background, Some(codec))?
    } else if purpose.is_tiff() {
        if speculative_budget.is_some() {
            return Err("TIFF region plan invalid".into());
        }
        let packet_bytes = purpose
            .tiff_packet_credit()
            .ok_or("TIFF region plan invalid")?;
        // Even a failed probe/region may publish a bounded ERR1 packet.
        // Require central admission rather than trusting a caller's lease
        // (which may belong to a different byte budget).
        if credit.is_some() {
            return Err("TIFF requires shared packet admission".into());
        }
        credit = Some(
            super::tiles::reserve_tiff_packet(packet_bytes)
                .ok_or("TIFF region output budget busy")?,
        );
        let codec = TIFF_CODEC_CREDIT
            .reserve(&[TIFF_CODEC_BYTES])
            .ok_or("TIFF codec budget busy")?;
        WorkerSlot::acquire_with_codec(background, Some(codec))?
    } else {
        WorkerSlot::acquire(background)?
    };
    let clone_source = source.try_clone().map_err(|error| error.to_string())?;
    let mut output = output_file().map_err(|error| format!("无法建立解码缓冲区：{error}"))?;
    let child_output = output.try_clone().map_err(|error| error.to_string())?;
    let duration = if speculative_budget.is_some()
        || matches!(
            purpose,
            Purpose::Thumbnail
                | Purpose::Metadata
                | Purpose::Region(_)
                | Purpose::TiffProbe
                | Purpose::TiffRegion(_)
                | Purpose::JpegProbe
                | Purpose::JpegBatch(_)
        ) {
        3
    } else {
        8
    };
    let deadline = Instant::now() + Duration::from_secs(duration);
    let deadline = overall.map_or(deadline, |d| deadline.min(d));
    // The parent's loaded executable remains available after an atomic upgrade.
    let mut command = Command::new("/proc/self/exe");
    command
        .env_clear()
        .arg(WORKER_OPTION)
        .arg(std::process::id().to_string())
        .arg(speculative_budget.map_or_else(|| "full".into(), |bytes| bytes.to_string()))
        .arg(extension);
    match purpose {
        Purpose::Display => {}
        Purpose::CacheSamples => {
            command.arg("cache-samples");
        }
        Purpose::Thumbnail => {
            command.arg("thumbnail");
        }
        Purpose::Preview => {
            command.arg("preview");
        }
        Purpose::Metadata => {
            command.arg("metadata");
        }
        Purpose::Crop(plan) => {
            command.arg("crop").arg(plan.argument());
        }
        Purpose::Region(plan) => {
            command.arg("region").arg(plan.argument());
        }
        Purpose::TiffProbe => {
            command.arg("tiff-probe");
        }
        Purpose::TiffRegion(plan) => {
            command.arg("tiff-region").arg(plan.argument());
        }
        Purpose::JpegProbe => {
            command.arg("jpeg-probe");
        }
        Purpose::JpegBatch(_) => {
            command
                .arg("jpeg-batch")
                .arg(jpeg.ok_or("JPEG plan unavailable")?.argument());
        }
    }
    let child = command
        .stdin(Stdio::from(clone_source))
        .stdout(Stdio::from(child_output))
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("无法启动独立图片解码器：{error}"))?;
    let status = wait_for_decoder(child, slot, deadline, cancelled, &mut credit)?;
    if !status.success() {
        return Err(format!("图片解码器异常终止（{status}）。"));
    }
    seal_output(&output).map_err(|error| format!("无法确认解码缓冲区：{error}"))?;
    output.rewind().map_err(|error| error.to_string())?;
    let length = output.metadata().map_err(|error| error.to_string())?.len();
    if purpose == Purpose::Metadata {
        return read_metadata(&mut output, length).map(Frame::Metadata);
    }
    if purpose == Purpose::TiffProbe {
        return read_tiff_source(&mut output, length).map(Frame::TiffSource);
    }
    if purpose == Purpose::JpegProbe {
        return read_jpeg_source(&mut output, length).map(Frame::JpegSource);
    }
    if let Some(plan) = jpeg {
        let credit = credit.as_mut().ok_or("JPEG packet credit unavailable")?;
        return read_jpeg_batch(&mut output, length, plan, credit).map(Frame::JpegBatch);
    }
    let max_pixels = purpose.output_bytes(speculative_budget);
    let sample_limit = if matches!(purpose, Purpose::Crop(_)) {
        MAX_EXPORT_BYTES
    } else {
        MAX_RASTER_BYTES as u64
    };
    let (width, height, layout) = read_header(&mut output, length, max_pixels, sample_limit)?;
    if let Purpose::TiffRegion(plan) = purpose
        && ((width, height) != plan.dimensions() || layout.is_some())
    {
        return Err("TIFF region reply geometry invalid".into());
    }
    if let Some(layout) = layout {
        if !matches!(purpose, Purpose::CacheSamples | Purpose::Crop(_)) {
            return Err("图片解码器返回了意外的像素布局。".into());
        }
        let mut bytes = vec![0; (length - HEADER_BYTES) as usize];
        output
            .read_exact(&mut bytes)
            .map_err(|error| error.to_string())?;
        return Ok(Frame::Samples(ImageSamples {
            width,
            height,
            layout,
            bytes,
        }));
    }
    let pixels = MappedPixels::new(&output, length as usize).map_err(|error| error.to_string())?;
    let storage = PreparedPixels::Mapping(pixels);
    let pixels = if let Some(credit) = &mut credit {
        let retained = credit
            .split_off(length)
            .ok_or("Region output exceeded reserved bytes")?;
        PreparedPixels::Charged(Box::new((storage, retained)))
    } else {
        storage
    };
    Ok(Frame::Cairo(PreparedImage {
        width,
        height,
        region: None,
        pixels,
    }))
}

struct JpegWire {
    plan: BatchPlan,
    regions: Vec<(JpegRect, Vec<u8>)>,
}

enum Frame {
    Cairo(PreparedImage),
    Samples(ImageSamples),
    Metadata(PhotoMetadata),
    TiffSource(jwm_tiff_region::SourceInfo),
    JpegSource((u32, u32)),
    JpegBatch(Vec<PreparedImage>),
    JpegWire(JpegWire),
}

fn read_jpeg_source(output: &mut File, length: u64) -> Result<(u32, u32), String> {
    if length != HEADER_BYTES {
        return Err("JPEG probe packet length invalid".into());
    }
    let mut bytes = [0; HEADER_BYTES as usize];
    output.read_exact(&mut bytes).map_err(|e| e.to_string())?;
    let w = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    let h = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    if &bytes[..4] != JPEG_SOURCE || !(1..=65536).contains(&w) || !(1..=65536).contains(&h) {
        return Err("JPEG probe packet invalid".into());
    }
    Ok((w, h))
}

fn read_jpeg_batch(
    output: &mut File,
    length: u64,
    plan: &BatchPlan,
    credit: &mut ByteLease,
) -> Result<Vec<PreparedImage>, String> {
    if length != plan.packet_bytes() as u64
        || credit.bytes() < length.checked_mul(3).ok_or("JPEG packet overflow")?
    {
        return Err("JPEG batch packet length or credit invalid".into());
    }
    let mut bytes = vec![0; plan.packet_bytes()];
    output.read_exact(&mut bytes).map_err(|e| e.to_string())?;
    let records = plan
        .read_packet(&bytes)
        .ok_or("JPEG reply geometry invalid")?;
    let mut images = Vec::with_capacity(records.len());
    for (rect, pixels) in records {
        let retained = credit
            .split_off(pixels.len() as u64)
            .ok_or("JPEG output exceeded reserved bytes")?;
        images.push(PreparedImage {
            region: None,
            width: rect.width,
            height: rect.height,
            pixels: PreparedPixels::Charged(Box::new((
                PreparedPixels::Heap(pixels.to_vec()),
                retained,
            ))),
        });
    }
    Ok(images)
}

fn output_file() -> io::Result<File> {
    // SAFETY: a successful memfd_create returns a newly owned, close-on-exec descriptor.
    let fd = unsafe {
        libc::memfd_create(
            c"jwm-image-pixels".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub(super) struct MappedPixels {
    base: NonNull<u8>,
    length: usize,
}

impl MappedPixels {
    // Private because the caller must have validated the reply length and
    // sealed the file against writes and shrinking before entering here.
    fn new(output: &File, length: usize) -> io::Result<Self> {
        let mapped = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE,
                output.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let Some(base) = NonNull::new(mapped.cast::<u8>()) else {
            unsafe { libc::munmap(mapped, length) };
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        };
        Ok(Self { base, length })
    }

    fn payload_len(&self) -> usize {
        self.length - HEADER_BYTES as usize
    }
}

// SAFETY: the mapping is uniquely owned, and all mutation requires &mut self.
unsafe impl Send for MappedPixels {}

impl AsRef<[u8]> for MappedPixels {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: this live mapping contains the verified header and payload.
        unsafe {
            std::slice::from_raw_parts(
                self.base.as_ptr().add(HEADER_BYTES as usize),
                self.payload_len(),
            )
        }
    }
}

impl AsMut<[u8]> for MappedPixels {
    fn as_mut(&mut self) -> &mut [u8] {
        // SAFETY: caller holds the sole mutable borrow of a writable MAP_PRIVATE payload.
        unsafe {
            std::slice::from_raw_parts_mut(
                self.base.as_ptr().add(HEADER_BYTES as usize),
                self.payload_len(),
            )
        }
    }
}

impl Drop for MappedPixels {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.base.as_ptr().cast(), self.length) };
    }
}

fn seal_output(output: &File) -> io::Result<()> {
    let result = unsafe {
        libc::fcntl(
            output.as_raw_fd(),
            libc::F_ADD_SEALS,
            libc::F_SEAL_WRITE | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL,
        )
    };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn wait_for_decoder(
    mut child: Child,
    slot: WorkerSlot,
    deadline: Instant,
    cancelled: &AtomicBool,
    credit: &mut Option<ByteLease>,
) -> Result<ExitStatus, String> {
    let reason = loop {
        if cancelled.load(Ordering::Relaxed) {
            break "已取消图片解码。".into();
        }
        if Instant::now() >= deadline {
            break "图片解码超时，请重试或选择较小的图片。".into();
        }
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => std::thread::sleep(Duration::from_millis(2)),
            Err(error) => break format!("无法确认图片解码结果：{error}"),
        }
    };
    let _ = child.kill();
    if !matches!(child.try_wait(), Ok(Some(_))) {
        // A detached filesystem can leave a killed process in kernel I/O.
        // Return the deadline to the viewer and keep that worker's slot until
        // the kernel lets it exit so repeated clicks cannot grow the backlog.
        reap_decoder_later(slot, credit.take(), move || {
            let _ = child.wait();
        });
    }
    Err(reason)
}

fn reap_decoder_later(
    slot: WorkerSlot,
    credit: Option<ByteLease>,
    reap: impl FnOnce() + Send + 'static,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let _slot = slot;
        let _credit = credit;
        reap();
    })
}

fn read_header(
    source: &mut impl Read,
    length: u64,
    max_pixels: u64,
    sample_limit: u64,
) -> Result<(u32, u32, Option<SampleLayout>), String> {
    let invalid = || "图片解码器返回了无效数据。".to_string();
    let mut header = [0_u8; HEADER_BYTES as usize];
    source.read_exact(&mut header).map_err(|_| invalid())?;
    let first = u32::from_le_bytes(header[4..8].try_into().unwrap());
    let second = u32::from_le_bytes(header[8..12].try_into().unwrap());
    match &header[..4] {
        tag if tag == ERROR
            && second == 0
            && first as usize <= MAX_ERROR_BYTES
            && length == HEADER_BYTES + u64::from(first) =>
        {
            let mut bytes = vec![0; first as usize];
            source.read_exact(&mut bytes).map_err(|_| invalid())?;
            Err(String::from_utf8(bytes).map_err(|_| invalid())?)
        }
        tag if (1..=32768).contains(&first) && (1..=32768).contains(&second) => {
            let layout = match tag {
                tag if tag == IMAGE => None,
                tag if tag == GRAY => Some(SampleLayout::Gray),
                tag if tag == GRAY_ALPHA => Some(SampleLayout::GrayAlpha),
                tag if tag == RGB => Some(SampleLayout::Rgb),
                tag if tag == RGBA => Some(SampleLayout::Rgba),
                _ => return Err(invalid()),
            };
            let size = u64::from(first)
                * u64::from(second)
                * layout.map_or(4, SampleLayout::channels) as u64;
            if size > max_pixels
                || length != HEADER_BYTES + size
                || (layout.is_some() && size > sample_limit)
            {
                return Err(invalid());
            }
            Ok((first, second, layout))
        }
        _ => Err(invalid()),
    }
}

fn read_metadata(output: &mut File, length: u64) -> Result<PhotoMetadata, String> {
    let invalid = || "图片解码器返回了无效的详细信息。".to_owned();
    let mut header = [0; HEADER_BYTES as usize];
    output.read_exact(&mut header).map_err(|_| invalid())?;
    if &header[..4] == ERROR {
        output.rewind().map_err(|_| invalid())?;
        return Err(read_header(output, length, 0, 0)
            .err()
            .unwrap_or_else(invalid));
    }
    let size = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
    if &header[..4] != METADATA
        || header[8..] != [0; 4]
        || size > MAX_METADATA_BYTES
        || length != HEADER_BYTES + size as u64
    {
        return Err(invalid());
    }
    let mut packet = vec![0; size];
    output.read_exact(&mut packet).map_err(|_| invalid())?;
    serde_json::from_slice(&packet).map_err(|_| invalid())
}

// This fixed packet conveys a validated directory geometry, never a frame.
// Independently bound all fields received from the isolated parser.
fn read_tiff_source(output: &mut File, length: u64) -> Result<jwm_tiff_region::SourceInfo, String> {
    let invalid = || "TIFF source reply invalid".to_owned();
    let mut header = [0; HEADER_BYTES as usize];
    output.read_exact(&mut header).map_err(|_| invalid())?;
    if &header[..4] == ERROR {
        output.rewind().map_err(|_| invalid())?;
        return Err(read_header(output, length, 0, 0)
            .err()
            .unwrap_or_else(invalid));
    }
    if &header[..4] != TIFF_SOURCE || length != HEADER_BYTES + 8 {
        return Err(invalid());
    }
    let mut block = [0; 8];
    output.read_exact(&mut block).map_err(|_| invalid())?;
    let info = jwm_tiff_region::SourceInfo {
        width: u32::from_le_bytes(header[4..8].try_into().unwrap()),
        height: u32::from_le_bytes(header[8..12].try_into().unwrap()),
        block_width: u32::from_le_bytes(block[..4].try_into().unwrap()),
        block_height: u32::from_le_bytes(block[4..].try_into().unwrap()),
    };
    if [info.width, info.height, info.block_width, info.block_height]
        .into_iter()
        .any(|v| !(1..=65536).contains(&v))
        || u64::from(info.block_width) * u64::from(info.block_height) * 3 > 8 * 1024 * 1024
        || u64::from(info.width.div_ceil(info.block_width))
            * u64::from(info.height.div_ceil(info.block_height))
            > 65536
    {
        return Err(invalid());
    }
    Ok(info)
}

fn tiff_error(error: jwm_tiff_region::Error) -> String {
    match error {
        jwm_tiff_region::Error::Unsupported => "TIFF unsupported profile",
        jwm_tiff_region::Error::Bounds => "TIFF region bounds",
        jwm_tiff_region::Error::Budget => "TIFF region budget",
        jwm_tiff_region::Error::Decode => "TIFF region decode failed",
        jwm_tiff_region::Error::Cancelled => "TIFF region cancelled",
    }
    .into()
}

#[doc(hidden)]
pub fn decode_worker_entry() -> Option<ExitCode> {
    let mut arguments = std::env::args_os().skip(1);
    if arguments.next()?.ne(WORKER_OPTION) {
        return None;
    }
    let Some((parent, budget, extension, purpose, jpeg)) = parse_args(arguments) else {
        return Some(ExitCode::FAILURE);
    };
    // SAFETY: this entry point owns its inherited stdin. The viewing process
    // passed only a readable regular file opened and verified off the UI thread.
    let source = unsafe { File::from_raw_fd(libc::STDIN_FILENO) };
    let mut output = io::stdout().lock();
    let result = (|| {
        let metadata = source.metadata().map_err(|error| error.to_string())?;
        if !metadata.is_file() {
            return Err("解码器需要普通文件描述符。".into());
        }
        restrict_worker(parent, budget, purpose)
            .map_err(|error| format!("无法隔离图片解码器：{error}"))?;
        if purpose == Purpose::JpegProbe {
            return jpeg_fd::probe_jpeg_fd(&source, metadata.len(), &AtomicBool::new(false))
                .map(Frame::JpegSource)
                .map_err(|e| format!("JPEG source refused: {e:?}"));
        }
        if let Some(plan) = jpeg {
            return jpeg_decode_wire(&source, metadata.len(), plan, &AtomicBool::new(false))
                .map(Frame::JpegWire);
        }
        if purpose == Purpose::Metadata {
            return jwm_content_metadata::inspect_image(&source, metadata.len())
                .map(Frame::Metadata)
                .map_err(|error| error.to_string());
        }
        // Explicit worker protocol only; normal Viewer open is unchanged
        // until source identity and fit/navigation publication are separated.
        if purpose == Purpose::TiffProbe {
            return jwm_tiff_region::probe(&source, metadata.len(), &AtomicBool::new(false))
                .map(Frame::TiffSource)
                .map_err(tiff_error);
        }
        if let Purpose::TiffRegion(plan) = purpose {
            let pixels = jwm_tiff_region::read_region(
                &source,
                metadata.len(),
                jwm_tiff_region::Region {
                    x: plan.x,
                    y: plan.y,
                    width: plan.width,
                    height: plan.height,
                    step: plan.step,
                },
                &AtomicBool::new(false),
            )
            .map_err(tiff_error)?;
            return Ok(Frame::Cairo(prepare_surface_pixels(DecodedImage {
                width: pixels.width,
                height: pixels.height,
                pixels: pixels.rgba,
            })));
        }
        if let Purpose::Region(plan) = purpose {
            return super::region::read_cairo_with_len(
                &source,
                plan,
                1024 * 1024,
                &AtomicBool::new(false),
                metadata.len(),
            )
            .map(Frame::Cairo);
        }
        if let Purpose::Crop(plan) = purpose {
            if super::region::Header::probe_size(&source, metadata.len())
                .ok()
                .flatten()
                .is_some()
            {
                return region_crop(&source, plan, &AtomicBool::new(false), metadata.len())
                    .map(Frame::Samples);
            }
            let image = if metadata.len() <= IMAGE_PREVIEW_BYTE_LIMIT as u64
                && let Some(samples) = decode_common(&source, metadata.len() as usize)?
            {
                sample_image(samples)?
            } else {
                decode_source(&source, image::ImageFormat::from_extension(extension), None)?
            };
            return plan.apply(&image).map(Frame::Samples);
        }
        if let Some(edge) = purpose.fitted_edge()
            && let Some(header) = super::region::Header::probe_size(&source, metadata.len())
                .ok()
                .flatten()
            && u64::from(header.width) * u64::from(header.height) > 16 * 1024 * 1024
        {
            let mut plan = header.overview();
            while plan.width.div_ceil(plan.step) > edge || plan.height.div_ceil(plan.step) > edge {
                plan.step *= 2;
            }
            return super::region::read_cairo_with_len(
                &source,
                plan,
                u64::from(edge).pow(2),
                &AtomicBool::new(false),
                metadata.len(),
            )
            .map(Frame::Cairo);
        }
        if let Some(edge) = purpose.fitted_edge() {
            if metadata.len() <= IMAGE_PREVIEW_BYTE_LIMIT as u64
                && let Some((format, bytes)) = read_common(&source, metadata.len() as usize)?
                && let Ok(image) = decode_viewer_thumbnail(&bytes, format, edge, &|| false)
            {
                return Ok(Frame::Cairo(prepare_surface_pixels(DecodedImage {
                    pixels: image.rgba,
                    width: image.width,
                    height: image.height,
                })));
            }
            let format = image::ImageFormat::from_extension(extension);
            return decode_source(&source, format, None)
                .map(|image| reduce_thumbnail(image, edge))
                .map(Frame::Cairo);
        }
        if budget.is_none()
            && metadata.len() <= IMAGE_PREVIEW_BYTE_LIMIT as u64
            && let Some(samples) = decode_common(&source, metadata.len() as usize)?
        {
            if purpose == Purpose::CacheSamples && samples.bytes.len() <= MAX_RASTER_BYTES {
                return Ok(Frame::Samples(samples));
            }
            return prepare_samples(samples).map(Frame::Cairo);
        }
        let format = image::ImageFormat::from_extension(extension);
        decode_source(&source, format, budget)
            .map(prepare_image)
            .map(Frame::Cairo)
    })();
    Some(if write_output(&mut output, result).is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn jpeg_decode_wire(
    source: &File,
    length: u64,
    plan: BatchPlan,
    cancelled: &AtomicBool,
) -> Result<JpegWire, String> {
    let batch = jpeg_fd::decode_jpeg_fd_regions(
        source,
        length,
        plan.size(),
        plan.denominator(),
        plan.rects(),
        cancelled,
    )
    .map_err(|e| format!("JPEG region refused: {e:?}"))?;
    let regions = batch
        .regions
        .into_iter()
        .map(|mut region| {
            super::premultiply_cairo(&mut region.rgba);
            (region.rect, region.rgba)
        })
        .collect();
    Ok(JpegWire { plan, regions })
}

fn image_format(source: &File) -> io::Result<Option<PreviewFormat>> {
    // Probe actual bytes rather than trusting a chosen filename or extension.
    let mut signature = [0; 8];
    match source.read_exact_at(&mut signature, 0) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(if &signature == b"\x89PNG\r\n\x1a\n" {
        Some(PreviewFormat::Png)
    } else if signature.starts_with(&[0xff, 0xd8, 0xff]) {
        Some(PreviewFormat::Jpeg)
    } else {
        None
    })
}

fn read_common(
    mut source: &File,
    length: usize,
) -> Result<Option<(PreviewFormat, Vec<u8>)>, String> {
    let Some(format) = image_format(source).map_err(|error| error.to_string())? else {
        return Ok(None);
    };
    let mut bytes = Vec::with_capacity(length);
    source
        .take(IMAGE_PREVIEW_BYTE_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    source.rewind().map_err(|error| error.to_string())?;
    Ok(Some((format, bytes)))
}

fn decode_common(source: &File, length: usize) -> Result<Option<ImageSamples>, String> {
    Ok(read_common(source, length)?
        .and_then(|(format, bytes)| decode_viewer_samples(&bytes, format, &|| false).ok()))
}

fn reduce_thumbnail(image: image::DynamicImage, edge: u32) -> PreparedImage {
    if image.width() > edge || image.height() > edge {
        prepare_image(image.thumbnail(edge, edge))
    } else {
        prepare_image(image)
    }
}

fn prepare_samples(samples: ImageSamples) -> Result<PreparedImage, String> {
    sample_image(samples).map(prepare_image)
}

pub(super) fn sample_image(samples: ImageSamples) -> Result<image::DynamicImage, String> {
    let ImageSamples {
        width,
        height,
        layout,
        bytes,
    } = samples;
    // Wrap the normalized raster without an intermediate RGBA copy. The
    // existing opaque RGB path writes Cairo pixels directly.
    let image =
        match layout {
            SampleLayout::Gray => image::ImageBuffer::from_raw(width, height, bytes)
                .map(image::DynamicImage::ImageLuma8),
            SampleLayout::GrayAlpha => image::ImageBuffer::from_raw(width, height, bytes)
                .map(image::DynamicImage::ImageLumaA8),
            SampleLayout::Rgb => image::ImageBuffer::from_raw(width, height, bytes)
                .map(image::DynamicImage::ImageRgb8),
            SampleLayout::Rgba => image::ImageBuffer::from_raw(width, height, bytes)
                .map(image::DynamicImage::ImageRgba8),
        };
    image.ok_or_else(|| "图片解码器返回了无效数据。".into())
}

type WorkerArgs = (
    libc::pid_t,
    Option<u64>,
    PathBuf,
    Purpose,
    Option<BatchPlan>,
);

fn parse_args(mut args: impl Iterator<Item = std::ffi::OsString>) -> Option<WorkerArgs> {
    let parent = args.next()?.to_str()?.parse::<libc::pid_t>().ok()?;
    let budget_arg = args.next()?;
    let budget = match budget_arg.to_str()? {
        "full" => None,
        bytes => Some(
            bytes
                .parse::<u64>()
                .ok()
                .filter(|&n| n <= PREFETCH_WORKING_BYTES)?,
        ),
    };
    let extension = PathBuf::from(args.next()?);
    let mut jpeg = None;
    let purpose = match args.next() {
        None => Purpose::Display,
        Some(arg) if arg == "cache-samples" && budget.is_none() => Purpose::CacheSamples,
        Some(arg) if arg == "thumbnail" && budget.is_none() => Purpose::Thumbnail,
        Some(arg) if arg == "preview" && budget.is_none() => Purpose::Preview,
        Some(arg) if arg == "metadata" && budget.is_none() => Purpose::Metadata,
        Some(arg) if arg == "jpeg-probe" && budget.is_none() => Purpose::JpegProbe,
        Some(arg) if arg == "jpeg-batch" && budget.is_none() => {
            let plan = BatchPlan::parse(args.next()?.to_str()?)?;
            if !admitted_jpeg_batch(&plan) {
                return None;
            }
            let bytes = plan.packet_bytes() as u64;
            jpeg = Some(plan);
            Purpose::JpegBatch(bytes)
        }
        Some(arg) if arg == "tiff-probe" && budget.is_none() => Purpose::TiffProbe,
        Some(arg) if arg == "tiff-region" && budget.is_none() => {
            Purpose::TiffRegion(super::region::Plan::parse(args.next()?.to_str()?)?)
        }
        Some(arg) if arg == "region" && budget.is_none() => {
            Purpose::Region(super::region::Plan::parse(args.next()?.to_str()?)?)
        }
        Some(arg) if arg == "crop" && budget.is_none() => {
            Purpose::Crop(CropPlan::parse(args.next()?.to_str()?)?)
        }
        Some(_) => return None,
    };
    (parent > 0 && args.next().is_none()).then_some((parent, budget, extension, purpose, jpeg))
}

fn write_output(output: &mut impl Write, result: Result<Frame, String>) -> io::Result<()> {
    match result {
        Ok(Frame::Cairo(image)) => write_packet(
            output,
            IMAGE,
            image.width,
            image.height,
            image.pixels.as_ref(),
        ),
        Ok(Frame::Samples(samples)) => {
            let tag = match samples.layout {
                SampleLayout::Gray => GRAY,
                SampleLayout::GrayAlpha => GRAY_ALPHA,
                SampleLayout::Rgb => RGB,
                SampleLayout::Rgba => RGBA,
            };
            write_packet(output, tag, samples.width, samples.height, &samples.bytes)
        }
        Ok(Frame::JpegSource((w, h))) => write_packet(output, JPEG_SOURCE, w, h, &[]),
        Ok(Frame::JpegWire(wire)) => wire.plan.write_packet(output, &wire.regions),
        Ok(Frame::JpegBatch(_)) => Err(io::Error::from(io::ErrorKind::InvalidData)),
        Ok(Frame::TiffSource(info)) => {
            let mut bytes = [0; 8];
            bytes[..4].copy_from_slice(&info.block_width.to_le_bytes());
            bytes[4..].copy_from_slice(&info.block_height.to_le_bytes());
            write_packet(output, TIFF_SOURCE, info.width, info.height, &bytes)
        }
        Ok(Frame::Metadata(info)) => {
            let bytes = serde_json::to_vec(&info).map_err(io::Error::other)?;
            if bytes.len() > MAX_METADATA_BYTES {
                return Err(io::Error::from(io::ErrorKind::InvalidData));
            }
            write_packet(output, METADATA, bytes.len() as u32, 0, &bytes)
        }
        Err(message) => {
            let mut length = message.len().min(MAX_ERROR_BYTES);
            while !message.is_char_boundary(length) {
                length -= 1;
            }
            write_packet(
                output,
                ERROR,
                length as u32,
                0,
                &message.as_bytes()[..length],
            )
        }
    }
}

fn write_packet(
    output: &mut impl Write,
    tag: &[u8; 4],
    first: u32,
    second: u32,
    bytes: &[u8],
) -> io::Result<()> {
    output.write_all(tag)?;
    output.write_all(&first.to_le_bytes())?;
    output.write_all(&second.to_le_bytes())?;
    output.write_all(bytes)?;
    output.flush()
}

fn restrict_worker(parent: libc::pid_t, budget: Option<u64>, purpose: Purpose) -> io::Result<()> {
    // SAFETY: no user pointers are supplied and the descriptors above stderr
    // are not part of the protocol.
    unsafe {
        check(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0))?;
        if libc::getppid() != parent {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        if libc::syscall(libc::SYS_close_range, 3_u32, u32::MAX, 0_u32) == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    let max_pixels = purpose.output_bytes(budget);
    lower_limit(
        libc::RLIMIT_FSIZE,
        HEADER_BYTES + max_pixels.max(MAX_ERROR_BYTES as u64),
    )?;
    lower_limit(
        libc::RLIMIT_AS,
        if purpose.is_tiff() || purpose.is_jpeg() {
            TIFF_CODEC_BYTES
        } else if budget.is_some() || matches!(purpose, Purpose::Region(_)) {
            256 * 1024 * 1024
        } else {
            512 * 1024 * 1024
        },
    )?;
    lower_limit(
        libc::RLIMIT_CPU,
        if budget.is_some()
            || matches!(
                purpose,
                Purpose::Thumbnail
                    | Purpose::Metadata
                    | Purpose::Region(_)
                    | Purpose::TiffProbe
                    | Purpose::TiffRegion(_)
                    | Purpose::JpegProbe
                    | Purpose::JpegBatch(_)
            )
        {
            2
        } else {
            7
        },
    )?;
    lower_limit(libc::RLIMIT_CORE, 0)?;
    restrict_syscalls(purpose.is_jpeg())
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn lower_limit(resource: libc::__rlimit_resource_t, maximum: libc::rlim_t) -> io::Result<()> {
    // SAFETY: valid writable rlimit for the duration of both calls.
    unsafe {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        check(libc::getrlimit(resource, &mut limit))?;
        limit.rlim_max = limit.rlim_max.min(maximum);
        limit.rlim_cur = limit.rlim_cur.min(limit.rlim_max);
        check(libc::setrlimit(resource, &limit))
    }
}

fn restrict_syscalls(jpeg: bool) -> io::Result<()> {
    const LOAD_WORD: u16 = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
    const EQUAL: u16 = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
    const RETURN: u16 = (libc::BPF_RET | libc::BPF_K) as u16;
    let arch = match std::env::consts::ARCH {
        "x86_64" => 0xc000_003e,
        "aarch64" => 0xc000_00b7,
        _ => return Err(io::Error::from(io::ErrorKind::Unsupported)),
    };
    let statement = |code, k| libc::sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    };
    // struct seccomp_data starts with the syscall number followed by AUDIT_ARCH.
    let mut filter = vec![
        statement(LOAD_WORD, 4),
        libc::sock_filter {
            code: EQUAL,
            jt: 1,
            jf: 0,
            k: arch,
        },
        statement(RETURN, libc::SECCOMP_RET_KILL_PROCESS),
        statement(LOAD_WORD, 0),
    ];
    // JPEG requires a before/after version witness on the inherited regular
    // source. Permit raw fstat only for fd 0, never newfstatat/statx or other
    // descriptors. No existing worker receives this additional syscall.
    if jpeg {
        filter.extend([
            libc::sock_filter {
                code: EQUAL,
                jt: 0,
                jf: 6,
                k: libc::SYS_fstat as u32,
            },
            statement(LOAD_WORD, 16),
            libc::sock_filter {
                code: EQUAL,
                jt: 0,
                jf: 3,
                k: 0,
            },
            statement(LOAD_WORD, 20),
            libc::sock_filter {
                code: EQUAL,
                jt: 0,
                jf: 1,
                k: 0,
            },
            statement(RETURN, libc::SECCOMP_RET_ALLOW),
            statement(RETURN, libc::SECCOMP_RET_ERRNO | libc::EPERM as u32),
        ]);
    }
    // No network sockets, pathname opening, process creation or descriptor
    // acquisition. The pure Rust decoders use read/seek and anonymous memory.
    for syscall in [
        libc::SYS_read,
        libc::SYS_readv,
        libc::SYS_write,
        libc::SYS_writev,
        libc::SYS_lseek,
        libc::SYS_pread64,
        libc::SYS_close,
        libc::SYS_mmap,
        libc::SYS_mremap,
        libc::SYS_munmap,
        libc::SYS_mprotect,
        libc::SYS_brk,
        libc::SYS_madvise,
        libc::SYS_futex,
        libc::SYS_clock_gettime,
        libc::SYS_sched_yield,
        libc::SYS_getpid,
        libc::SYS_gettid,
        libc::SYS_getrandom,
        libc::SYS_rt_sigreturn,
        libc::SYS_rt_sigprocmask,
        libc::SYS_sigaltstack,
        libc::SYS_restart_syscall,
        libc::SYS_exit,
        libc::SYS_exit_group,
    ] {
        filter.push(libc::sock_filter {
            code: EQUAL,
            jt: 0,
            jf: 1,
            k: syscall as u32,
        });
        filter.push(statement(RETURN, libc::SECCOMP_RET_ALLOW));
    }
    filter.push(statement(
        RETURN,
        libc::SECCOMP_RET_ERRNO | libc::EPERM as u32,
    ));
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: the kernel copies a valid filter program during the syscall.
    unsafe {
        check(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0))?;
        check(libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER,
            &program,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_signature_routes_original_pixels_through_the_common_decoder() {
        let mut input = output_file().unwrap();
        let rgba = image::RgbaImage::from_pixel(2, 1, image::Rgba([2, 4, 6, 255]));
        rgba.write_to(&mut input, image::ImageFormat::Png).unwrap();
        let length = input.metadata().unwrap().len() as usize;
        input.rewind().unwrap();
        let raster = prepare_samples(decode_common(&input, length).unwrap().unwrap()).unwrap();
        assert_eq!((raster.width, raster.height), (2, 1));
        assert_eq!(&raster.pixels.as_ref()[..4], &0xff02_0406_u32.to_ne_bytes());
        assert_eq!(input.stream_position().unwrap(), 0);
    }

    #[test]
    fn malformed_reply_cannot_allocate_untrusted_dimensions_or_accept_trailing_bytes() {
        let mut reply = Vec::new();
        reply.extend_from_slice(IMAGE);
        reply.extend_from_slice(&32768_u32.to_le_bytes());
        reply.extend_from_slice(&32768_u32.to_le_bytes());
        assert!(
            read_header(
                &mut reply.as_slice(),
                HEADER_BYTES,
                FULL_PIXEL_BYTES,
                MAX_RASTER_BYTES as u64
            )
            .is_err()
        );
        let mut reply = Vec::new();
        write_output(
            &mut reply,
            Ok(Frame::Cairo(PreparedImage::from(DecodedImage {
                pixels: vec![0; 4],
                width: 1,
                height: 1,
            }))),
        )
        .unwrap();
        reply.push(1);
        assert!(
            read_header(
                &mut reply.as_slice(),
                reply.len() as u64,
                FULL_PIXEL_BYTES,
                MAX_RASTER_BYTES as u64
            )
            .is_err()
        );
    }

    #[test]
    fn tiff_probe_packet_is_fixed_bounded_and_not_a_decoded_image() {
        let info = jwm_tiff_region::SourceInfo {
            width: 8003,
            height: 4001,
            block_width: 256,
            block_height: 256,
        };
        let mut output = output_file().unwrap();
        write_output(&mut output, Ok(Frame::TiffSource(info))).unwrap();
        output.rewind().unwrap();
        assert_eq!(read_tiff_source(&mut output, 20).unwrap(), info);
        output.rewind().unwrap();
        assert!(read_tiff_source(&mut output, 21).is_err());
        output.rewind().unwrap();
        assert!(read_header(&mut output, 20, 64, 64).is_err());
        for (w, h, bw, bh) in [
            (0u32, 1u32, 1u32, 1u32),
            (65537, 1, 1, 1),
            (65536, 65536, 1, 1),
            (1, 1, 65536, 65536),
        ] {
            let mut output = output_file().unwrap();
            let mut bytes = [0; 8];
            bytes[..4].copy_from_slice(&bw.to_le_bytes());
            bytes[4..].copy_from_slice(&bh.to_le_bytes());
            write_packet(&mut output, TIFF_SOURCE, w, h, &bytes).unwrap();
            output.rewind().unwrap();
            assert!(read_tiff_source(&mut output, 20).is_err());
        }
    }

    #[test]
    fn mapped_surface_retains_pixels_after_closing_the_sealed_descriptor() {
        let mut output = output_file().unwrap();
        let color = 0xff12_3456_u32.to_ne_bytes();
        write_packet(&mut output, IMAGE, 1, 1, &color).unwrap();
        seal_output(&output).unwrap();
        output.rewind().unwrap();
        let size = output.metadata().unwrap().len();
        let (width, height, layout) =
            read_header(&mut output, size, FULL_PIXEL_BYTES, MAX_RASTER_BYTES as u64).unwrap();
        assert!(layout.is_none());
        let pixels = MappedPixels::new(&output, size as usize).unwrap();
        drop(output);
        let mut surface = super::super::surface(PreparedImage {
            region: None,
            pixels: PreparedPixels::Mapping(pixels),
            width,
            height,
        })
        .unwrap();
        assert_eq!(&*surface.data().unwrap(), &color);
        surface.data().unwrap()[0] = 0x01;
        assert_eq!(surface.data().unwrap()[0], 0x01);
    }

    #[test]
    fn mapped_surface_owns_output_credit_until_last_cairo_reference() {
        use jwm_content_image::region_credit::ByteBudget;

        let budget = ByteBudget::new(32);
        let mut packet = output_file().unwrap();
        let color = 0xff12_3456_u32.to_ne_bytes();
        write_packet(&mut packet, IMAGE, 1, 1, &color).unwrap();
        seal_output(&packet).unwrap();
        let length = packet.metadata().unwrap().len();
        assert_eq!(length, 16);

        let mut reservation = budget.reserve(&[16, length]).unwrap();
        let mapping = MappedPixels::new(&packet, length as usize).unwrap();
        let pixels = PreparedPixels::Charged(Box::new((
            PreparedPixels::Mapping(mapping),
            reservation.split_off(length).unwrap(),
        )));
        let first = super::super::surface(PreparedImage {
            region: None,
            pixels,
            width: 1,
            height: 1,
        })
        .unwrap();
        let mut pinned = first.clone();
        drop(first);
        drop(reservation);
        drop(packet);
        assert_eq!(budget.used(), length);
        assert!(budget.reserve(&[17]).is_none());
        assert_eq!(&*pinned.data().unwrap(), &color);
        drop(pinned);
        assert_eq!(budget.used(), 0);
        assert!(budget.reserve(&[32]).is_some());
    }

    #[test]
    fn detached_cleanup_keeps_credit_until_the_reap_finishes() {
        use jwm_content_image::region_credit::ByteBudget;
        use std::sync::mpsc;

        let budget = ByteBudget::new(32);
        let lease = budget.reserve(&[32]).unwrap();
        let (started, running) = mpsc::sync_channel(0);
        let (release, blocked) = mpsc::sync_channel(0);
        let reaper = reap_decoder_later(
            WorkerSlot::acquire(false).unwrap(),
            Some(lease),
            move || {
                started.send(()).unwrap();
                blocked.recv().unwrap();
            },
        );
        running.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(budget.used(), 32);
        assert!(budget.reserve(&[1]).is_none());
        release.send(()).unwrap();
        reaper.join().unwrap();
        assert_eq!(budget.used(), 0);
        assert!(budget.reserve(&[32]).is_some());
    }

    #[test]
    fn tiff_packet_credit_includes_error_and_exact_pixel_bounds() {
        assert_eq!(Purpose::TiffProbe.tiff_packet_credit(), Some(1036));
        assert_eq!(Purpose::Display.tiff_packet_credit(), None);
        let mut plan = super::super::region::Plan {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            step: 1,
        };
        assert_eq!(Purpose::TiffRegion(plan).tiff_packet_credit(), Some(1036));
        plan.width = 1024;
        plan.height = 1024;
        assert_eq!(
            Purpose::TiffRegion(plan).tiff_packet_credit(),
            Some(4 * 1024 * 1024 + 12)
        );
    }

    #[test]
    fn tiff_parent_refuses_unadmitted_jobs_before_launch() {
        let source = output_file().unwrap();
        let cancelled = AtomicBool::new(false);
        let run = |purpose, budget, credit| {
            decode_isolated_credited(
                &source,
                std::ffi::OsStr::new(""),
                budget,
                purpose,
                &cancelled,
                credit,
            )
            .err()
            .expect("must not launch the test executable as a worker")
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        let held = loop {
            if let Some(lease) = TIFF_CODEC_CREDIT.reserve(&[TIFF_CODEC_BYTES]) {
                break lease;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(
            run(Purpose::TiffProbe, None, None),
            "TIFF codec budget busy"
        );
        assert_eq!(
            run(Purpose::TiffProbe, Some(4096), None),
            "TIFF region plan invalid"
        );
        let foreign = ByteBudget::new(1036);
        assert_eq!(
            run(Purpose::TiffProbe, None, foreign.reserve(&[1036])),
            "TIFF requires shared packet admission"
        );
        assert_eq!(foreign.used(), 0);
        let bad = super::super::region::Plan {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            step: 0,
        };
        assert_eq!(
            run(Purpose::TiffRegion(bad), None, None),
            "TIFF region plan invalid"
        );
        let overflow = super::super::region::Plan {
            width: u32::MAX,
            height: u32::MAX,
            step: 1,
            ..bad
        };
        assert_eq!(
            run(Purpose::TiffRegion(overflow), None, None),
            "TIFF region plan invalid"
        );
        assert_eq!(TIFF_CODEC_CREDIT.used(), TIFF_CODEC_BYTES);
        drop(held);
    }

    #[test]
    fn detached_tiff_codec_and_output_remain_charged_until_reap() {
        use std::sync::mpsc;
        let codec = ByteBudget::new(TIFF_CODEC_BYTES);
        let output = ByteBudget::new(1036);
        let slot =
            WorkerSlot::acquire_with_codec(false, codec.reserve(&[TIFF_CODEC_BYTES])).unwrap();
        let (started, running) = mpsc::sync_channel(0);
        let (release, blocked) = mpsc::sync_channel(0);
        let reaper = reap_decoder_later(slot, output.reserve(&[1036]), move || {
            started.send(()).unwrap();
            blocked.recv().unwrap();
        });
        running.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(codec.used(), TIFF_CODEC_BYTES);
        assert_eq!(output.used(), 1036);
        assert!(codec.reserve(&[1]).is_none());
        assert!(output.reserve(&[1]).is_none());
        release.send(()).unwrap();
        reaper.join().unwrap();
        assert_eq!(codec.used(), 0);
        assert_eq!(output.used(), 0);
    }

    #[test]
    fn decoding_deadline_kills_the_child() {
        let child = Command::new("/usr/bin/sleep").arg("30").spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        let start = Instant::now();
        assert!(matches!(
            wait_for_decoder(child, WorkerSlot::acquire(false).unwrap(), start + Duration::from_millis(30),
                             &AtomicBool::new(false), &mut None),
            Err(error) if error.contains("超时")
        ));
        assert!(start.elapsed() < Duration::from_secs(2));
        let deadline = Instant::now() + Duration::from_secs(2);
        while unsafe { libc::kill(pid, 0) } == 0 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn jpeg_overview_admits_only_bounded_oversized_whole_reduced_raster() {
        let size = (8192, 8194);
        let plan = jpeg_overview_plan(size).unwrap();
        assert_eq!(plan.denominator(), 8);
        assert_eq!(
            plan.rects(),
            &[JpegRect {
                x: 0,
                y: 0,
                width: 1024,
                height: 1025
            }]
        );
        assert!(admitted_jpeg_batch(&plan));
        assert!(jpeg_overview_plan((8192, 8192)).is_none());
        assert!(jpeg_overview_plan((65536, 65536)).is_none());
        for den in [2, 4, 8] {
            let partial = BatchPlan::new(
                size,
                den,
                vec![JpegRect {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                }],
            )
            .unwrap();
            assert!(!admitted_jpeg_batch(&partial));
        }
        let unit = BatchPlan::new(
            size,
            1,
            vec![JpegRect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            }],
        )
        .unwrap();
        assert!(admitted_jpeg_batch(&unit));
    }

    #[test]
    fn jpeg_filter_allows_only_inherited_source_stat() {
        const CHILD: &str = "JWM_TEST_JPEG_FILTER_CHILD";
        if std::env::var_os(CHILD).is_some() {
            restrict_syscalls(true).unwrap();
            let mut stat: libc::stat = unsafe { std::mem::zeroed() };
            assert_eq!(unsafe { libc::syscall(libc::SYS_fstat, 0, &mut stat) }, 0);
            assert_eq!(unsafe { libc::syscall(libc::SYS_fstat, 1, &mut stat) }, -1);
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));
            assert_eq!(
                unsafe {
                    libc::syscall(
                        libc::SYS_newfstatat,
                        0,
                        c"".as_ptr(),
                        &mut stat,
                        libc::AT_EMPTY_PATH,
                    )
                },
                -1
            );
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));
            assert_eq!(
                File::open("/dev/null").unwrap_err().raw_os_error(),
                Some(libc::EPERM)
            );
            assert_eq!(
                unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) },
                -1
            );
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));
            return;
        }
        assert!(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "viewer::worker::tests::jpeg_filter_allows_only_inherited_source_stat"
                ])
                .env(CHILD, "1")
                .stdin(Stdio::from(File::open("/dev/null").unwrap()))
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn jpeg_batch_packet_credit_transfers_to_all_surfaces_or_none() {
        let rects = vec![
            JpegRect {
                x: 0,
                y: 1,
                width: 2,
                height: 3,
            },
            JpegRect {
                x: 3,
                y: 7,
                width: 4,
                height: 2,
            },
        ];
        let plan = BatchPlan::new((10, 10), 1, rects.clone()).unwrap();
        let data = vec![(rects[0], vec![0x13; 24]), (rects[1], vec![0x31; 32])];
        let mut output = output_file().unwrap();
        plan.write_packet(&mut output, &data).unwrap();
        seal_output(&output).unwrap();
        output.rewind().unwrap();
        let bytes = plan.packet_bytes() as u64;
        let budget = ByteBudget::new(bytes * 3);
        let mut short = budget.reserve(&[bytes * 3 - 1]).unwrap();
        assert!(read_jpeg_batch(&mut output, bytes, &plan, &mut short).is_err());
        drop(short);
        let mut lease = budget.reserve(&[bytes * 3]).unwrap();
        let images = read_jpeg_batch(&mut output, bytes, &plan, &mut lease).unwrap();
        drop(lease);
        drop(output);
        assert_eq!(budget.used(), 56);
        let mut images = images.into_iter();
        let mut one = super::super::surface(images.next().unwrap()).unwrap();
        let two = super::super::surface(images.next().unwrap()).unwrap();
        assert_eq!(&*one.data().unwrap(), &[0x13; 24]);
        let pin = two.clone();
        drop(two);
        drop(one);
        assert_eq!(budget.used(), 32);
        drop(pin);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn codec_filter_refuses_new_paths_and_sockets() {
        const CHILD: &str = "JWM_TEST_IMAGE_FILTER_CHILD";
        if std::env::var_os(CHILD).is_some() {
            restrict_syscalls(false).unwrap();
            assert_eq!(
                File::open("/dev/null").unwrap_err().raw_os_error(),
                Some(libc::EPERM)
            );
            let socket = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
            assert_eq!(socket, -1);
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));
            return;
        }
        assert!(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "viewer::worker::tests::codec_filter_refuses_new_paths_and_sockets"
                ])
                .env(CHILD, "1")
                .status()
                .unwrap()
                .success()
        );
    }
}
