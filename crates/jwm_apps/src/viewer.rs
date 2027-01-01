use crate::{
    neighbors_until_cancelled,
    ui::Rect,
    worker_wake::{Notifier as ImageNotifier, Registration, Wake as ImageWake},
};
use cairo::{Format, ImageSurface, Matrix};
use jwm_content_core::{ByteCache, FileVersion};
use jwm_content_image::region_credit::ByteLease;
use std::{
    fs::{self, File, OpenOptions},
    io::BufReader,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    time::{Duration, Instant},
};

mod crop;
mod gallery;
mod metadata;
mod region;
mod search;
mod tiles;
mod worker;
pub(crate) use gallery::GridMove;
pub(crate) use metadata::ImageMetadataView;
pub(crate) use search::PhotoSearch;
pub use worker::decode_worker_entry;
pub(crate) use worker::preview_from_file;

pub struct DecodedImage {
    pub pixels: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

const CHANGED_IMAGE: &str = "图片在载入期间已更改，请重新打开。";

fn open_image_file(path: &Path) -> Result<(File, FileVersion), String> {
    let ordinary_version = |metadata: fs::Metadata| {
        if metadata.is_file() {
            Ok(FileVersion::from(&metadata))
        } else {
            Err("请选择普通图片文件。".to_string())
        }
    };
    let selected = ordinary_version(fs::metadata(path).map_err(|error| error.to_string())?)?;
    // A replacement between metadata and open may no longer be a file.
    // In particular, opening a FIFO without a writer must not stall this
    // window's single decoder. Validate the already opened descriptor.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| error.to_string())?;
    let opened = ordinary_version(file.metadata().map_err(|error| error.to_string())?)?;
    if selected != opened {
        return Err(CHANGED_IMAGE.into());
    }
    Ok((file, opened))
}

fn verify_image_source(file: &File, path: &Path, version: FileVersion) -> Result<(), String> {
    let opened = file.metadata().map_err(|error| error.to_string())?;
    if FileVersion::from(&opened) != version
        || !fs::metadata(path).is_ok_and(|current| FileVersion::from(&current) == version)
    {
        return Err(CHANGED_IMAGE.into());
    }
    Ok(())
}

/// Decoding and directory scanning run off the UI thread. Cap allocations so
/// a malformed image cannot exhaust the desktop's memory.
pub fn decode(path: &Path) -> Result<DecodedImage, String> {
    decode_image(path).map(decoded_rgba)
}

fn decode_image(path: &Path) -> Result<image::DynamicImage, String> {
    decode_versioned_image(path, None).map(|(image, _)| image)
}

fn decode_versioned_image(
    path: &Path,
    speculative_budget: Option<u64>,
) -> Result<(image::DynamicImage, FileVersion), String> {
    let (source, version) = open_image_file(path)?;
    let image = decode_source(
        &source,
        image::ImageFormat::from_path(path).ok(),
        speculative_budget,
    )?;
    verify_image_source(&source, path, version)?;
    Ok((image, version))
}

fn decode_source(
    source: &File,
    format: Option<image::ImageFormat>,
    speculative_budget: Option<u64>,
) -> Result<image::DynamicImage, String> {
    use image::ImageDecoder;
    let mut reader = image::ImageReader::new(BufReader::new(source));
    if let Some(format) = format {
        reader.set_format(format);
    }
    let mut reader = reader
        .with_guessed_format()
        .map_err(|error| error.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(32768);
    limits.max_image_height = Some(32768);
    limits.max_alloc = Some(speculative_budget.unwrap_or(256 * 1024 * 1024));
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(|error| error.to_string())?;
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > 64 * 1024 * 1024 {
        return Err("图片超过 6400 万像素，请选择较小的图片。".into());
    }
    let orientation = decoder.orientation().map_err(|error| error.to_string())?;
    validate_pixel_working_set(
        width,
        height,
        decoder.total_bytes(),
        decoder.color_type(),
        orientation,
    )?;
    let output_bytes = u64::from(width) * u64::from(height) * 4;
    if speculative_budget.is_some_and(|budget| {
        output_bytes > PREFETCH_IMAGE_BYTES
            || output_bytes * 2 > budget
            || pixel_working_set(
                width,
                height,
                decoder.total_bytes(),
                decoder.color_type(),
                orientation,
            ) > budget
    }) {
        return Err("图片超出预取内存预算。".into());
    }
    let profile = decoder.icc_profile().unwrap_or_default();
    let mut image =
        image::DynamicImage::from_decoder(decoder).map_err(|error| error.to_string())?;
    image.apply_orientation(orientation);
    if let Some(profile) = profile {
        use jwm_content_image::{ImageSamples, SampleLayout, normalize_srgb};
        let (width, height) = (image.width(), image.height());
        let color = image.color();
        let (layout, bytes) = match (color.has_color(), color.has_alpha()) {
            (false, false) => (SampleLayout::Gray, image.into_luma8().into_raw()),
            (false, true) => (SampleLayout::GrayAlpha, image.into_luma_alpha8().into_raw()),
            (true, false) => (SampleLayout::Rgb, image.into_rgb8().into_raw()),
            (true, true) => (SampleLayout::Rgba, image.into_rgba8().into_raw()),
        };
        let samples = normalize_srgb(
            ImageSamples {
                width,
                height,
                layout,
                bytes,
            },
            Some(&profile),
            &|| false,
        )
        .map_err(|error| error.to_string())?;
        return worker::sample_image(samples);
    }
    Ok(image)
}

// Decoder limits exclude the conversion and orientation buffers that we own.
// Bound their simultaneous pixel storage before allocating the decoded image.
fn validate_pixel_working_set(
    width: u32,
    height: u32,
    decoded_bytes: u64,
    color: image::ColorType,
    orientation: image::metadata::Orientation,
) -> Result<(), String> {
    if pixel_working_set(width, height, decoded_bytes, color, orientation) > 256 * 1024 * 1024 {
        return Err("图片解码和显示所需的像素内存超过 256 MiB，请选择较小的图片。".into());
    }
    Ok(())
}

fn pixel_working_set(
    width: u32,
    height: u32,
    decoded_bytes: u64,
    color: image::ColorType,
    orientation: image::metadata::Orientation,
) -> u64 {
    use image::metadata::Orientation;
    let rgba_bytes = (u64::from(width) * u64::from(height)).saturating_mul(4);
    // DynamicImage::into_rgba8 moves an existing RGBA8 buffer, and the
    // subsequent Cairo conversion premultiplies it in place.
    let conversion_bytes = if color == image::ColorType::Rgba8 {
        decoded_bytes
    } else {
        decoded_bytes.saturating_add(rgba_bytes)
    };
    let orientation_bytes = match orientation {
        Orientation::Rotate90
        | Orientation::Rotate270
        | Orientation::Rotate90FlipH
        | Orientation::Rotate270FlipH => decoded_bytes.saturating_mul(2),
        _ => decoded_bytes,
    };
    conversion_bytes.max(orientation_bytes)
}

fn decoded_rgba(image: image::DynamicImage) -> DecodedImage {
    let rgba = image.into_rgba8();
    DecodedImage {
        width: rgba.width(),
        height: rgba.height(),
        pixels: rgba.into_raw(),
    }
}

// For canonical 8-bit sRGB gray buffers, the reference image conversion
// replicates luminance into RGB. Produce premultiplied native-endian Cairo
// pixels directly, without the intermediate color cast and second pass.
// Other color spaces and noncanonical backing storage keep the reference path.
fn prepare_gray_surface(width: u32, height: u32, bytes: &[u8], alpha: bool) -> PreparedImage {
    let mut pixels = vec![0; width as usize * height as usize * 4];
    let out = pixels.as_chunks_mut::<4>().0;
    if alpha {
        for (&[l, a], pixel) in bytes.as_chunks::<2>().0.iter().zip(out) {
            let l = (u32::from(l) * u32::from(a) / 255) as u8;
            *pixel = u32::from_be_bytes([a, l, l, l]).to_ne_bytes();
        }
    } else {
        for (&l, pixel) in bytes.iter().zip(out) {
            *pixel = u32::from_be_bytes([255, l, l, l]).to_ne_bytes();
        }
    }
    PreparedImage::from(DecodedImage {
        pixels,
        width,
        height,
    })
}

fn prepare_image(image: image::DynamicImage) -> PreparedImage {
    let image = match image {
        image::DynamicImage::ImageLuma8(gray)
            if gray.color_space() == image::metadata::Cicp::SRGB
                && gray.as_raw().len() == gray.width() as usize * gray.height() as usize =>
        {
            return prepare_gray_surface(gray.width(), gray.height(), gray.as_raw(), false);
        }
        image::DynamicImage::ImageLumaA8(gray)
            if gray.color_space() == image::metadata::Cicp::SRGB
                && gray.as_raw().len() == gray.width() as usize * gray.height() as usize * 2 =>
        {
            return prepare_gray_surface(gray.width(), gray.height(), gray.as_raw(), true);
        }
        image => image,
    };
    let image::DynamicImage::ImageRgb8(rgb) = image else {
        return prepare_surface_pixels(decoded_rgba(image));
    };
    // Opaque RGB needs no premultiplication. Emit Cairo's native-endian
    // ARGB32 directly, avoiding a second traversal of the full RGBA buffer.
    let (width, height) = rgb.dimensions();
    let mut pixels = Vec::with_capacity(rgb.as_raw().len() / 3 * 4);
    for &[r, g, b] in rgb.as_raw().as_chunks::<3>().0 {
        let value = u32::from_be_bytes([255, r, g, b]);
        pixels.extend_from_slice(&value.to_ne_bytes());
    }
    PreparedImage::from(DecodedImage {
        pixels,
        width,
        height,
    })
}

// Only worker-prepared native-endian pixels may cross into the Cairo path.
pub(crate) struct PreparedImage {
    region: Option<Box<region::Source>>,
    pixels: PreparedPixels,
    width: u32,
    height: u32,
}

enum PreparedPixels {
    Heap(Vec<u8>),
    Mapping(worker::MappedPixels),
    Charged(Box<(PreparedPixels, ByteLease)>),
}

impl AsRef<[u8]> for PreparedPixels {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Heap(bytes) => bytes,
            Self::Mapping(bytes) => bytes.as_ref(),
            Self::Charged(owned) => owned.0.as_ref(),
        }
    }
}

impl AsMut<[u8]> for PreparedPixels {
    fn as_mut(&mut self) -> &mut [u8] {
        match self {
            Self::Heap(bytes) => bytes,
            Self::Mapping(bytes) => bytes.as_mut(),
            Self::Charged(owned) => owned.0.as_mut(),
        }
    }
}

impl From<DecodedImage> for PreparedImage {
    fn from(image: DecodedImage) -> Self {
        Self {
            region: None,
            pixels: PreparedPixels::Heap(image.pixels),
            width: image.width,
            height: image.height,
        }
    }
}

const PREFETCH_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
const PREFETCH_WORKING_BYTES: u64 = 64 * 1024 * 1024;
const CACHE_BYTES: usize = 64 * 1024 * 1024;

struct CachedImage {
    path: PathBuf,
    version: FileVersion,
    image: PreparedImage,
}

impl CachedImage {
    fn bytes(&self) -> usize {
        self.image.pixels.as_ref().len()
    }

    fn is_current(&self) -> bool {
        open_image_file(&self.path).is_ok_and(|(file, version)| {
            version == self.version && verify_image_source(&file, &self.path, version).is_ok()
        })
    }
}

struct PrefetchWorker {
    generation: u64,
    receiver: Receiver<Option<CachedImage>>,
    cancelled: Arc<AtomicBool>,
}

struct CropExport {
    generation: u64,
    target: PathBuf,
    result: Receiver<Result<(), String>>,
    cancelled: Arc<AtomicBool>,
}

enum LoadPresentation {
    Pixels(PreparedImage),
    RegionsOnly(Box<region::Source>),
}
type LoadResult = (
    Result<(LoadPresentation, Option<FileVersion>), String>,
    Option<PathBuf>,
    u64,
);
struct LoadRequest {
    path: PathBuf,
    scan: bool,
    generation: u64,
    expected: Option<FileVersion>,
}
struct ScanWorker {
    generation: u64,
    receiver: Receiver<(Vec<PathBuf>, PathBuf)>,
    cancelled: Arc<AtomicBool>,
}
impl Drop for ScanWorker {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct DeferredNavigation {
    endpoint: Option<bool>,
    steps: isize,
}

struct RegionOverview {
    image: ImageSurface,
    step: u32,
}
struct OverviewJob {
    receiver: Receiver<Result<PreparedImage, String>>,
    cancel: Arc<AtomicBool>,
}
impl Drop for OverviewJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

pub(crate) struct Viewer {
    pub paths: Arc<[PathBuf]>,
    pub index: usize,
    pub image: Option<ImageSurface>,
    regions: Option<tiles::Tiles>,
    overview: Option<RegionOverview>,
    overview_requested: Option<Instant>,
    overview_job: Option<OverviewJob>,
    overview_notice: Option<String>,
    image_wake: Registration,
    pub fit: bool,
    /// Manual zoom in backing pixels per source pixel.
    pub zoom: f64,
    device_scale: f64,
    pub rotation: u8,
    pub flip_x: bool,
    pub flip_y: bool,
    pub pan: (f64, f64),
    pub status: String,
    pub message: String,
    pub(crate) gallery: gallery::Gallery,
    shown_version: Option<FileVersion>,
    crop: Option<crop::Selection>,
    picture_reply: Option<crate::picture_capture::CaptureReply>,
    crop_export: Option<CropExport>,
    crop_notice: Option<String>,
    generation: u64,
    worker: Option<Receiver<LoadResult>>,
    decode_cancelled: Option<Arc<AtomicBool>>,
    pending: Option<LoadRequest>,
    scanner: Option<ScanWorker>,
    // The current single-file request owns a future scan before its
    // decoder has produced the path to pass to the scan worker.
    scan_after_decode: bool,
    pending_scan: Option<(PathBuf, u64)>,
    deferred_navigation: DeferredNavigation,
    cache: ByteCache<CachedImage>,
    prefetch: Option<PrefetchWorker>,
    prefetch_attempted: Vec<PathBuf>,
    photo_search_cache: Arc<search::Cache>,
}
impl Viewer {
    pub fn new(paths: Vec<PathBuf>) -> Self {
        let mut this = Self {
            paths: Arc::from([]),
            index: 0,
            image: None,
            regions: None,
            overview: None,
            overview_requested: None,
            overview_job: None,
            overview_notice: None,
            image_wake: Registration::default(),
            fit: true,
            zoom: 1.,
            device_scale: 1.,
            rotation: 0,
            flip_x: false,
            flip_y: false,
            pan: (0., 0.),
            status: String::new(),
            message:
                "打开或拖入图片\nCtrl+O 打开 · ← → 切换 · Home/End 首末 · F 适应窗口 · F11 全屏"
                    .into(),
            gallery: gallery::Gallery::new(),
            shown_version: None,
            crop: None,
            picture_reply: None,
            crop_export: None,
            crop_notice: None,
            generation: 0,
            worker: None,
            decode_cancelled: None,
            pending: None,
            scanner: None,
            scan_after_decode: false,
            pending_scan: None,
            deferred_navigation: DeferredNavigation::default(),
            cache: ByteCache::new(CACHE_BYTES, 2),
            prefetch: None,
            prefetch_attempted: Vec::new(),
            photo_search_cache: search::Cache::new(),
        };
        this.open(paths);
        this
    }
    pub(crate) fn new_capture(
        path: PathBuf,
        reply: crate::picture_capture::CaptureReply,
    ) -> Result<Self, String> {
        let (_, version) = open_image_file(&path)?;
        if version.cache_key_bytes() != reply.version() {
            return Err(CHANGED_IMAGE.into());
        }
        let mut viewer = Self::new(Vec::new());
        viewer.paths = vec![path].into();
        viewer.picture_reply = Some(reply);
        viewer.load_checked(false, Some(version));
        Ok(viewer)
    }

    pub(crate) fn picture_capture(&self) -> bool {
        self.picture_reply.is_some()
    }

    pub(crate) fn send_picture_region(&mut self) -> Result<(), String> {
        use jwm_knowledge::image_anchors::{ImageFrame, ImageRegion, ImageSelection};
        let (w, h) = self.image_extent().ok_or("图片尚未载入。")?;
        let pixels = self.crop.as_ref().ok_or("请选择图片区域。")?.pixels;
        let frame = ImageFrame::new(w, h).ok_or("图片尺寸无效。")?;
        let right = pixels.x.checked_add(pixels.width).ok_or("区域无效。")?;
        let bottom = pixels.y.checked_add(pixels.height).ok_or("区域无效。")?;
        let region = ImageRegion::new(pixels.x, pixels.y, right, bottom).ok_or("区域无效。")?;
        let reply = self
            .picture_reply
            .as_mut()
            .ok_or("没有 Picture 引用请求。")?;
        let path = self.paths.get(self.index).ok_or("图片路径无效。")?;
        let (_, version) = open_image_file(path)?;
        if self.shown_version != Some(version) || version.cache_key_bytes() != reply.version() {
            return Err(CHANGED_IMAGE.into());
        }
        reply.send(frame, ImageSelection::Region(region))
    }
    pub(crate) fn install_image_wake(&mut self, wake: ImageWake) {
        let wake = self.image_wake.install(&wake);
        if let Some(regions) = &mut self.regions {
            regions.set_wake(Some(wake.clone()));
        }
    }

    fn notifier(&self) -> ImageNotifier {
        self.image_wake.notifier()
    }
    pub fn open(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() || self.picture_capture() {
            return;
        }
        self.cache.clear();
        self.paths = paths.into();
        self.index = 0;
        self.gallery.close_grid();
        self.gallery.reset(0);
        self.load(true);
    }
    pub fn title(&self) -> String {
        self.paths
            .get(self.index)
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "图片查看器".into())
    }
    pub(crate) fn can_inspect_image(&self) -> bool {
        self.image.is_some() && self.shown_version.is_some() && !self.gallery.grid
    }

    pub(crate) fn image_metadata(&self) -> Result<ImageMetadataView, String> {
        let unavailable = || "请先打开并等待图片载入。".to_owned();
        let image = self.image.as_ref().ok_or_else(unavailable)?;
        let version = self.shown_version.ok_or_else(unavailable)?;
        let path = self.paths.get(self.index).ok_or_else(unavailable)?;
        ImageMetadataView::start(
            path.clone(),
            version,
            self.generation,
            self.regions
                .as_ref()
                .map_or((image.width(), image.height()), |regions| {
                    let (w, h) = regions.extent();
                    (w as i32, h as i32)
                }),
            self.notifier(),
        )
    }

    pub(crate) fn owns_metadata_view(&self, view: &ImageMetadataView) -> bool {
        self.can_inspect_image() && self.generation == view.generation
    }

    pub(crate) fn can_search_photos(&self) -> bool {
        !self.paths.is_empty() && !self.scan_after_decode && !self.discovering_neighbors()
    }

    pub(crate) fn photo_search(&self, session: u64) -> Result<PhotoSearch, String> {
        PhotoSearch::new(
            self.paths.clone(),
            self.photo_search_cache.clone(),
            session,
            self.notifier(),
        )
    }

    pub(crate) fn owns_photo_search(&self, view: &PhotoSearch) -> bool {
        self.can_search_photos() && Arc::ptr_eq(&self.paths, &view.paths)
    }

    pub(crate) fn open_photo_search_hit(&mut self, view: &PhotoSearch, source: usize) -> bool {
        if !self.owns_photo_search(view) || !view.query.preedit.is_empty() {
            return false;
        }
        let Some(hit) = view.rows.iter().find(|hit| hit.index == source) else {
            return false;
        };
        self.gallery.close_grid();
        self.index = source;
        self.load_checked(false, Some(hit.version));
        true
    }
    pub fn navigate(&mut self, direction: isize) {
        if self.scan_after_decode || self.discovering_neighbors() {
            self.deferred_navigation.steps =
                self.deferred_navigation.steps.saturating_add(direction);
        } else if self.paths.len() > 1 {
            self.select(Self::wrapped_index(self.index, direction, self.paths.len()));
        }
    }
    pub fn jump_to_endpoint(&mut self, last: bool) {
        if self.scan_after_decode || self.discovering_neighbors() {
            self.deferred_navigation = DeferredNavigation {
                endpoint: Some(last),
                steps: 0,
            };
        } else if let Some(end) = self.paths.len().checked_sub(1) {
            self.select(if last { end } else { 0 });
        }
    }
    fn wrapped_index(index: usize, steps: isize, len: usize) -> usize {
        (index + steps.rem_euclid(len as isize) as usize) % len
    }
    fn select(&mut self, target: usize) {
        // A no-op preserves the current frame, view state and in-flight work.
        if target != self.index {
            self.index = target;
            self.load(false);
        }
    }

    pub(crate) fn open_tile(&mut self, target: usize, path: &Path) {
        if self
            .paths
            .get(target)
            .is_some_and(|current| current == path)
        {
            if self.gallery.grid {
                self.gallery.close_grid();
            }
            if target == self.index {
                // An explicit open can refer to a file that was replaced
                // while its gallery page was on screen.
                self.load(false);
            } else {
                self.select(target);
            }
        }
    }
    fn load(&mut self, scan: bool) {
        self.load_checked(scan, None);
    }
    fn load_checked(&mut self, scan: bool, expected: Option<FileVersion>) {
        if let Some(reply) = &self.picture_reply
            && (scan || expected.is_none_or(|version| version.cache_key_bytes() != reply.version()))
        {
            return;
        }
        let Some(path) = self.paths.get(self.index).cloned() else {
            return;
        };
        self.generation = self.generation.wrapping_add(1);
        self.reset_crop();
        self.crop_notice = None;
        self.shown_version = None;
        self.cancel_overview();
        self.overview = None;
        self.overview_notice = None;
        self.regions = None;
        if let Some(cancelled) = &self.decode_cancelled {
            cancelled.store(true, Ordering::Relaxed);
        }
        if let Some(prefetch) = &self.prefetch {
            prefetch.cancelled.store(true, Ordering::Relaxed);
        }
        self.prefetch_attempted.clear();
        self.scan_after_decode = scan && self.paths.len() == 1;
        self.pending = Some(LoadRequest {
            path: path.clone(),
            scan: self.scan_after_decode,
            generation: self.generation,
            expected,
        });
        self.pending_scan = None;
        self.deferred_navigation = DeferredNavigation::default();
        if let Some(scanner) = &self.scanner {
            scanner.cancelled.store(true, Ordering::Relaxed);
        }
        self.image = None;
        self.message = "正在载入图片…".into();
        self.status = path.to_string_lossy().into_owned();
        self.start();
    }
    fn start(&mut self) {
        if self.worker.is_some() {
            return;
        }
        let Some(LoadRequest {
            path,
            scan,
            generation,
            expected,
        }) = self.pending.take()
        else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        self.worker = Some(rx);
        let cancelled = Arc::new(AtomicBool::new(false));
        self.decode_cancelled = Some(Arc::clone(&cancelled));
        let cache_index = self.cache.iter().position(|entry| entry.path == path);
        let cached = cache_index.and_then(|index| self.cache.remove(index));
        let ready = self.notifier();
        std::thread::spawn(move || {
            let image = match cached {
                Some(cached)
                    if expected.is_none_or(|expected| expected == cached.version)
                        && cached.is_current() =>
                {
                    Ok((LoadPresentation::Pixels(cached.image), cached.version))
                }
                _ => worker::load_for_view(&path, expected, &cancelled),
            };
            let image = image.map(|(image, version)| (image, Some(version)));
            // A superseded completion still releases this worker slot.
            // poll_decode checks the generation before admitting pixels.
            ready.publish(tx, (image, scan.then_some(path), generation));
        });
    }
    fn start_scan(&mut self) {
        if self.scanner.is_some() {
            return;
        }
        let Some((path, generation)) = self.pending_scan.take() else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        self.scanner = Some(ScanWorker {
            generation,
            receiver: rx,
            cancelled: Arc::clone(&cancelled),
        });
        let ready = self.notifier();
        std::thread::spawn(move || {
            if let Some(entries) =
                neighbors_until_cancelled(&path, || cancelled.load(Ordering::Relaxed))
            {
                ready.publish(tx, (entries, path));
            } else {
                // A replacement scan may be waiting for disconnection.
                drop(tx);
                ready.notify();
            }
        });
    }
    fn discovering_neighbors(&self) -> bool {
        self.scanner
            .as_ref()
            .is_some_and(|scanner| scanner.generation == self.generation)
            || self
                .pending_scan
                .as_ref()
                .is_some_and(|(_, generation)| *generation == self.generation)
    }
    pub fn collection_status(&self) -> String {
        let status = if self.discovering_neighbors() {
            "正在查找同目录图片…".into()
        } else {
            format!("{} / {}", self.index + 1, self.paths.len())
        };
        if let Some(regions) = &self.regions {
            format!(
                "{status} · {}{}",
                regions.status(),
                if self.overview_requested.is_some() || self.overview_job.is_some() {
                    " · 正在生成整图预览…"
                } else if let Some(notice) = &self.overview_notice {
                    notice.as_str()
                } else if self.overview.is_some() {
                    " · 整图采样预览"
                } else if self.image.is_none() && self.can_request_fit() {
                    " · 整图预览未载入，按 F 生成"
                } else if self.image.is_none() {
                    " · 整图预览超出预算，分区查看"
                } else {
                    ""
                }
            )
        } else {
            status
        }
    }
    pub fn loading(&self) -> bool {
        self.worker.is_some()
            || self.scanner.is_some()
            || self.prefetch.is_some()
            || self.gallery.loading()
            || self.crop_export.is_some()
            || self.overview_requested.is_some()
            || self.overview_job.is_some()
    }
    pub fn poll(&mut self) -> bool {
        let region_changed = self.regions.as_mut().is_some_and(tiles::Tiles::poll);
        let overview_changed = self.poll_overview();
        let decoded = self.poll_decode();
        let scanned = self.poll_scan();
        let thumbnail = self.gallery.poll();
        let exported = self.poll_crop_export();
        self.poll_prefetch();
        self.start_prefetch();
        if self
            .regions
            .as_ref()
            .and_then(|regions| regions.error.as_deref())
            == Some(CHANGED_IMAGE)
        {
            self.reset_crop();
            self.cancel_overview();
            self.overview = None;
            self.regions = None;
            self.image = None;
            self.shown_version = None;
            self.message = CHANGED_IMAGE.into();
        }
        overview_changed || region_changed || scanned || decoded || thumbnail || exported
    }
    pub(crate) fn cancel_overview(&mut self) {
        let active = self.overview_requested.take().is_some() || self.overview_job.is_some();
        self.overview_job = None;
        if active && let Some(regions) = &mut self.regions {
            regions.pause(false);
        }
    }
    pub(crate) fn request_actual(&mut self) {
        self.cancel_overview();
        self.fit = false;
        self.zoom = 1.;
        self.pan = (0., 0.);
    }
    pub(crate) fn can_request_fit(&self) -> bool {
        self.can_fit()
            || self
                .regions
                .as_ref()
                .is_some_and(tiles::Tiles::can_sample_fit)
    }
    pub(crate) fn request_fit(&mut self) {
        if self.gallery.grid || self.overview_requested.is_some() || self.overview_job.is_some() {
            return;
        }
        if self.can_fit() {
            self.fit = true;
            self.pan = (0., 0.);
        } else if self.can_request_fit() {
            self.overview_notice = None;
            self.overview_requested = Some(Instant::now() + Duration::from_secs(6));
            if let Some(regions) = &mut self.regions {
                // Existing tile may finish, but it must not start another
                // child ahead of the explicit fit request.
                regions.pause(true);
            }
            self.poll_overview();
        }
    }
    fn poll_overview(&mut self) -> bool {
        if let Some(job) = &self.overview_job {
            let result = match job.receiver.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return false,
                Err(mpsc::TryRecvError::Disconnected) => Err("整图预览解码器已关闭。".into()),
            };
            self.overview_job = None;
            let source = self
                .regions
                .as_ref()
                .and_then(tiles::Tiles::overview_source);
            let result = result.and_then(|image| {
                let source = source.ok_or(CHANGED_IMAGE)?;
                verify_image_source(&source.file, &source.path, source.version)?;
                let step = match source.geometry {
                    region::Geometry::Tiff(info) => info.overview().step,
                    region::Geometry::JpegSequential(..) => 8,
                    _ => return Err(CHANGED_IMAGE.into()),
                };
                let (w, h) = source.geometry.extent();
                if (image.width, image.height) != (w.div_ceil(step), h.div_ceil(step)) {
                    return Err("整图预览尺寸无效。".into());
                }
                Ok(RegionOverview {
                    image: surface(image)?,
                    step,
                })
            });
            match result {
                Ok(overview) => {
                    self.overview = Some(overview);
                    self.fit = true;
                    self.pan = (0., 0.);
                    self.overview_notice = None;
                }
                Err(error) => {
                    self.overview_notice = Some(format!(" · 整图预览失败：{error}"));
                    if let Some(regions) = &mut self.regions {
                        regions.pause(false);
                        if error == CHANGED_IMAGE {
                            regions.error = Some(error);
                        }
                    }
                }
            }
            return true;
        }
        let Some(deadline) = self.overview_requested else {
            return false;
        };
        let Some(regions) = &mut self.regions else {
            self.overview_requested = None;
            return true;
        };
        if Instant::now() >= deadline || regions.error.is_some() {
            self.overview_requested = None;
            self.overview_notice = Some(" · 整图预览未能启动".into());
            regions.pause(false);
            return true;
        }
        if !regions.idle() {
            return false;
        }
        let Some(source) = regions.overview_source() else {
            self.overview_requested = None;
            return true;
        };
        self.overview_requested = None;
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let wake = self.image_wake.callback();
        match std::thread::Builder::new()
            .name("viewer-region-overview".into())
            .spawn(move || {
                let result = if source.geometry.is_jpeg() {
                    worker::jpeg_overview(&source, &flag, deadline)
                } else {
                    worker::tiff_overview(&source, &flag, deadline)
                };
                if tx.send(result).is_ok()
                    && !flag.load(Ordering::Relaxed)
                    && let Some(wake) = wake
                {
                    wake();
                }
            }) {
            Ok(_) => {
                self.overview_job = Some(OverviewJob {
                    receiver: rx,
                    cancel,
                })
            }
            Err(e) => {
                self.overview_notice = Some(format!(" · 整图预览失败：{e}"));
                regions.pause(false);
            }
        }
        true
    }
    fn poll_prefetch(&mut self) {
        let Some(worker) = &self.prefetch else {
            return;
        };
        let result = match worker.receiver.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return,
            result => result,
        };
        let generation = worker.generation;
        self.prefetch = None;
        if generation == self.generation
            && let Ok(Some(entry)) = result
        {
            let bytes = entry.bytes();
            self.cache.insert(entry, bytes);
        }
    }
    fn start_prefetch(&mut self) {
        if self.prefetch.is_some()
            || self.worker.is_some()
            || self.image.is_none()
            || self.scan_after_decode
            || self.discovering_neighbors()
            || self.paths.len() < 2
        {
            return;
        }
        let neighbors = [
            Self::wrapped_index(self.index, 1, self.paths.len()),
            Self::wrapped_index(self.index, -1, self.paths.len()),
        ];
        self.cache.retain(|entry| {
            neighbors
                .iter()
                .any(|&index| self.paths[index] == entry.path)
        });
        let path = neighbors
            .iter()
            .map(|&index| &self.paths[index])
            .find(|path| {
                !self.prefetch_attempted.contains(path)
                    && !self.cache.iter().any(|entry| &entry.path == *path)
            })
            .cloned();
        let Some(path) = path else {
            return;
        };
        self.prefetch_attempted.push(path.clone());
        let (tx, rx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        self.prefetch = Some(PrefetchWorker {
            generation: self.generation,
            receiver: rx,
            cancelled: Arc::clone(&cancelled),
        });
        let budget = PREFETCH_WORKING_BYTES - self.cache.bytes() as u64;
        std::thread::spawn(move || {
            let result = worker::decode_for_view(&path, Some(budget), None, &cancelled)
                .ok()
                .map(|(image, version)| CachedImage {
                    path,
                    version,
                    image,
                });
            let _ = tx.send(result);
        });
    }
    fn poll_decode(&mut self) -> bool {
        let Some(worker) = &self.worker else {
            return false;
        };
        let result = match worker.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(_) => {
                self.worker = None;
                self.decode_cancelled = None;
                if self.pending.is_none() {
                    // The current decode will never produce a scan. An older
                    // worker's failure must not abandon the pending open.
                    self.scan_after_decode = false;
                    self.deferred_navigation = DeferredNavigation::default();
                    self.message = "图片解码失败".into();
                }
                self.start();
                return true;
            }
        };
        self.worker = None;
        self.decode_cancelled = None;
        let (decoded, scan, generation) = result;
        if generation != self.generation {
            self.start();
            return true;
        }
        self.scan_after_decode = false;
        let presentation = decoded.and_then(|(image, version)| match image {
            LoadPresentation::Pixels(mut image) => {
                let region = image.region.take();
                surface(image).map(|image| (Some(image), region, version))
            }
            LoadPresentation::RegionsOnly(source) => Ok((None, Some(source), version)),
        });
        match presentation {
            Ok((image, region, version)) => {
                self.image = image;
                self.regions = region.map(|source| {
                    let mut tiles = tiles::Tiles::new(*source);
                    tiles.set_wake(self.image_wake.callback());
                    tiles
                });
                self.shown_version = version;
                if self.image.is_some()
                    && !self.picture_capture()
                    && let (Some(path), Some(version)) = (self.paths.get(self.index), version)
                {
                    jwm_content_recent::publish(
                        path.clone(),
                        jwm_content_recent::Kind::Image,
                        version,
                    );
                }
                self.rotation = 0;
                self.flip_x = false;
                self.flip_y = false;
                self.fit = self.image.is_some();
                self.zoom = if self.image.is_none() { 1. } else { self.zoom };
                self.pan = (0., 0.);
                if self.picture_capture() {
                    self.toggle_crop();
                }
            }
            Err(error) => {
                self.message = format!("无法打开图片\n{error}\n← → 切换或 Ctrl+O 打开其他图片");
                self.status = "载入失败".into();
            }
        }
        // Publish the requested image (or its error) before discovering
        // neighbors. An older directory scan cannot block the decoder.
        self.pending_scan = scan.map(|path| (path, generation));
        self.start_scan();
        true
    }
    fn poll_scan(&mut self) -> bool {
        let Some(scanner) = &self.scanner else {
            return false;
        };
        let generation = scanner.generation;
        let result = match scanner.receiver.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return false,
            result => result,
        };
        self.scanner = None;
        let current = generation == self.generation;
        if current {
            let request = std::mem::take(&mut self.deferred_navigation);
            if let Ok((paths, path)) = result
                && let Some(index) = paths.iter().position(|candidate| candidate == &path)
            {
                self.paths = paths.into();
                self.index = index;
                self.gallery.reset(index);
                let anchor = match request.endpoint {
                    Some(true) => self.paths.len() - 1,
                    Some(false) => 0,
                    None => index,
                };
                // Coalesce input into one decode after discovery, not one per key.
                self.select(Self::wrapped_index(anchor, request.steps, self.paths.len()));
            }
        }
        self.start_scan();
        // Even a disconnected current scanner changes the collection status.
        current
    }
    pub fn dimensions(&self) -> (f64, f64) {
        let Some((width, height)) = self.image_extent() else {
            return (1., 1.);
        };
        if self.rotation.is_multiple_of(2) {
            (width as f64, height as f64)
        } else {
            (height as f64, width as f64)
        }
    }

    pub fn image_transform(&self, area: Rect) -> Option<Matrix> {
        let (width, height) = self.image_extent()?;
        let scale = self.scale(area.w, area.h);
        let (x, y) = self.paint_center((
            area.x + area.w / 2. + self.pan.0,
            area.y + area.h / 2. + self.pan.1,
        ));
        let mut matrix = Matrix::identity();
        matrix.translate(x, y);
        matrix.scale(scale, scale);
        matrix.rotate(f64::from(self.rotation) * std::f64::consts::FRAC_PI_2);
        matrix.scale(
            if self.flip_x { -1. } else { 1. },
            if self.flip_y { -1. } else { 1. },
        );
        matrix.translate(-f64::from(width) / 2., -f64::from(height) / 2.);
        Some(matrix)
    }

    pub fn paint_image(&mut self, context: &cairo::Context, area: Rect, transform: Matrix) {
        let downsampled =
            !self.actual_pixels() && transform.xx().hypot(transform.yx()) * self.device_scale < 1.;
        if let Some(regions) = &mut self.regions {
            if let Some(overview) = &self.overview
                && downsampled
            {
                regions.pause(true);
                let (w, h) = regions.extent();
                let _ = context.save();
                context.rectangle(0., 0., w as f64, h as f64);
                context.clip();
                context.scale(f64::from(overview.step), f64::from(overview.step));
                let _ = context.set_source_surface(&overview.image, 0., 0.);
                context.source().set_extend(cairo::Extend::Pad);
                context.source().set_filter(cairo::Filter::Bilinear);
                let _ = context.paint();
                let _ = context.restore();
                return;
            }
            regions.pause(self.overview_requested.is_some() || self.overview_job.is_some());
            if let Some(image) = &self.image {
                let _ = context.save();
                let (w, h) = regions.extent();
                context.rectangle(0., 0., w as f64, h as f64);
                context.clip();
                context.scale(
                    w as f64 / image.width() as f64,
                    h as f64 / image.height() as f64,
                );
                let _ = context.set_source_surface(image, 0., 0.);
                context.source().set_extend(cairo::Extend::Pad);
                let _ = context.paint();
                let _ = context.restore();
            }
            regions.paint(context, area, transform, self.device_scale);
        } else if let Some(image) = &self.image {
            let _ = context.set_source_surface(image, 0., 0.);
            context.source().set_filter(if self.actual_pixels() {
                cairo::Filter::Nearest
            } else {
                cairo::Filter::Bilinear
            });
            let _ = context.paint();
        }
    }
    pub fn cropping(&self) -> bool {
        self.crop.is_some()
    }

    pub fn can_export_crop(&self) -> bool {
        self.crop.is_some() && self.shown_version.is_some() && self.crop_export.is_none()
    }

    pub fn toggle_crop(&mut self) {
        if self.cropping() {
            self.reset_crop();
        } else if let Some(image) = &self.image
            && self.shown_version.is_some()
            && !self.gallery.grid
        {
            self.crop = Some(if let Some(regions) = &self.regions {
                crop::Selection::centered_extent(regions.extent())
            } else {
                crop::Selection::centered(image)
            });
            self.crop_notice = None;
        }
    }

    pub fn reset_crop(&mut self) {
        self.crop = None;
        self.crop_notice = None;
        if let Some(export) = &self.crop_export {
            export.cancelled.store(true, Ordering::Relaxed);
        }
    }

    pub(crate) fn has_navigation_source(&self) -> bool {
        self.image_extent().is_some()
    }
    pub(crate) fn can_fit(&self) -> bool {
        self.image.is_some() || self.overview.is_some()
    }
    pub(crate) fn can_crop(&self) -> bool {
        self.image.is_some()
    }
    fn image_extent(&self) -> Option<(u32, u32)> {
        self.regions.as_ref().map(tiles::Tiles::extent).or_else(|| {
            self.image
                .as_ref()
                .map(|image| (image.width() as u32, image.height() as u32))
        })
    }
    pub fn crop_begin(&mut self, area: Rect, cursor: (f64, f64)) {
        if let (Some(transform), Some(extent), Some(crop)) = (
            self.image_transform(area),
            self.image_extent(),
            &mut self.crop,
        ) {
            crop.begin(&transform, cursor, extent);
            self.crop_notice = None;
        }
    }

    pub fn crop_drag(&mut self, area: Rect, cursor: (f64, f64)) {
        if let (Some(transform), Some(extent), Some(crop)) = (
            self.image_transform(area),
            self.image_extent(),
            &mut self.crop,
        ) {
            crop.drag(&transform, cursor, extent);
        }
    }

    pub fn crop_release(&mut self) {
        if let Some(crop) = &mut self.crop {
            crop.release();
        }
    }

    pub fn crop_nudge(&mut self, (dx, dy): (i32, i32), resize: bool) {
        if let (Some(extent), Some(crop)) = (self.image_extent(), &mut self.crop) {
            let delta = if resize {
                if self.rotation.is_multiple_of(2) {
                    (dx, dy)
                } else {
                    (dy, dx)
                }
            } else {
                let (x, y) = match self.rotation {
                    0 => (dx, dy),
                    1 => (dy, -dx),
                    2 => (-dx, -dy),
                    _ => (-dy, dx),
                };
                (
                    if self.flip_x { -x } else { x },
                    if self.flip_y { -y } else { y },
                )
            };
            crop.nudge(delta, resize, extent);
            self.crop_notice = None;
        }
    }

    pub fn draw_crop(&self, context: &cairo::Context, area: Rect, transform: &Matrix) {
        if let (Some(extent), Some(selection)) = (self.image_extent(), &self.crop) {
            selection.draw(context, transform, area, extent);
        }
    }

    pub fn crop_status(&self) -> Option<String> {
        if self.crop_export.is_some() {
            return Some("正在导出裁剪 PNG…".into());
        }
        if let Some(notice) = &self.crop_notice {
            return Some(notice.clone());
        }
        self.crop.as_ref().map(|selection| {
            let (width, height) = self.crop_plan(selection.pixels).dimensions();
            let action = if self.picture_capture() { "发送引用" } else { "另存" };
            format!("裁剪 {width} × {height} · 拖动选区 · 方向键移动 · Shift+方向键调整 · Enter {action} · Esc 取消")
        })
    }

    pub fn crop_destination(&self) -> Option<PathBuf> {
        let source = self.paths.get(self.index)?;
        let mut name = source.file_stem()?.to_os_string();
        name.push("-crop.png");
        Some(source.with_file_name(name))
    }

    fn crop_plan(&self, pixels: crop::Pixels) -> crop::CropPlan {
        crop::CropPlan {
            pixels,
            rotation: self.rotation,
            flip_x: self.flip_x,
            flip_y: self.flip_y,
        }
    }

    pub fn export_crop(&mut self, mut target: PathBuf) -> Result<(), String> {
        let Some((selection, version, source)) = self
            .crop
            .as_ref()
            .zip(self.shown_version)
            .and_then(|(selection, version)| {
                self.paths
                    .get(self.index)
                    .map(|path| (selection, version, path.clone()))
            })
        else {
            return Err("请先选取裁剪区域。".into());
        };
        if self.crop_export.is_some() {
            return Err("请等当前导出结束。".into());
        }
        let plan = self.crop_plan(selection.pixels);
        if !plan.valid() {
            return Err("裁剪范围超过 1600 万像素。".into());
        }
        match target.extension() {
            None => {
                target.set_extension("png");
            }
            Some(extension) if extension.eq_ignore_ascii_case("png") => {}
            _ => return Err("请选择 .png 文件名。".into()),
        }
        let (send, result) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancelled);
        let worker_target = target.clone();
        std::thread::Builder::new()
            .name("jwm-crop-export".into())
            .spawn(move || {
                let _ = send.send(crop::export(
                    &source,
                    version,
                    &worker_target,
                    plan,
                    &worker_cancel,
                ));
            })
            .map_err(|error| error.to_string())?;
        self.crop_export = Some(CropExport {
            generation: self.generation,
            target,
            result,
            cancelled,
        });
        Ok(())
    }

    fn poll_crop_export(&mut self) -> bool {
        let Some(export) = &self.crop_export else {
            return false;
        };
        let result = match export.result.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => Err("裁剪导出异常结束。".into()),
            Ok(result) => result,
        };
        if export.generation == self.generation {
            self.crop_notice = Some(match result {
                Ok(()) => format!("已另存 PNG · {}", export.target.display()),
                Err(error) => format!("无法另存裁剪：{error}"),
            });
        }
        self.crop_export = None;
        true
    }
    fn fit_scale(&self, width: f64, height: f64) -> f64 {
        let (w, h) = self.dimensions();
        (width / w).min(height / h)
    }

    pub fn set_device_scale(&mut self, scale: f64) {
        if scale.is_finite() && scale > 0. {
            self.device_scale = scale;
        }
    }

    pub fn scale(&self, width: f64, height: f64) -> f64 {
        if self.fit {
            self.fit_scale(width, height)
        } else {
            self.zoom / self.device_scale
        }
    }

    pub fn actual_pixels(&self) -> bool {
        !self.fit && self.zoom == 1.
    }

    pub fn paint_center(&self, center: (f64, f64)) -> (f64, f64) {
        if !self.actual_pixels() {
            return center;
        }
        let (width, height) = self.dimensions();
        // Align the rotated source's top-left edge to the backing pixel grid.
        // Snap only the paint position; do not quantize interactive pan state.
        let snap = |center: f64, extent: f64| {
            let half = extent / 2.;
            ((center * self.device_scale - half).round() + half) / self.device_scale
        };
        (snap(center.0, width), snap(center.1, height))
    }

    pub fn clamp_pan(&mut self, width: f64, height: f64) {
        let (w, h) = self.dimensions();
        let scale = self.scale(width, height);
        let max_x = ((w * scale - width) / 2.).max(0.);
        let max_y = ((h * scale - height) / 2.).max(0.);
        self.pan.0 = self.pan.0.clamp(-max_x, max_x);
        self.pan.1 = self.pan.1.clamp(-max_y, max_y);
    }

    pub fn rotate_clockwise(&mut self, width: f64, height: f64) {
        if !self.has_navigation_source() {
            return;
        }
        self.clamp_pan(width, height);
        self.rotation = (self.rotation + 1) % 4;
        // Rotate the pan with the pixels so the same image point stays at
        // the viewport center, unless an image edge has to be clamped.
        self.pan = (-self.pan.1, self.pan.0);
        self.clamp_pan(width, height);
    }

    pub(crate) fn mirror(&mut self, horizontal: bool, width: f64, height: f64) {
        if !self.has_navigation_source() {
            return;
        }
        if horizontal ^ (self.rotation % 2 == 1) {
            self.flip_x = !self.flip_x;
        } else {
            self.flip_y = !self.flip_y;
        }
        if horizontal {
            self.pan.0 = -self.pan.0;
        } else {
            self.pan.1 = -self.pan.1;
        }
        self.clamp_pan(width, height);
    }

    pub fn zoom_at(&mut self, factor: f64, width: f64, height: f64, anchor: (f64, f64)) {
        if !self.has_navigation_source() || width <= 0. || height <= 0. {
            return;
        }
        self.clamp_pan(width, height);
        let old_scale = self.scale(width, height);
        self.zoom_by(factor, width, height);
        let new_scale = self.scale(width, height);
        if new_scale == old_scale {
            return;
        }
        let ratio = new_scale / old_scale;
        // Preserve the rendered image point under the pointer, unless the
        // new pan would expose blank space past an image edge.
        self.pan.0 = anchor.0 - (anchor.0 - self.pan.0) * ratio;
        self.pan.1 = anchor.1 - (anchor.1 - self.pan.1) * ratio;
        self.clamp_pan(width, height);
    }

    pub fn zoom_by(&mut self, factor: f64, width: f64, height: f64) {
        if !self.has_navigation_source() || !factor.is_finite() || factor <= 0. {
            return;
        }
        self.cancel_overview();
        let fit = self.fit_scale(width, height) * self.device_scale;
        if !fit.is_finite() || fit <= 0. {
            return;
        }
        let current = if self.fit { fit } else { self.zoom };
        // Fit can display very large or tiny images beyond the normal zoom
        // limits. Include fit and the current scale in the range so stepping
        // after Fit (or after resizing) never zooms in the opposite direction.
        let minimum = if self.can_fit() {
            0.05_f64.min(fit).min(current)
        } else {
            1.
        };
        let maximum = 16_f64.max(fit).max(current);
        let next = (current * factor).clamp(minimum, maximum);
        if next != current {
            self.zoom = next;
            self.fit = false;
        }
    }
}
fn premultiply_cairo_scalar(bytes: &mut [u8]) {
    for p in bytes.as_chunks_mut::<4>().0 {
        if p[3] == 255 {
            #[cfg(target_endian = "little")]
            p.swap(0, 2);
            #[cfg(target_endian = "big")]
            p.rotate_right(1);
            continue;
        }
        let a = u32::from(p[3]);
        let value = (a << 24)
            | ((u32::from(p[0]) * a / 255) << 16)
            | ((u32::from(p[1]) * a / 255) << 8)
            | (u32::from(p[2]) * a / 255);
        p.copy_from_slice(&value.to_ne_bytes());
    }
}

#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
fn premultiply_cairo_sse2(bytes: &mut [u8]) {
    use std::arch::x86_64::*;
    let (blocks, tail) = bytes.as_chunks_mut::<16>();
    // SAFETY: the compile-time target guarantees SSE2. Each iteration uses a complete
    // 16-byte block and unaligned loads/stores; no references escape.
    unsafe {
        let zero = _mm_setzero_si128();
        let ones = _mm_set1_epi16(1);
        let amask = _mm_set_epi16(-1, 0, 0, 0, -1, 0, 0, 0);
        let rgbmask = _mm_xor_si128(amask, _mm_set1_epi16(-1));
        for block in blocks {
            let raw = _mm_loadu_si128(block.as_ptr().cast());
            // Opaque blocks only need an endian-local red/blue exchange.
            if _mm_movemask_epi8(_mm_cmpeq_epi8(raw, _mm_set1_epi8(-1))) & 0x8888 == 0x8888 {
                let ag = _mm_and_si128(raw, _mm_set1_epi32(0xff00ff00u32 as i32));
                let red = _mm_slli_epi32::<16>(_mm_and_si128(raw, _mm_set1_epi32(0x000000ff)));
                let blue = _mm_srli_epi32::<16>(_mm_and_si128(raw, _mm_set1_epi32(0x00ff0000)));
                _mm_storeu_si128(
                    block.as_mut_ptr().cast(),
                    _mm_or_si128(ag, _mm_or_si128(red, blue)),
                );
                continue;
            }
            let lo = _mm_unpacklo_epi8(raw, zero);
            let hi = _mm_unpackhi_epi8(raw, zero);
            // Each 16-bit product is at most 65025. Adding 1 and its
            // high byte cannot overflow; the final shift is exact floor(x/255).
            // Preserve alpha rather than multiplying it by itself.
            let transform = |p: __m128i| {
                let a = _mm_shufflehi_epi16::<255>(_mm_shufflelo_epi16::<255>(p));
                let x = _mm_mullo_epi16(p, a);
                let q = _mm_srli_epi16::<8>(_mm_add_epi16(
                    _mm_add_epi16(x, ones),
                    _mm_srli_epi16::<8>(x),
                ));
                let q = _mm_or_si128(_mm_and_si128(q, rgbmask), _mm_and_si128(p, amask));
                // [R,G,B,A] -> [B,G,R,A]
                _mm_shufflehi_epi16::<198>(_mm_shufflelo_epi16::<198>(q))
            };
            let out = _mm_packus_epi16(transform(lo), transform(hi));
            _mm_storeu_si128(block.as_mut_ptr().cast(), out);
        }
    }
    premultiply_cairo_scalar(tail);
}
fn premultiply_cairo(bytes: &mut [u8]) {
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    premultiply_cairo_sse2(bytes);
    #[cfg(not(all(target_arch = "x86_64", target_feature = "sse2")))]
    premultiply_cairo_scalar(bytes);
}

pub(crate) fn prepare_surface_pixels(mut decoded: DecodedImage) -> PreparedImage {
    premultiply_cairo(&mut decoded.pixels);
    decoded.into()
}

pub(crate) fn surface(decoded: PreparedImage) -> Result<ImageSurface, String> {
    ImageSurface::create_for_data(
        decoded.pixels,
        Format::ARgb32,
        decoded.width as i32,
        decoded.height as i32,
        decoded.width as i32 * 4,
    )
    .map_err(|e| e.to_string())
}

impl Drop for Viewer {
    fn drop(&mut self) {
        if let Some(export) = &self.crop_export {
            export.cancelled.store(true, Ordering::Relaxed);
        }
        if let Some(cancelled) = &self.decode_cancelled {
            cancelled.store(true, Ordering::Relaxed);
        }
        if let Some(prefetch) = &self.prefetch {
            prefetch.cancelled.store(true, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cairo_premultiply_matches_all_alpha_channel_pairs_and_unaligned_tails() {
        let mut input = Vec::with_capacity(4 * 65536);
        for a in 0..=255u8 {
            for v in 0..=255u8 {
                input.extend_from_slice(&[v, v.wrapping_add(37), v.wrapping_sub(97), a]);
            }
        }
        let mut expected = input.clone();
        super::premultiply_cairo_scalar(&mut expected);
        let allocation = input.as_ptr();
        super::premultiply_cairo(&mut input);
        assert_eq!(input, expected);
        assert_eq!(input.as_ptr(), allocation);

        for alpha_mask in 0..16 {
            let mut block = [255u8; 16];
            for (i, pixel) in block.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                *pixel = [
                    255,
                    23 + i as u8,
                    199,
                    if alpha_mask & (1 << i) != 0 { 255 } else { 113 },
                ];
            }
            let mut expected = block;
            super::premultiply_cairo_scalar(&mut expected);
            super::premultiply_cairo(&mut block);
            assert_eq!(block, expected, "opaque mask={alpha_mask}");
        }

        // Include opaque blocks, mixed blocks, every sub-vector length,
        // unaligned addresses and trailing bytes outside a whole pixel.
        for offset in 0..16 {
            for length in 0..=79 {
                let mut data = vec![0xa5; offset + length + 16];
                for (i, pixel) in data[offset..offset + length]
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .enumerate()
                {
                    *pixel = [
                        i as u8,
                        127,
                        255 - i as u8,
                        if i % 5 == 0 { 19 } else { 255 },
                    ];
                }
                let mut expected = data.clone();
                super::premultiply_cairo_scalar(&mut expected[offset..offset + length]);
                super::premultiply_cairo(&mut data[offset..offset + length]);
                assert_eq!(data, expected, "offset={offset} length={length}");
            }
        }
    }

    #[test]
    fn image_completion_resolves_the_live_owner_after_publication() {
        let mut owner = Viewer::new(Vec::new());
        let early = owner.notifier();
        let (publish, receive) = mpsc::channel();
        let receive = std::sync::Mutex::new(receive);
        let (send, wakes) = mpsc::channel();
        owner.install_image_wake(Arc::new(move || {
            send.send(receive.lock().unwrap().try_recv().unwrap())
                .unwrap();
        }));
        early.publish(publish, 42);
        assert_eq!(wakes.try_recv().unwrap(), 42);

        let (publish, gone) = mpsc::channel();
        drop(gone);
        early.publish(publish, 43);
        assert!(wakes.try_recv().is_err());
        drop(owner);
        let (publish, receive) = mpsc::channel();
        early.publish(publish, 44);
        assert_eq!(receive.try_recv().unwrap(), 44);
        assert!(matches!(
            wakes.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn undelivered_image_wake_leaves_the_completion_for_regular_polling() {
        let mut viewer = Viewer::new(Vec::new());
        let (event, gone) = mpsc::channel();
        drop(gone);
        viewer.install_image_wake(Arc::new(move || {
            assert!(event.send(()).is_err());
        }));
        let (send, receive) = mpsc::channel();
        viewer.worker = Some(receive);
        viewer
            .notifier()
            .publish(send, (Err("test error".into()), None, viewer.generation));
        assert!(viewer.poll());
        assert!(viewer.message.contains("test error"));
        assert!(!viewer.loading());
    }

    #[test]
    fn image_navigation_scan_metadata_and_search_complete_without_timer_ticks() {
        let dir = std::env::temp_dir().join(format!("jwm-image-wake-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let one = dir.join("one.png");
        let two = dir.join("two.png");
        image::RgbaImage::new(3, 2).save(&one).unwrap();
        image::RgbaImage::new(7, 4).save(&two).unwrap();
        let mut viewer = Viewer::new(Vec::new());
        let (send, wakes) = mpsc::channel();
        viewer.install_image_wake(Arc::new(move || {
            let _ = send.send(());
        }));
        let wait = || {
            wakes
                .recv_timeout(Duration::from_secs(4))
                .expect("Image wake")
        };

        viewer.open(vec![one]);
        viewer.open(vec![two.clone()]);
        wait();
        assert!(viewer.poll_decode());
        assert!(viewer.image.is_none(), "stale image was admitted");
        wait();
        assert!(viewer.poll_decode());
        assert_eq!(viewer.dimensions(), (7., 4.));
        wait();
        assert!(viewer.poll_scan());
        assert_eq!(viewer.paths.len(), 2);
        assert_eq!(viewer.paths[viewer.index], two);

        let mut info = viewer.image_metadata().unwrap();
        wait();
        assert!(info.poll() && !info.loading());
        let mut search = viewer.photo_search(1).unwrap();
        let finish = |view: &mut PhotoSearch| {
            while view.loading() {
                wait();
                view.poll();
            }
        };
        finish(&mut search);
        assert_eq!(search.rows.len(), 2);
        for query in ["name:one", "name:two"] {
            search.query.text = query.into();
            search.query.revision += 1;
            search.refresh();
        }
        finish(&mut search);
        assert_eq!(search.rows.len(), 1);
        assert_eq!(search.rows[0].index, viewer.index);
        drop(search);
        drop(viewer);
        fs::remove_dir_all(dir).unwrap();
    }

    fn cached_image(path: &Path) -> CachedImage {
        let (image, version) = decode_versioned_image(path, None).unwrap();
        CachedImage {
            path: path.to_owned(),
            version,
            image: prepare_image(image),
        }
    }

    #[test]
    #[ignore = "serial shared-codec admission; explicitly run by native CI"]
    fn oversized_jpeg_navigation_uses_one_atomic_visible_batch() {
        use jwm_content_image::jpeg_fd::{JpegRegionError, probe_jpeg_fd};
        let root = std::env::temp_dir().join(format!("jwm-jpeg-navigation-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let path = root.join("large.jpg");
        let (w, h) = (8192u32, 8194u32);
        let shade = |x: u32, y: u32| 40 + ((x / 256 * 29 + y / 256 * 47) % 180) as u8;
        let mut pixels = vec![0; (w * h) as usize];
        for y in 0..h {
            for x in (0..w).step_by(256) {
                let start = (y * w + x) as usize;
                pixels[start..start + 256].fill(shade(x, y));
            }
        }
        image::codecs::jpeg::JpegEncoder::new_with_quality(File::create(&path).unwrap(), 100)
            .encode(&pixels, w, h, image::ExtendedColorType::L8)
            .unwrap();
        drop(pixels);
        let (file, version) = open_image_file(&path).unwrap();
        let flag = AtomicBool::new(false);
        match probe_jpeg_fd(&file, version.byte_len(), &flag) {
            Ok(size) => assert_eq!(size, (w, h)),
            Err(JpegRegionError::Unsupported)
                if std::env::var_os("JWM_REQUIRE_JPEG_REGIONS").is_none() =>
            {
                return;
            }
            error => panic!("native JPEG fixture rejected: {error:?}"),
        }
        assert!(worker::load_for_view(&path, Some(version), &flag).is_err());
        let mut viewer = Viewer::new(vec![path.clone()]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !viewer.has_navigation_source() && Instant::now() < deadline {
            viewer.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(viewer.has_navigation_source(), "{}", viewer.message);
        assert_eq!(viewer.shown_version, Some(version));
        assert_eq!(viewer.dimensions(), (w as f64, h as f64));
        assert!(viewer.actual_pixels() && !viewer.can_fit() && viewer.can_request_fit());
        viewer.zoom_by(0.5, 960., 540.);
        assert_eq!(viewer.zoom, 1.);
        let (vw, vh) = (960, 540);
        let area = Rect::new(0., 0., f64::from(vw), f64::from(vh));
        for pan in [0., -600., 0.] {
            viewer.pan = (pan, 0.);
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let mut canvas = ImageSurface::create(Format::ARgb32, vw, vh).unwrap();
                let cr = cairo::Context::new(&canvas).unwrap();
                cr.set_source_rgb(1., 0., 1.);
                cr.paint().unwrap();
                let transform = viewer.image_transform(area).unwrap();
                cr.transform(transform);
                viewer.paint_image(&cr, area, transform);
                drop(cr);
                let inverse = transform.try_invert().unwrap();
                let stride = canvas.stride() as usize;
                let data = canvas.data().unwrap();
                let exact = (0..vh).all(|y| {
                    (0..vw).all(|x| {
                        let (sx, sy) =
                            inverse.transform_point(f64::from(x) + 0.5, f64::from(y) + 0.5);
                        let v = shade(sx.floor() as u32, sy.floor() as u32);
                        let at = y as usize * stride + x as usize * 4;
                        data[at..at + 4] == u32::from_be_bytes([255, v, v, v]).to_ne_bytes()
                    })
                });
                if exact {
                    break;
                }
                assert!(Instant::now() < deadline, "{}", viewer.collection_status());
                viewer.poll();
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(viewer.shown_version, Some(version));
        }
        let source = viewer.regions.as_ref().unwrap().overview_source().unwrap();
        assert!(
            worker::jpeg_overview(
                &source,
                &AtomicBool::new(true),
                Instant::now() + Duration::from_secs(6)
            )
            .is_err()
        );
        assert!(worker::jpeg_overview(&source, &flag, Instant::now()).is_err());
        viewer.request_fit();
        let deadline = Instant::now() + Duration::from_secs(8);
        while viewer.overview.is_none() && Instant::now() < deadline && viewer.loading() {
            viewer.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            viewer.fit && viewer.can_fit(),
            "{}",
            viewer.collection_status()
        );
        assert!(!viewer.can_crop() && viewer.image.is_none());
        let overview = viewer.overview.as_mut().unwrap();
        assert_eq!(overview.step, 8);
        let (ow, oh) = (w.div_ceil(8), h.div_ceil(8));
        assert_eq!(
            (overview.image.width(), overview.image.height()),
            (ow as i32, oh as i32)
        );
        let stride = overview.image.stride() as usize;
        let pixels = overview.image.data().unwrap();
        for y in 0..oh {
            for x in 0..ow {
                let v = shade(x * 8, (y * 8).min(h - 1));
                let at = y as usize * stride + x as usize * 4;
                assert_eq!(
                    pixels[at..at + 4],
                    u32::from_be_bytes([255, v, v, v]).to_ne_bytes()
                );
            }
        }
        drop(pixels);
        viewer.request_actual();
        assert!(viewer.actual_pixels() && viewer.overview.is_some());
        viewer.request_fit();
        assert!(viewer.fit && viewer.overview.is_some());
        let replacement = root.join("replacement");
        let output = File::create(&replacement).unwrap();
        output.set_len(version.byte_len()).unwrap();
        drop(output);
        fs::rename(&replacement, &path).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while viewer.has_navigation_source() && Instant::now() < deadline {
            viewer.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!viewer.has_navigation_source() && viewer.shown_version.is_none());
        assert!(viewer.overview.is_none());
    }

    #[test]
    fn oversized_tiff_navigation_without_overview_keeps_exact_pixels_and_source_identity() {
        use std::{
            os::unix::fs::FileExt,
            time::{Duration, Instant},
        };
        let root = std::env::temp_dir().join(format!("jwm-tiff-navigation-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let path = root.join("odd.tiff");
        let (w, h, tile) = (16001u32, 4501u32, 256u32);
        let n = w.div_ceil(tile) * h.div_ceil(tile);
        let block = tile * tile * 3;
        let bits = 8 + 2 + 12 * 12 + 4;
        let offsets = bits + 6;
        let counts = offsets + n * 4;
        let data = counts + n * 4;
        let mut header = b"II".to_vec();
        header.extend(42u16.to_le_bytes());
        header.extend(8u32.to_le_bytes());
        header.extend(12u16.to_le_bytes());
        for (id, kind, count, value) in [
            (256u16, 4u16, 1, w),
            (257, 4, 1, h),
            (258, 3, 3, bits),
            (259, 3, 1, 1),
            (262, 3, 1, 2),
            (274, 3, 1, 1),
            (277, 3, 1, 3),
            (284, 3, 1, 1),
            (322, 4, 1, tile),
            (323, 4, 1, tile),
            (324, 4, n, offsets),
            (325, 4, n, counts),
        ] {
            header.extend(id.to_le_bytes());
            header.extend(kind.to_le_bytes());
            header.extend(count.to_le_bytes());
            header.extend(value.to_le_bytes());
        }
        header.extend(0u32.to_le_bytes());
        header.extend([8, 0, 8, 0, 8, 0]);
        for i in 0..n {
            header.extend((data + i * block).to_le_bytes());
        }
        for _ in 0..n {
            header.extend(block.to_le_bytes());
        }
        fs::write(&path, header).unwrap();
        let write = fs::OpenOptions::new().write(true).open(&path).unwrap();
        write.set_len(u64::from(data + n * block)).unwrap();
        let samples = [
            (w / 2, h / 2, [0x12, 0x34, 0x56]),
            (w - 1, h - 1, [0x78, 0x9a, 0xbc]),
        ];
        for (x, y, rgb) in samples {
            let index = (y / tile) * w.div_ceil(tile) + x / tile;
            write
                .write_all_at(
                    &rgb,
                    u64::from(data + index * block + ((y % tile) * tile + x % tile) * 3),
                )
                .unwrap();
        }
        let fit_markers = [
            (1600u32, 1600u32, [31, 92, 157]),
            (12800, 3200, [211, 73, 19]),
        ];
        for (x, y, rgb) in fit_markers {
            let index = (y / tile) * w.div_ceil(tile) + x / tile;
            write
                .write_all_at(
                    &rgb,
                    u64::from(data + index * block + ((y % tile) * tile + x % tile) * 3),
                )
                .unwrap();
        }
        drop(write);
        let version = FileVersion::from(&path.metadata().unwrap());
        // Explicit capture must never present a navigation-only result.
        assert!(worker::load_for_view(&path, Some(version), &AtomicBool::new(false)).is_err());
        let small = root.join("small.tiff");
        image::RgbImage::from_pixel(3, 2, image::Rgb([12, 34, 56]))
            .save(&small)
            .unwrap();
        let (LoadPresentation::Pixels(small_image), _) =
            worker::load_for_view(&small, None, &AtomicBool::new(false)).unwrap()
        else {
            panic!("normal TIFF open must retain complete pixels");
        };
        assert_eq!((small_image.width, small_image.height), (3, 2));
        fs::remove_file(small).unwrap();
        let mut viewer = Viewer::new(vec![path.clone()]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !viewer.has_navigation_source() && Instant::now() < deadline {
            viewer.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(viewer.has_navigation_source(), "{}", viewer.message);
        assert!(viewer.image.is_none());
        assert_eq!(viewer.shown_version, Some(version));
        assert!(!viewer.fit && !viewer.can_fit() && viewer.actual_pixels());
        assert_eq!(viewer.dimensions(), (w as f64, h as f64));
        assert!(viewer.collection_status().contains("整图预览未载入"));
        viewer.toggle_crop();
        assert!(!viewer.cropping() && !viewer.can_export_crop());
        viewer.zoom_by(0.5, 48., 32.);
        assert_eq!(viewer.zoom, 1.);
        let area = Rect::new(0., 0., 48., 32.);
        for edge in [false, true] {
            if edge {
                viewer.pan = (-1e9, -1e9);
                viewer.clamp_pan(area.w, area.h);
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let mut canvas = ImageSurface::create(Format::ARgb32, 48, 32).unwrap();
                let cr = cairo::Context::new(&canvas).unwrap();
                cr.set_source_rgb(1., 0., 1.);
                cr.paint().unwrap();
                let transform = viewer.image_transform(area).unwrap();
                cr.transform(transform);
                viewer.paint_image(&cr, area, transform);
                drop(cr);
                let inverse = transform.try_invert().unwrap();
                let stride = canvas.stride() as usize;
                let data = canvas.data().unwrap();
                let mut exact = true;
                let mut found = false;
                for y in 0..32 {
                    for x in 0..48 {
                        let (sx, sy) = inverse.transform_point(x as f64 + 0.5, y as f64 + 0.5);
                        let sample = samples
                            .iter()
                            .find(|(a, b, _)| *a == sx.floor() as u32 && *b == sy.floor() as u32);
                        let expected = if let Some((_, _, [r, g, b])) = sample {
                            found = true;
                            u32::from_be_bytes([255, *r, *g, *b])
                        } else {
                            0xff000000
                        };
                        let i = y * stride + x * 4;
                        exact &= u32::from_ne_bytes(data[i..i + 4].try_into().unwrap()) == expected;
                    }
                }
                assert!(found);
                if exact {
                    break;
                }
                assert!(Instant::now() < deadline, "{}", viewer.collection_status());
                viewer.poll();
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(viewer.shown_version, Some(version));
        }
        assert!(viewer.can_request_fit());
        let original_source = viewer.regions.as_ref().unwrap().tiff_source().unwrap();
        assert!(
            worker::tiff_overview(
                &original_source,
                &AtomicBool::new(true),
                Instant::now() + Duration::from_secs(6)
            )
            .is_err()
        );
        assert!(
            worker::tiff_overview(&original_source, &AtomicBool::new(false), Instant::now())
                .is_err()
        );
        viewer.request_fit();
        let deadline = Instant::now() + Duration::from_secs(8);
        while viewer.overview.is_none() && Instant::now() < deadline && viewer.loading() {
            viewer.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            viewer.fit && viewer.can_fit(),
            "{}",
            viewer.collection_status()
        );
        assert!(viewer.image.is_none() && !viewer.can_crop());
        viewer.toggle_crop();
        assert!(!viewer.cropping());
        let overview = viewer.overview.as_mut().unwrap();
        assert_eq!(overview.step, 16);
        let (ow, oh) = (w.div_ceil(16), h.div_ceil(16));
        assert_eq!(
            (overview.image.width(), overview.image.height()),
            (ow as i32, oh as i32)
        );
        let stride = overview.image.stride() as usize;
        let pixels = overview.image.data().unwrap();
        for y in 0..oh {
            for x in 0..ow {
                let sx = x * 16;
                let sy = y * 16;
                let mut expected = 0xff000000;
                for (mx, my, [r, g, b]) in samples.into_iter().chain(fit_markers) {
                    if (sx, sy) == (mx, my) {
                        expected = u32::from_be_bytes([255, r, g, b]);
                    }
                }
                let at = y as usize * stride + x as usize * 4;
                assert_eq!(
                    u32::from_ne_bytes(pixels[at..at + 4].try_into().unwrap()),
                    expected
                );
            }
        }
        drop(pixels);
        viewer.request_actual();
        assert!(viewer.actual_pixels());
        assert!(viewer.overview.is_some());
        // Same name and length are not identity. No stale navigation remains.
        let replacement = root.join("replacement");
        fs::write(&replacement, b"changed").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_len(version.byte_len())
            .unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert!(matches!(
            worker::tiff_overview(&original_source, &AtomicBool::new(false), Instant::now() + Duration::from_secs(6)),
            Err(error) if error == CHANGED_IMAGE
        ));
        let deadline = Instant::now() + Duration::from_secs(4);
        while viewer.has_navigation_source() && Instant::now() < deadline {
            viewer.poll();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!viewer.has_navigation_source() && viewer.overview.is_none());
        assert_eq!(viewer.message, CHANGED_IMAGE);
    }

    #[test]
    fn cached_pixels_are_moved_and_replacements_are_decoded_again() {
        let path =
            std::env::temp_dir().join(format!("jwm-viewer-cache-{}.png", std::process::id()));
        image::RgbaImage::new(3, 2).save(&path).unwrap();
        let mut viewer = Viewer::new(Vec::new());
        let cached = cached_image(&path);
        let allocation = cached.image.pixels.as_ref().as_ptr() as usize;
        let cached_version = cached.version;
        let weight = cached.bytes();
        assert!(viewer.cache.insert(cached, weight));
        viewer.paths = vec![path.clone()].into();
        viewer.load(false);
        let (result, _, _) = viewer
            .worker
            .take()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        let (LoadPresentation::Pixels(image), version) = result.unwrap() else {
            panic!("expected decoded pixels");
        };
        assert_eq!(version, Some(cached_version));
        assert_eq!(
            image.pixels.as_ref().as_ptr() as usize,
            allocation,
            "cache hits transfer the original allocation"
        );
        assert!(viewer.cache.is_empty());

        let cached = cached_image(&path);
        let weight = cached.bytes();
        assert!(viewer.cache.insert(cached, weight));
        let replacement = path.with_extension("new.png");
        image::RgbaImage::new(7, 4).save(&replacement).unwrap();
        fs::rename(&replacement, &path).unwrap();
        viewer.load(false);
        let (result, _, _) = viewer
            .worker
            .take()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        let (LoadPresentation::Pixels(image), version) = result.unwrap() else {
            panic!("expected decoded pixels");
        };
        assert_eq!(version, Some(FileVersion::from(&path.metadata().unwrap())));
        assert_eq!(
            (image.width, image.height),
            (7, 4),
            "replacement invalidates cached pixels"
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn neighbor_prefetch_settles_with_two_bounded_entries() {
        use std::time::{Duration, Instant};
        let directory =
            std::env::temp_dir().join(format!("jwm-viewer-prefetch-{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let paths: Vec<_> = (0..3)
            .map(|index| directory.join(format!("{index}.png")))
            .collect();
        for path in &paths {
            image::RgbaImage::new(3, 2).save(path).unwrap();
        }
        let mut viewer = Viewer::new(paths.clone());
        let deadline = Instant::now() + Duration::from_secs(3);
        while viewer.loading() && Instant::now() < deadline {
            viewer.poll();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(!viewer.loading());
        assert_eq!(viewer.cache.len(), 2);
        assert!(viewer.cache.iter().all(|entry| entry.path != paths[0]));
        assert!(viewer.cache.iter().map(CachedImage::bytes).sum::<usize>() <= CACHE_BYTES);
        assert_eq!(viewer.prefetch_attempted.len(), 2);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn speculative_budget_is_checked_before_pixel_payload_and_old_results_are_dropped() {
        let path = std::env::temp_dir().join(format!(
            "jwm-viewer-prefetch-budget-{}.ppm",
            std::process::id()
        ));
        fs::write(&path, b"P6\n3000 2000\n255\n").unwrap();
        assert!(
            matches!(decode_versioned_image(&path, Some(32 * 1024 * 1024)),
            Err(message) if message.contains("预取内存预算"))
        );
        fs::remove_file(path).unwrap();

        let path = std::env::temp_dir().join(format!(
            "jwm-viewer-prefetch-stale-{}.png",
            std::process::id()
        ));
        image::RgbaImage::new(1, 1).save(&path).unwrap();
        let mut viewer = Viewer::new(Vec::new());
        let (tx, rx) = mpsc::channel();
        viewer.prefetch = Some(PrefetchWorker {
            generation: viewer.generation,
            receiver: rx,
            cancelled: Arc::new(AtomicBool::new(false)),
        });
        viewer.generation = viewer.generation.wrapping_add(1);
        assert!(tx.send(Some(cached_image(&path))).is_ok());
        viewer.poll_prefetch();
        assert!(viewer.cache.is_empty() && viewer.prefetch.is_none());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn working_set_includes_conversion_and_orientation_buffers() {
        use image::ColorType::{Rgb8, Rgba8, Rgba16};
        use image::metadata::Orientation;
        let budget = 256 * 1024 * 1024;
        assert!(
            validate_pixel_working_set(4096, 4096, 4096 * 4096 * 8, Rgba16, Orientation::Rotate90)
                .is_ok()
        );
        assert!(
            validate_pixel_working_set(8192, 8192, budget, Rgba8, Orientation::NoTransforms)
                .is_ok()
        );
        assert!(
            validate_pixel_working_set(8192, 8192, budget, Rgba8, Orientation::Rotate90).is_err()
        );
        // A high-depth image fits together with Cairo pixels, but rotation
        // requires two high-depth buffers alive at once.
        assert!(
            validate_pixel_working_set(
                4096,
                4096,
                160 * 1024 * 1024,
                Rgba16,
                Orientation::NoTransforms
            )
            .is_ok()
        );
        assert!(
            validate_pixel_working_set(
                4096,
                4096,
                160 * 1024 * 1024,
                Rgba16,
                Orientation::Rotate90
            )
            .is_err()
        );
        assert!(validate_pixel_working_set(1, 1, u64::MAX, Rgb8, Orientation::Rotate90).is_err());
    }

    #[test]
    fn picture_capture_selects_oriented_region_and_refuses_replacement() {
        use crate::picture_capture::{CaptureReply, MAX_REPLY, parse_reply, version_text};
        use jwm_knowledge::image_anchors::{ImageFrame, ImageRegion, ImageSelection};
        use std::{
            os::{fd::IntoRawFd, unix::net::UnixDatagram},
            time::{Duration, Instant},
        };
        let dir = std::env::temp_dir().join(format!("jwm-picture-capture-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("oriented.jpg");
        let other = dir.join("other.jpg");
        let jpeg =
            include_bytes!("../../jwm_content_image/tests/fixtures/preview-oriented-quadrants.jpg");
        fs::write(&path, jpeg).unwrap();
        fs::write(&other, jpeg).unwrap();
        let version = FileVersion::from(&fs::metadata(&path).unwrap()).cache_key_bytes();
        let (receive, send) = UnixDatagram::pair().unwrap();
        receive
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let args = [
            "--knowledge-capture".into(),
            send.into_raw_fd().to_string().into(),
            version_text(version).into(),
            "--".into(),
            path.clone().into_os_string(),
        ];
        let (reply, _) = CaptureReply::parse(&args).unwrap();
        let mut viewer = Viewer::new_capture(path.clone(), reply).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while viewer.loading() && Instant::now() < deadline {
            viewer.poll();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(!viewer.loading());
        assert_eq!(viewer.image_extent(), Some((32, 64)));
        assert!(viewer.cropping());
        assert_eq!(viewer.paths.as_ref(), std::slice::from_ref(&path));
        viewer.open(vec![other]);
        assert_eq!(viewer.paths.as_ref(), std::slice::from_ref(&path));
        viewer.crop_nudge((1, 0), false);
        viewer.crop_nudge((0, 1), false);
        viewer.crop_nudge((1, 0), true);
        viewer.send_picture_region().unwrap();
        let mut bytes = [0; MAX_REPLY + 1];
        let count = receive.recv(&mut bytes).unwrap();
        assert_eq!(
            parse_reply(&bytes[..count], version).unwrap(),
            (
                ImageFrame::new(32, 64).unwrap(),
                ImageSelection::Region(ImageRegion::new(9, 17, 26, 49).unwrap())
            )
        );
        assert!(viewer.send_picture_region().is_err());
        // Replacement after display is rejected even with identical pixels,
        // before a fresh private endpoint has ever sent a reply.
        let (receive2, send2) = UnixDatagram::pair().unwrap();
        receive2.set_nonblocking(true).unwrap();
        let args = [
            "--knowledge-capture".into(),
            send2.into_raw_fd().to_string().into(),
            version_text(version).into(),
            "--".into(),
            path.clone().into_os_string(),
        ];
        let (reply2, _) = CaptureReply::parse(&args).unwrap();
        let mut untouched = Viewer::new_capture(path.clone(), reply2).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while untouched.loading() && Instant::now() < deadline {
            untouched.poll();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(untouched.cropping());
        fs::rename(&path, dir.join("old.jpg")).unwrap();
        fs::write(&path, jpeg).unwrap();
        assert_eq!(untouched.send_picture_region(), Err(CHANGED_IMAGE.into()));
        assert_eq!(
            receive2.recv(&mut bytes).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        let (_receive3, send3) = UnixDatagram::pair().unwrap();
        let args = [
            "--knowledge-capture".into(),
            send3.into_raw_fd().to_string().into(),
            version_text(version).into(),
            "--".into(),
            path.clone().into_os_string(),
        ];
        let (reply3, _) = CaptureReply::parse(&args).unwrap();
        assert!(Viewer::new_capture(path, reply3).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn source_verification_detects_descriptor_changes_and_replacement() {
        let dir = std::env::temp_dir().join(format!("jwm-viewer-version-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("image.png");
        fs::write(&path, b"original").unwrap();
        let (source, version) = open_image_file(&path).unwrap();
        assert!(verify_image_source(&source, &path, version).is_ok());
        fs::write(&path, b"longer content").unwrap();
        assert_eq!(
            verify_image_source(&source, &path, version),
            Err(CHANGED_IMAGE.into())
        );

        let (source, version) = open_image_file(&path).unwrap();
        let replacement = dir.join("replacement.png");
        fs::write(&replacement, b"longer content").unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert_eq!(
            verify_image_source(&source, &path, version),
            Err(CHANGED_IMAGE.into())
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn oversized_pnm_is_rejected_before_reading_pixel_payload() {
        let path =
            std::env::temp_dir().join(format!("jwm-viewer-memory-{}.ppm", std::process::id()));
        // RGB decoding alone fits the decoder's allocation limit, while the
        // RGB buffer plus Cairo output exceeds the viewer's pixel budget.
        fs::write(&path, b"P6\n8192 8192\n255\n").unwrap();
        let result = decode(&path);
        fs::remove_file(path).unwrap();
        assert!(matches!(result, Err(message) if message.contains("256 MiB")));
    }

    #[test]
    fn prepared_rgb_and_alpha_match_the_reference_rgba_conversion() {
        let rgb = image::RgbImage::from_fn(19, 7, |x, y| {
            image::Rgb([x as u8 * 13, y as u8 * 31, (x ^ y) as u8 * 11])
        });
        let rgba = image::RgbaImage::from_fn(7, 4, |x, y| {
            image::Rgba([x as u8 * 37, y as u8 * 85, 211, x as u8 * 42])
        });
        for source in [
            image::DynamicImage::ImageRgb8(rgb),
            image::DynamicImage::ImageRgba8(rgba),
        ] {
            let expected = prepare_surface_pixels(decoded_rgba(source.clone()));
            let actual = prepare_image(source);
            assert_eq!(
                (actual.width, actual.height),
                (expected.width, expected.height)
            );
            assert_eq!(actual.pixels.as_ref(), expected.pixels.as_ref());
        }
    }

    #[test]
    fn prepared_gray_and_alpha_match_reference_all_luminance_alpha_values() {
        let gray = image::GrayImage::from_fn(256, 17, |x, y| image::Luma([(x ^ y) as u8]));
        let alpha =
            image::GrayAlphaImage::from_fn(256, 256, |x, y| image::LumaA([x as u8, y as u8]));
        let mut linear = alpha.clone();
        linear
            .set_color_space(image::metadata::Cicp::SRGB_LINEAR)
            .unwrap();
        let overallocated = image::GrayImage::from_raw(2, 1, vec![13, 89, 211]).unwrap();
        for source in [
            image::DynamicImage::ImageLuma8(gray),
            image::DynamicImage::ImageLumaA8(alpha),
            image::DynamicImage::ImageLumaA8(linear),
            image::DynamicImage::ImageLuma8(overallocated),
        ] {
            let expected = prepare_surface_pixels(decoded_rgba(source.clone()));
            let actual = prepare_image(source);
            assert_eq!(
                (actual.width, actual.height),
                (expected.width, expected.height)
            );
            assert_eq!(actual.pixels.as_ref(), expected.pixels.as_ref());
        }
    }

    fn deliver_decoded(viewer: &mut Viewer, width: u32, scan: Option<PathBuf>) {
        let (tx, rx) = mpsc::channel();
        assert!(
            tx.send((
                Ok((
                    LoadPresentation::Pixels(prepare_surface_pixels(DecodedImage {
                        pixels: vec![255; width as usize * 4],
                        width,
                        height: 1,
                    })),
                    None,
                )),
                scan,
                viewer.generation,
            ))
            .is_ok()
        );
        viewer.worker = Some(rx);
    }

    #[test]
    fn rotation_preserves_the_inspected_point_until_an_edge_clamps() {
        let mut viewer = Viewer::new(Vec::new());
        viewer.rotate_clockwise(400., 300.);
        assert_eq!(viewer.rotation, 0, "rotation needs a decoded image");

        viewer.image = Some(ImageSurface::create(Format::ARgb32, 800, 600).unwrap());
        viewer.fit = false;
        viewer.zoom = 2.;
        viewer.pan = (120., -55.);
        for (rotation, pan) in [
            (1, (55., 120.)),
            (2, (-120., 55.)),
            (3, (-55., -120.)),
            (0, (120., -55.)),
        ] {
            viewer.rotate_clockwise(400., 300.);
            assert_eq!(viewer.rotation, rotation);
            assert_eq!(viewer.pan, pan);
            assert_eq!(viewer.scale(400., 300.), 2.);
        }

        viewer.image = Some(ImageSurface::create(Format::ARgb32, 800, 200).unwrap());
        viewer.zoom = 1.;
        viewer.pan = (90., 20.);
        viewer.rotate_clockwise(600., 150.);
        assert_eq!(viewer.pan, (0., 90.));

        viewer.fit = true;
        viewer.rotate_clockwise(600., 150.);
        assert_eq!(viewer.pan, (0., 0.));
        assert!(viewer.fit);
        assert_eq!(viewer.scale(600., 150.), 0.75);
    }

    #[test]
    fn pointer_zoom_preserves_the_image_point_when_pan_has_room() {
        let mut viewer = Viewer::new(Vec::new());
        viewer.image = Some(ImageSurface::create(Format::ARgb32, 800, 600).unwrap());
        viewer.zoom_at(2., 400., 300., (100., -50.));
        assert_eq!(viewer.zoom, 1.);
        assert_eq!(viewer.pan, (-100., 50.));

        // Zoom from an already panned view, not just the centered fit view.
        viewer.zoom_at(2., 400., 300., (100., -50.));
        assert_eq!(viewer.zoom, 2.);
        assert_eq!(viewer.pan, (-300., 150.));

        viewer.zoom_at(0.125, 400., 300., (100., -50.));
        assert_eq!(viewer.zoom, 0.25);
        assert_eq!(viewer.pan, (0., 0.));
    }

    #[test]
    fn manual_zoom_tracks_backing_pixels_and_actual_size_snaps_rotated_edges() {
        let mut viewer = Viewer::new(Vec::new());
        viewer.image = Some(ImageSurface::create(Format::ARgb32, 801, 602).unwrap());
        viewer.fit = false;
        for density in [1., 1.25, 1.5, 2.] {
            viewer.set_device_scale(density);
            assert_eq!(viewer.scale(400., 300.) * density, 1.);
            for rotation in [0, 1, 2, 3] {
                viewer.rotation = rotation;
                let center = viewer.paint_center((100.2, 71.3));
                let (w, h) = viewer.dimensions();
                for edge in [center.0 * density - w / 2., center.1 * density - h / 2.] {
                    assert!((edge - edge.round()).abs() < 1e-10);
                }
            }
        }
        viewer.zoom_at(1.25, 400., 300., (20., -10.));
        assert_eq!(viewer.zoom, 1.25);
        viewer.set_device_scale(1.);
        assert_eq!(viewer.scale(400., 300.), 1.25);
        assert!(!viewer.actual_pixels());
        assert_eq!(viewer.paint_center((100.2, 71.3)), (100.2, 71.3));

        viewer.rotation = 0;
        viewer.fit = true;
        viewer.set_device_scale(2.);
        let fit = viewer.scale(400., 300.);
        viewer.zoom_by(1.25, 400., 300.);
        assert_eq!(viewer.scale(400., 300.), fit * 1.25);
    }

    #[test]
    fn zoom_at_extreme_fit_never_reverses_direction_or_breaks_fit_at_a_limit() {
        let mut viewer = Viewer::new(Vec::new());
        viewer.image = Some(ImageSurface::create(Format::ARgb32, 800, 400).unwrap());
        let (width, height) = (20., 10.);
        let initial = viewer.scale(width, height);

        viewer.zoom_at(0.8, width, height, (5., 0.));
        assert!(viewer.fit);
        assert_eq!(viewer.scale(width, height), initial);
        assert_eq!(viewer.pan, (0., 0.));
        viewer.zoom_at(1.25, width, height, (5., 0.));
        assert!(!viewer.fit);
        assert_eq!(viewer.scale(width, height), initial * 1.25);
        assert!(viewer.pan.0 < 0.);

        viewer.image = Some(ImageSurface::create(Format::ARgb32, 2, 2).unwrap());
        viewer.fit = true;
        let (width, height) = (100., 100.);
        let initial = viewer.scale(width, height);
        viewer.zoom_by(1.25, width, height);
        assert!(viewer.fit);
        assert_eq!(viewer.scale(width, height), initial);
        viewer.zoom_by(0.8, width, height);
        assert!(!viewer.fit);
        assert_eq!(viewer.scale(width, height), 40.);

        // A window resize changes the fit bound, not the current manual
        // scale. An increase is now a no-op, not a drop to the new maximum.
        viewer.zoom_by(1.25, 10., 10.);
        assert_eq!(viewer.scale(10., 10.), 40.);
        viewer.zoom_by(0.8, 10., 10.);
        assert_eq!(viewer.scale(10., 10.), 32.);
    }

    #[test]
    fn navigation_before_first_decode_is_replayed_after_discovery() {
        let mut viewer = Viewer::new(Vec::new());
        let selected = PathBuf::from("selected.png");
        let next = PathBuf::from("up-next.png");

        let (_decoder_tx, decoder_rx) = mpsc::channel();
        viewer.worker = Some(decoder_rx);
        viewer.open(vec![selected.clone()]);
        assert!(viewer.pending.as_ref().is_some_and(|job| job.scan));
        assert!(viewer.image.is_none());
        assert!(viewer.scanner.is_none() && viewer.pending_scan.is_none());
        viewer.navigate(1);

        let (scan_tx, scan_rx) = mpsc::channel();
        viewer.scanner = Some(ScanWorker {
            generation: viewer.generation,
            receiver: scan_rx,
            cancelled: Arc::new(AtomicBool::new(false)),
        });
        viewer.pending.take();
        deliver_decoded(&mut viewer, 3, None);
        assert!(viewer.poll());
        assert_eq!(viewer.dimensions(), (3., 1.));
        assert_eq!(viewer.title(), "selected.png");

        let (_decode_tx, decode_rx) = mpsc::channel();
        viewer.worker = Some(decode_rx);
        scan_tx
            .send((vec![selected.clone(), next], selected))
            .unwrap();
        assert!(viewer.poll());
        assert_eq!(viewer.title(), "up-next.png");
    }

    #[test]
    fn current_decode_disconnect_discards_deferred_navigation() {
        let mut viewer = Viewer::new(Vec::new());
        viewer.paths = vec![PathBuf::from("disconnected.png")].into();
        viewer.scan_after_decode = true;
        let (tx, rx) = mpsc::channel();
        viewer.worker = Some(rx);
        viewer.jump_to_endpoint(true);
        assert_eq!(viewer.deferred_navigation.endpoint, Some(true));
        drop(tx);
        assert!(viewer.poll());
        assert!(!viewer.scan_after_decode);
        assert_eq!(viewer.deferred_navigation.endpoint, None);
        assert!(!viewer.loading());
        viewer.navigate(1);
        assert_eq!(viewer.deferred_navigation.steps, 0);
    }

    #[test]
    fn superseded_decode_disconnect_does_not_drop_new_navigation() {
        let mut viewer = Viewer::new(Vec::new());
        let (old_tx, old_rx) = mpsc::channel();
        viewer.worker = Some(old_rx);
        viewer.open(vec![PathBuf::from("queued.png")]);
        viewer.navigate(1);
        drop(old_tx);
        assert!(viewer.poll_decode());
        assert!(viewer.scan_after_decode);
        assert!(viewer.worker.is_some());
        assert_eq!(viewer.deferred_navigation.steps, 1);
        assert_eq!(viewer.message, "正在载入图片…");

        viewer.open(
            ["replacement-1.png", "replacement-2.png"]
                .map(PathBuf::from)
                .to_vec(),
        );
        assert!(!viewer.scan_after_decode);
        assert_eq!(viewer.deferred_navigation.steps, 0);
        viewer.navigate(1);
        assert_eq!(viewer.title(), "replacement-2.png");
    }

    #[test]
    fn navigation_while_discovering_applies_once_neighbors_are_ready() {
        let mut viewer = Viewer::new(Vec::new());
        let selected = PathBuf::from("selected.png");
        let next = PathBuf::from("up-next.png");
        viewer.paths = vec![selected.clone()].into();
        let (scan_tx, scan_rx) = mpsc::channel();
        viewer.scanner = Some(ScanWorker {
            generation: viewer.generation,
            receiver: scan_rx,
            cancelled: Arc::new(AtomicBool::new(false)),
        });
        deliver_decoded(&mut viewer, 3, None);
        assert!(viewer.poll());
        assert_eq!(viewer.dimensions(), (3., 1.));
        viewer.navigate(1);
        assert_eq!(viewer.title(), "selected.png");
        assert_eq!(viewer.dimensions(), (3., 1.));

        // Hold the decoder lane: observe a queued request without filesystem races.
        let (_decode_tx, decode_rx) = mpsc::channel();
        viewer.worker = Some(decode_rx);
        scan_tx
            .send((vec![selected.clone(), next.clone()], selected))
            .unwrap();
        assert!(viewer.poll());
        assert_eq!(viewer.title(), "up-next.png");
        assert_eq!(
            viewer.pending.as_ref().map(|request| &request.path),
            Some(&next)
        );
    }

    #[test]
    fn discovery_coalesces_navigation_with_endpoints_and_avoids_noop_decodes() {
        let names = ["first.png", "selected.png", "last.png"].map(PathBuf::from);
        for (requests, expected) in [
            (vec![1, 1], 0),
            (vec![1, -1], 1),
            (vec![1, 2, -1], 1),
            (vec![-2, -1], 2),
        ] {
            let mut viewer = Viewer::new(Vec::new());
            viewer.paths = vec![names[1].clone()].into();
            let (scan_tx, scan_rx) = mpsc::channel();
            viewer.scanner = Some(ScanWorker {
                generation: viewer.generation,
                receiver: scan_rx,
                cancelled: Arc::new(AtomicBool::new(false)),
            });
            deliver_decoded(&mut viewer, 3, None);
            assert!(viewer.poll());
            viewer.rotation = 1;
            for request in requests {
                match request {
                    -2 => viewer.jump_to_endpoint(false),
                    2 => viewer.jump_to_endpoint(true),
                    n => viewer.navigate(n),
                }
            }
            let (_decode_tx, decode_rx) = mpsc::channel();
            viewer.worker = Some(decode_rx);
            scan_tx.send((names.to_vec(), names[1].clone())).unwrap();
            assert!(viewer.poll());
            assert_eq!(viewer.index, expected);
            if expected == 1 {
                assert_eq!(viewer.dimensions(), (1., 3.));
                assert!(viewer.pending.is_none());
                assert_eq!(viewer.generation, 0);
            } else {
                assert_eq!(
                    viewer.pending.as_ref().map(|request| &request.path),
                    Some(&names[expected])
                );
                assert_eq!(viewer.generation, 1);
            }
        }
    }

    #[test]
    fn viewer_publishes_decoded_image_while_directory_scan_is_pending() {
        let mut viewer = Viewer::new(Vec::new());
        let selected = PathBuf::from("selected.png");
        let sibling = PathBuf::from("earlier.png");
        viewer.paths = vec![selected.clone()].into();
        let (scan_tx, scan_rx) = mpsc::channel();
        viewer.scanner = Some(ScanWorker {
            generation: viewer.generation,
            receiver: scan_rx,
            cancelled: Arc::new(AtomicBool::new(false)),
        });
        deliver_decoded(&mut viewer, 3, None);

        assert!(viewer.poll());
        assert_eq!(viewer.dimensions(), (3., 1.));
        assert_eq!(viewer.paths.as_ref(), std::slice::from_ref(&selected));
        assert_eq!(viewer.collection_status(), "正在查找同目录图片…");
        assert!(viewer.loading());

        viewer.rotation = 1;
        scan_tx
            .send((vec![sibling.clone(), selected.clone()], selected.clone()))
            .unwrap();
        assert!(viewer.poll());
        assert_eq!(viewer.paths.as_ref(), [sibling, selected]);
        assert_eq!(viewer.index, 1);
        assert_eq!(viewer.collection_status(), "2 / 2");
        assert_eq!(viewer.dimensions(), (1., 3.));
        assert!(viewer.worker.is_none() && viewer.scanner.is_none());
    }

    #[test]
    fn viewer_ignores_older_scan_after_opening_an_explicit_file_list() {
        let mut viewer = Viewer::new(Vec::new());
        let old = PathBuf::from("old.png");
        let first = PathBuf::from("new-1.png");
        let second = PathBuf::from("new-2.png");
        viewer.paths = vec![old.clone()].into();
        let (scan_tx, scan_rx) = mpsc::channel();
        viewer.scanner = Some(ScanWorker {
            generation: viewer.generation,
            receiver: scan_rx,
            cancelled: Arc::new(AtomicBool::new(false)),
        });

        viewer.jump_to_endpoint(true);
        assert_eq!(viewer.deferred_navigation.endpoint, Some(true));

        // Hold the decoder lane so open queues work without touching disk.
        let (old_tx, old_rx) = mpsc::channel();
        viewer.worker = Some(old_rx);
        let old_generation = viewer.generation;
        viewer.open(vec![first.clone(), second.clone()]);
        assert_eq!(viewer.deferred_navigation.endpoint, None);
        assert!(
            viewer
                .scanner
                .as_ref()
                .unwrap()
                .cancelled
                .load(Ordering::Relaxed)
        );
        let LoadRequest {
            path,
            scan,
            generation,
            ..
        } = viewer.pending.take().unwrap();
        assert_eq!(path, first);
        assert!(!scan);
        assert_ne!(generation, old_generation);
        drop(old_tx);
        deliver_decoded(&mut viewer, 4, None);
        assert!(viewer.poll());
        assert_eq!(viewer.dimensions(), (4., 1.));
        assert_eq!(viewer.collection_status(), "1 / 2");

        scan_tx.send((vec![old.clone()], old)).unwrap();
        assert!(!viewer.poll());
        assert_eq!(viewer.paths.as_ref(), [first, second]);
        assert_eq!(viewer.index, 0);
        assert_eq!(viewer.collection_status(), "1 / 2");
        assert_eq!(viewer.dimensions(), (4., 1.));
        assert!(viewer.worker.is_none() && viewer.scanner.is_none());
    }

    #[test]
    fn viewer_endpoint_noop_keeps_current_frame_and_prevents_stale_decode() {
        use std::time::{Duration, Instant};

        let mut viewer = Viewer::new(Vec::new());
        viewer.jump_to_endpoint(false);
        viewer.jump_to_endpoint(true);
        assert_eq!(viewer.generation, 0);
        assert!(!viewer.loading());

        let folder =
            std::env::temp_dir().join(format!("jwm-viewer-endpoints-{}", std::process::id()));
        fs::create_dir(&folder).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(folder.clone());
        let paths = ["shot2.png", "shot1.png", "shot10.png"].map(|name| folder.join(name));
        image::RgbImage::from_pixel(7, 2, image::Rgb([240, 20, 20]))
            .save(&paths[2])
            .unwrap();
        let (old_tx, old_rx) = mpsc::channel();
        viewer.worker = Some(old_rx);
        viewer.open(paths.to_vec());
        let LoadRequest {
            scan, generation, ..
        } = viewer.pending.take().unwrap();
        assert!(!scan);

        viewer.jump_to_endpoint(false);
        assert_eq!(viewer.generation, generation);
        viewer.jump_to_endpoint(true);
        assert_eq!(viewer.index, 2);
        assert_eq!(&viewer.pending.as_ref().unwrap().path, &paths[2]);
        let generation_last = viewer.generation;
        viewer.jump_to_endpoint(true);
        assert_eq!(viewer.generation, generation_last);
        assert_eq!(&viewer.pending.as_ref().unwrap().path, &paths[2]);

        old_tx
            .send((
                Ok((
                    LoadPresentation::Pixels(prepare_surface_pixels(DecodedImage {
                        pixels: vec![255; 12],
                        width: 3,
                        height: 1,
                    })),
                    None,
                )),
                None,
                generation,
            ))
            .unwrap();
        assert!(viewer.poll());
        assert!(viewer.image.is_none(), "stale image was presented");
        let deadline = Instant::now() + Duration::from_secs(5);
        while viewer.loading() && Instant::now() < deadline {
            viewer.poll();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(viewer.worker.is_none() && viewer.scanner.is_none());
        assert_eq!(viewer.paths.as_ref(), paths);
        assert_eq!(viewer.dimensions(), (7., 2.));

        viewer.rotation = 1;
        viewer.jump_to_endpoint(true);
        assert_eq!(viewer.generation, generation_last);
        assert_eq!(viewer.dimensions(), (2., 7.));
        assert!(!viewer.loading());
    }

    #[test]
    fn viewer_discovery_settles_to_one_image_on_completion_or_disconnect() {
        let mut viewer = Viewer::new(Vec::new());
        let selected = PathBuf::from("only.png");
        viewer.paths = vec![selected.clone()].into();
        for succeeds in [true, false] {
            let (scan_tx, scan_rx) = mpsc::channel();
            viewer.scanner = Some(ScanWorker {
                generation: viewer.generation,
                receiver: scan_rx,
                cancelled: Arc::new(AtomicBool::new(false)),
            });
            assert_eq!(viewer.collection_status(), "正在查找同目录图片…");
            viewer.navigate(1);
            if succeeds {
                scan_tx
                    .send((vec![selected.clone()], selected.clone()))
                    .unwrap();
            }
            drop(scan_tx);
            assert!(viewer.poll());
            assert_eq!(viewer.collection_status(), "1 / 1");
            assert_eq!(viewer.deferred_navigation.steps, 0);
            assert!(viewer.pending.is_none());
            assert!(!viewer.loading());
        }
    }

    #[test]
    fn worker_prepares_native_cairo_pixels_before_surface_creation() {
        let path =
            std::env::temp_dir().join(format!("jwm-viewer-cairo-{}.png", std::process::id()));
        let pixels = vec![10, 20, 30, 0, 100, 200, 255, 128, 20, 40, 60, 255];
        image::RgbaImage::from_raw(3, 1, pixels)
            .unwrap()
            .save(&path)
            .unwrap();
        let mut viewer = Viewer::new(Vec::new());
        viewer.paths = vec![path.clone()].into();
        viewer.load(true);
        let (prepared, scan, generation) = viewer
            .worker
            .take()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(generation, viewer.generation);
        assert_eq!(scan, Some(path));
        let LoadPresentation::Pixels(prepared) = prepared.unwrap().0 else {
            panic!("expected decoded pixels");
        };
        let mut cairo = surface(prepared).unwrap();
        assert_eq!((cairo.width(), cairo.height(), cairo.stride()), (3, 1, 12));
        let expected = [0x0000_0000u32, 0x8032_6480, 0xff14_283c]
            .into_iter()
            .flat_map(u32::to_ne_bytes)
            .collect::<Vec<_>>();
        assert_eq!(&*cairo.data().unwrap(), expected.as_slice());
    }

    #[test]
    fn a_non_image_path_does_not_block_the_next_valid_image() {
        use std::os::unix::fs::symlink;
        use std::process::Command;
        use std::time::{Duration, Instant};

        let folder =
            std::env::temp_dir().join(format!("jwm-viewer-file-types-{}", std::process::id()));
        fs::create_dir(&folder).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(folder.clone());
        let pipe = folder.join("not-a-picture.png");
        assert!(
            Command::new("/usr/bin/mkfifo")
                .arg(&pipe)
                .status()
                .unwrap()
                .success()
        );
        let picture = folder.join("known-good.png");
        image::RgbaImage::from_pixel(3, 2, image::Rgba([20, 40, 60, 255]))
            .save(&picture)
            .unwrap();
        let link = folder.join("extensionless");
        symlink(&picture, &link).unwrap();

        let mut viewer = Viewer::new(vec![pipe, link]);
        let settle = |viewer: &mut Viewer| {
            let deadline = Instant::now() + Duration::from_secs(3);
            while viewer.loading() && Instant::now() < deadline {
                viewer.poll();
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(!viewer.loading(), "viewer worker did not settle");
        };
        settle(&mut viewer);
        assert!(viewer.image.is_none());
        assert!(viewer.message.contains("请选择普通图片文件。"));

        viewer.navigate(1);
        settle(&mut viewer);
        assert_eq!(viewer.dimensions(), (3., 2.));
    }

    #[test]
    fn decodes_png_and_rejects_corruption_without_a_display() {
        let path = std::env::temp_dir().join(format!("jwm-viewer-test-{}.png", std::process::id()));
        image::RgbaImage::from_pixel(3, 2, image::Rgba([20, 40, 60, 255]))
            .save(&path)
            .unwrap();
        let decoded = decode(&path).unwrap();
        assert_eq!((decoded.width, decoded.height), (3, 2));
        assert_eq!(decoded.pixels.len(), 24);
        assert_eq!(&decoded.pixels[..4], &[20, 40, 60, 255]);
        std::fs::write(&path, b"not an image").unwrap();
        assert!(decode(&path).is_err());
        std::fs::remove_file(path).unwrap();
    }
}
