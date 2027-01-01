//! Source-space tiles are chosen from the inverse current viewport, center first.
use super::*;
use jwm_content_image::region_credit::ByteBudget;
use region::{Plan, Source};
use std::{
    collections::VecDeque,
    sync::LazyLock,
    time::{Duration, Instant},
};
const MAX_CELLS: usize = 48;
// At most 24 haloed 512px cells: all fit one 32 MiB JPEG packet.
const MAX_JPEG_CELLS: usize = 24;
// Bound the worst aligned 1:1 tile including the one-pixel halo. A
// full-width TIFF strip may be much more expensive than a 256px tile.
fn tiff_tile_edge(info: jwm_tiff_region::SourceInfo) -> u32 {
    let mut edge = 512u32;
    loop {
        let across = (edge + 2)
            .div_ceil(info.block_width)
            .saturating_add(1)
            .min(info.width.div_ceil(info.block_width));
        let down = (edge + 2)
            .div_ceil(info.block_height)
            .saturating_add(1)
            .min(info.height.div_ceil(info.block_height));
        let blocks = u64::from(across) * u64::from(down);
        let bytes = blocks * u64::from(info.block_width) * u64::from(info.block_height) * 3;
        if (blocks <= 1024 && bytes <= 64 * 1024 * 1024) || edge == 1 {
            return edge;
        }
        edge /= 2;
    }
}

static TILE_CREDIT: LazyLock<ByteBudget> = LazyLock::new(|| ByteBudget::new(128 * 1024 * 1024));

// TIFF and sequential JPEG packets use the same resident pixel credit as
// PPM/BMP. Codec address-space admission stays with the child slot.
pub(super) fn reserve_tiff_packet(bytes: u64) -> Option<ByteLease> {
    TILE_CREDIT.reserve(&[bytes])
}

struct Cell {
    key: Plan,
    extent: Plan,
    image: ImageSurface,
}
struct Job {
    key: Plan,
    extent: Plan,
    result: Receiver<Result<PreparedImage, String>>,
    cancel: Arc<AtomicBool>,
}
impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}
struct JpegJob {
    records: Vec<(Plan, Plan)>,
    result: Receiver<Result<Vec<PreparedImage>, String>>,
    cancel: Arc<AtomicBool>,
}
impl Drop for JpegJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

pub(super) struct Tiles {
    source: Source,
    credit: ByteBudget,
    wake: Option<ImageWake>,
    cells: VecDeque<Cell>,
    visible: Vec<Plan>,
    wanted: usize,
    job: Option<Job>,
    jpeg_job: Option<JpegJob>,
    paused: bool,
    fit_admitted: bool,
    pub error: Option<String>,
    last_check: Instant,
    check: Option<Receiver<bool>>,
}
impl Tiles {
    pub fn new(source: Source) -> Self {
        let fit_admitted = match source.geometry {
            region::Geometry::Tiff(info) => jwm_tiff_region::plan_overview(info).is_ok(),
            region::Geometry::JpegSequential(w, h) => worker::jpeg_overview_plan((w, h)).is_some(),
            _ => false,
        };
        Self {
            source,
            credit: TILE_CREDIT.clone(),
            wake: None,
            cells: VecDeque::new(),
            visible: Vec::new(),
            wanted: 0,
            job: None,
            jpeg_job: None,
            paused: false,
            fit_admitted,
            error: None,
            last_check: Instant::now(),
            check: None,
        }
    }
    pub fn set_wake(&mut self, wake: Option<ImageWake>) {
        self.wake = wake;
    }
    pub fn extent(&self) -> (u32, u32) {
        self.source.geometry.extent()
    }
    pub fn status(&self) -> String {
        if let Some(error) = &self.error {
            return error.clone();
        }
        let ready = self
            .visible
            .iter()
            .filter(|key| self.cells.iter().any(|cell| cell.key == **key))
            .count();
        format!(
            "分区像素 {ready}/{}{}",
            self.wanted,
            if self.wanted > self.cell_limit() {
                " · 中心优先，视口缓存受限"
            } else {
                ""
            }
        )
    }
    pub(super) fn can_sample_fit(&self) -> bool {
        self.fit_admitted && self.error.is_none()
    }
    #[cfg(test)]
    pub(super) fn tiff_source(&self) -> Option<Source> {
        self.source.geometry.is_tiff().then(|| self.source.clone())
    }
    pub(super) fn overview_source(&self) -> Option<Source> {
        self.fit_admitted.then(|| self.source.clone())
    }
    pub(super) fn pause(&mut self, paused: bool) {
        self.paused = paused;
    }
    pub(super) fn idle(&self) -> bool {
        self.job.is_none() && self.jpeg_job.is_none()
    }
    fn cell_limit(&self) -> usize {
        if self.source.geometry.is_jpeg() {
            MAX_JPEG_CELLS
        } else {
            MAX_CELLS
        }
    }
    fn start(&mut self) {
        if self.paused || !self.idle() || self.error.is_some() {
            return;
        }
        if self.source.geometry.is_jpeg() {
            self.start_jpeg();
            return;
        }
        let Some(key) = self
            .visible
            .iter()
            .find(|key| !self.cells.iter().any(|cell| cell.key == **key))
            .copied()
        else {
            return;
        };
        let extent = halo(key, self.extent());
        let tiff = self.source.geometry.is_tiff();
        let Some(costs) = worker::region_credit_cost(extent) else {
            self.error = Some("分区解码计划无效。".into());
            return;
        };
        if costs.into_iter().sum::<u64>() > self.credit.limit() {
            self.error = Some("分区解码计划超出内存限额。".into());
            return;
        }
        let credit = if tiff {
            // TIFF uses central packet credit in worker dispatch. Remove an
            // offscreen tile when it would otherwise starve a current tile.
            let bytes = (u64::from(extent.dimensions().0) * u64::from(extent.dimensions().1) * 4)
                .max(1024)
                + 12;
            while self.credit.limit().saturating_sub(self.credit.used()) < bytes {
                let Some(stale) = self
                    .cells
                    .iter()
                    .position(|cell| !self.visible.contains(&cell.key))
                else {
                    return;
                };
                self.cells.remove(stale);
            }
            None
        } else {
            Some(loop {
                if let Some(credit) = self.credit.reserve(&costs) {
                    break credit;
                }
                // Leave valid visible tiles in place under temporary pressure.
                // A later poll retries only the current viewport after release.
                let Some(stale) = self
                    .cells
                    .iter()
                    .position(|cell| !self.visible.contains(&cell.key))
                else {
                    return;
                };
                self.cells.remove(stale);
            })
        };
        let source = self.source.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let wake = self.wake.clone();
        let (tx, rx) = mpsc::channel();
        match std::thread::Builder::new()
            .name("viewer-region".into())
            .spawn(move || {
                let result = verify_image_source(&source.file, &source.path, source.version)
                    .and_then(|()| {
                        if tiff {
                            worker::tiff_region(&source.file, extent, &flag)
                        } else {
                            worker::region_credited(&source.file, extent, &flag, credit)
                        }
                    })
                    .and_then(|image| {
                        verify_image_source(&source.file, &source.path, source.version)?;
                        Ok(image)
                    });
                publish_region_result(tx, result, &flag, wake);
            }) {
            Ok(_) => {
                self.job = Some(Job {
                    key,
                    extent,
                    result: rx,
                    cancel,
                })
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }
    fn start_jpeg(&mut self) {
        let size = self.extent();
        let records: Vec<_> = self
            .visible
            .iter()
            .filter(|key| !self.cells.iter().any(|cell| cell.key == **key))
            .map(|&key| (key, halo(key, size)))
            .collect();
        if records.is_empty() {
            return;
        }
        let extents: Vec<_> = records.iter().map(|&(_, extent)| extent).collect();
        let Some(plan) = worker::jpeg_batch_plan(size, &extents) else {
            self.error = Some("JPEG 分区解码计划无效。".into());
            return;
        };
        let need = (plan.packet_bytes() as u64).max(1036) * 3;
        if need > self.credit.limit() {
            self.error = Some("JPEG 分区解码计划超出内存限额。".into());
            return;
        }
        while self.credit.limit().saturating_sub(self.credit.used()) < need {
            let Some(stale) = self
                .cells
                .iter()
                .position(|cell| !self.visible.contains(&cell.key))
            else {
                return;
            };
            self.cells.remove(stale);
        }
        let source = self.source.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let wake = self.wake.clone();
        let (tx, rx) = mpsc::channel();
        match std::thread::Builder::new()
            .name("viewer-jpeg-batch".into())
            .spawn(move || {
                let result = verify_image_source(&source.file, &source.path, source.version)
                    .and_then(|()| worker::jpeg_regions(&source.file, &plan, &flag))
                    .and_then(|images| {
                        verify_image_source(&source.file, &source.path, source.version)?;
                        if flag.load(Ordering::Relaxed) {
                            return Err("JPEG batch cancelled".into());
                        }
                        Ok(images)
                    });
                publish_region_result(tx, result, &flag, wake);
            }) {
            Ok(_) => {
                self.jpeg_job = Some(JpegJob {
                    records,
                    result: rx,
                    cancel,
                })
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn poll_jpeg(&mut self) -> bool {
        let result = self
            .jpeg_job
            .as_ref()
            .and_then(|job| match job.result.try_recv() {
                Ok(value) => Some(value),
                Err(mpsc::TryRecvError::Disconnected) => Some(Err("JPEG 分区解码器已关闭".into())),
                Err(_) => None,
            });
        let Some(result) = result else {
            self.start();
            return false;
        };
        let job = self.jpeg_job.take().unwrap();
        let result = result.and_then(|images| {
            if images.len() != job.records.len()
                || !job
                    .records
                    .iter()
                    .all(|(key, _)| self.visible.contains(key))
            {
                return Err("JPEG batch reply stale or incomplete".into());
            }
            // Build all surfaces before publishing even one tile.
            images
                .into_iter()
                .zip(&job.records)
                .map(|(image, &(key, extent))| {
                    if (image.width, image.height) != extent.dimensions() {
                        return Err("JPEG batch reply geometry invalid".into());
                    }
                    Ok(Cell {
                        key,
                        extent,
                        image: surface(image)?,
                    })
                })
                .collect::<Result<Vec<_>, String>>()
        });
        match result {
            Ok(cells) => {
                self.cells.extend(cells);
                while self.cells.len() > MAX_JPEG_CELLS {
                    let oldest = self
                        .cells
                        .iter()
                        .position(|cell| !self.visible.contains(&cell.key))
                        .unwrap_or(0);
                    self.cells.remove(oldest);
                }
            }
            Err(error)
                if matches!(
                    error.as_str(),
                    "JPEG region output budget busy"
                        | "JPEG codec budget busy"
                        | "图片解码器繁忙，请稍后重试。"
                ) =>
            {
                return false;
            }
            Err(error) => {
                self.error = Some(error);
                self.cells.clear();
            }
        }
        self.start();
        true
    }

    pub fn poll(&mut self) -> bool {
        let checked = self
            .check
            .as_ref()
            .and_then(|check| match check.try_recv() {
                Ok(valid) => Some(valid),
                Err(mpsc::TryRecvError::Disconnected) => Some(false),
                Err(_) => None,
            });
        if let Some(valid) = checked {
            self.check = None;
            if !valid {
                self.error = Some(CHANGED_IMAGE.into());
                self.cells.clear();
                self.job = None;
                self.jpeg_job = None;
                return true;
            }
        }
        if self.check.is_none() && self.last_check.elapsed() > Duration::from_secs(1) {
            self.last_check = Instant::now();
            let source = self.source.clone();
            let (tx, rx) = mpsc::channel();
            if std::thread::Builder::new()
                .name("viewer-region-version".into())
                .spawn(move || {
                    let _ = tx.send(
                        verify_image_source(&source.file, &source.path, source.version).is_ok(),
                    );
                })
                .is_ok()
            {
                self.check = Some(rx);
            }
        }
        if self.source.geometry.is_jpeg() {
            return self.poll_jpeg();
        }
        let result = self
            .job
            .as_ref()
            .and_then(|job| match job.result.try_recv() {
                Ok(value) => Some(value),
                Err(mpsc::TryRecvError::Disconnected) => Some(Err("分区解码器已关闭".into())),
                Err(_) => None,
            });
        let Some(result) = result else {
            self.start();
            return false;
        };
        let job = self.job.take().unwrap();
        match result.and_then(surface) {
            Ok(image) => {
                self.cells.push_back(Cell {
                    key: job.key,
                    extent: job.extent,
                    image,
                });
                while self.cells.len() > MAX_CELLS {
                    // At most MAX_CELLS distinct keys are visible. Evict
                    // the oldest offscreen cell, even if bytes are plentiful.
                    let oldest_offscreen = self
                        .cells
                        .iter()
                        .position(|cell| !self.visible.contains(&cell.key))
                        .unwrap_or(0);
                    self.cells.remove(oldest_offscreen);
                }
            }
            Err(error)
                if self.source.geometry.is_tiff()
                    && matches!(
                        error.as_str(),
                        "TIFF codec budget busy"
                            | "TIFF region output budget busy"
                            | "图片解码器繁忙，请稍后重试。"
                    ) =>
            {
                // Contention is not a decode failure. The next normal poll
                // can admit the current tile after the other child exits.
                return false;
            }
            Err(error) => {
                self.error = Some(error);
                self.cells.clear();
            }
        }
        self.start();
        true
    }
    pub fn paint(&mut self, cr: &cairo::Context, area: Rect, transform: Matrix, device_scale: f64) {
        let Ok(inverse) = transform.try_invert() else {
            return;
        };
        let points = [
            (area.x, area.y),
            (area.x + area.w, area.y),
            (area.x, area.y + area.h),
            (area.x + area.w, area.y + area.h),
        ]
        .map(|(x, y)| inverse.transform_point(x, y));
        let (w, h) = self.extent();
        let x0 = points
            .iter()
            .map(|p| p.0)
            .fold(f64::INFINITY, f64::min)
            .floor()
            .clamp(0., w as f64) as u32;
        let x1 = points
            .iter()
            .map(|p| p.0)
            .fold(f64::NEG_INFINITY, f64::max)
            .ceil()
            .clamp(0., w as f64) as u32;
        let y0 = points
            .iter()
            .map(|p| p.1)
            .fold(f64::INFINITY, f64::min)
            .floor()
            .clamp(0., h as f64) as u32;
        let y1 = points
            .iter()
            .map(|p| p.1)
            .fold(f64::NEG_INFINITY, f64::max)
            .ceil()
            .clamp(0., h as f64) as u32;
        let scale = transform.xx().hypot(transform.yx()) * device_scale;
        let mut step = 1;
        while step < 1024 && (step * 2) as f64 * scale <= 1. {
            step *= 2;
        }
        let edge = match self.source.geometry {
            region::Geometry::Raster(_) => 512 * step,
            region::Geometry::JpegSequential(..) => {
                debug_assert_eq!(step, 1);
                512
            }
            region::Geometry::Tiff(info) => {
                // Navigation-only TIFF never zooms out below actual pixels.
                // Preserve bounded native work even for wide strips.
                debug_assert_eq!(step, 1);
                tiff_tile_edge(info)
            }
        };
        let mut visible = Vec::new();
        if x0 < x1 && y0 < y1 {
            for y in (y0 / edge..=(y1 - 1) / edge).map(|i| i * edge) {
                for x in (x0 / edge..=(x1 - 1) / edge).map(|i| i * edge) {
                    visible.push(Plan {
                        x,
                        y,
                        width: edge.min(w - x),
                        height: edge.min(h - y),
                        step,
                    });
                }
            }
        }
        let center = ((x0 as f64 + x1 as f64) / 2., (y0 as f64 + y1 as f64) / 2.);
        visible.sort_by(|a, b| {
            let distance = |p: &Plan| {
                (p.x as f64 + p.width as f64 / 2. - center.0).powi(2)
                    + (p.y as f64 + p.height as f64 / 2. - center.1).powi(2)
            };
            distance(a).total_cmp(&distance(b))
        });
        self.wanted = visible.len();
        visible.truncate(self.cell_limit());
        // A changed viewport retires the entire sequential scan, even if
        // some of its tiles remain visible. Never accept a partial old batch.
        if self.source.geometry.is_jpeg()
            && (self.visible.len() != visible.len()
                || !self.visible.iter().all(|key| visible.contains(key)))
        {
            self.jpeg_job = None;
        }
        if self
            .job
            .as_ref()
            .is_some_and(|job| !visible.contains(&job.key))
        {
            self.job = None;
        }
        if (self.source.geometry.is_tiff() || self.source.geometry.is_jpeg())
            && self.visible != visible
            && self.error.as_deref() != Some(CHANGED_IMAGE)
        {
            self.error = None;
        }
        self.visible = visible;
        self.start();
        for cell in &self.cells {
            if cell.key.step != step {
                continue;
            }
            let _ = cr.save();
            cr.set_antialias(cairo::Antialias::None);
            cr.rectangle(
                cell.key.x as f64,
                cell.key.y as f64,
                cell.key.width as f64,
                cell.key.height as f64,
            );
            cr.clip();
            cr.translate(cell.extent.x as f64, cell.extent.y as f64);
            cr.scale(step as f64, step as f64);
            let _ = cr.set_source_surface(&cell.image, 0., 0.);
            cr.source().set_extend(cairo::Extend::Pad);
            cr.source().set_filter(if (scale - 1.).abs() < 1e-9 {
                cairo::Filter::Nearest
            } else {
                cairo::Filter::Bilinear
            });
            let _ = cr.paint();
            let _ = cr.restore();
        }
    }
}

fn halo(key: Plan, size: (u32, u32)) -> Plan {
    let x = key.x.saturating_sub(key.step);
    let y = key.y.saturating_sub(key.step);
    Plan {
        x,
        y,
        width: (key.x + key.width + key.step).min(size.0) - x,
        height: (key.y + key.height + key.step).min(size.1) - y,
        step: key.step,
    }
}

// Notify only after publication, never on a dropped receiver. The UI still
// owns admission and source identity, and the regular timer remains a fallback.
fn publish_region_result<T>(
    sender: mpsc::Sender<T>,
    result: T,
    cancelled: &AtomicBool,
    wake: Option<ImageWake>,
) {
    if sender.send(result).is_ok()
        && !cancelled.load(Ordering::Relaxed)
        && let Some(wake) = wake
    {
        wake();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tiff_viewport_cells_bound_native_blocks_including_halo() {
        let tiled = jwm_tiff_region::SourceInfo {
            width: 16001,
            height: 4501,
            block_width: 256,
            block_height: 256,
        };
        assert_eq!(tiff_tile_edge(tiled), 512);
        let strips = jwm_tiff_region::SourceInfo {
            width: 65536,
            height: 9000,
            block_width: 65536,
            block_height: 42,
        };
        let edge = tiff_tile_edge(strips);
        assert!(edge < 512);
        let blocks = (edge + 2).div_ceil(strips.block_height) + 1;
        assert!(
            u64::from(blocks) * u64::from(strips.block_width) * u64::from(strips.block_height) * 3
                <= 64 * 1024 * 1024
        );
        let tiny = jwm_tiff_region::SourceInfo {
            block_width: 1,
            block_height: 1,
            ..tiled
        };
        assert!(tiff_tile_edge(tiny) < 512);
    }

    #[test]
    fn jpeg_viewport_batch_bounds_and_atomic_publication() {
        let size = (8192, 8194);
        let keys: Vec<_> = (0..MAX_JPEG_CELLS as u32)
            .map(|i| Plan {
                x: (i % 6) * 512,
                y: (i / 6) * 512,
                width: 512,
                height: 512,
                step: 1,
            })
            .collect();
        let extents: Vec<_> = keys.iter().map(|&key| halo(key, size)).collect();
        let plan = worker::jpeg_batch_plan(size, &extents).unwrap();
        assert_eq!(plan.rects().len(), MAX_JPEG_CELLS);
        assert!(plan.packet_bytes() < 32 * 1024 * 1024);
        assert!(plan.packet_bytes() as u64 * 3 < TILE_CREDIT.limit());
        let path = std::env::temp_dir().join(format!("jwm-jpeg-batch-{}.jpg", std::process::id()));
        fs::write(
            &path,
            b"source fixture, no decoding in this publication test",
        )
        .unwrap();
        let (file, version) = open_image_file(&path).unwrap();
        let mut tiles = Tiles::new(Source {
            file: Arc::new(file),
            path: path.clone(),
            version,
            geometry: region::Geometry::JpegSequential(size.0, size.1),
        });
        let key = |x| Plan {
            x,
            y: 0,
            width: 1,
            height: 1,
            step: 1,
        };
        let first = key(0);
        let second = key(1);
        tiles.visible = vec![first, second];
        // Receiver-level test: a failed second surface must not publish the
        // first, and retirement must notify the old child via its cancel flag.
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        tiles.jpeg_job = Some(JpegJob {
            records: vec![(first, first), (second, second)],
            result: rx,
            cancel: cancel.clone(),
        });
        let image = || {
            PreparedImage::from(DecodedImage {
                width: 1,
                height: 1,
                pixels: vec![0; 4],
            })
        };
        tx.send(Ok(vec![
            image(),
            PreparedImage::from(DecodedImage {
                width: 2,
                height: 1,
                pixels: vec![0; 8],
            }),
        ]))
        .unwrap();
        assert!(tiles.poll_jpeg());
        assert!(tiles.cells.is_empty() && tiles.error.is_some());
        assert!(cancel.load(Ordering::Relaxed));
        tiles.error = None;
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        tiles.jpeg_job = Some(JpegJob {
            records: vec![(first, first), (second, second)],
            result: rx,
            cancel: cancel.clone(),
        });
        tx.send(Ok(vec![image(), image()])).unwrap();
        assert!(tiles.poll_jpeg());
        assert_eq!(tiles.cells.len(), 2);
        assert!(tiles.idle() && cancel.load(Ordering::Relaxed));
        // Source version refusal retires both surfaces as one publication.
        let (tx, rx) = mpsc::channel();
        tiles.check = Some(rx);
        tx.send(false).unwrap();
        assert!(tiles.poll());
        assert!(tiles.cells.is_empty() && tiles.error.as_deref() == Some(CHANGED_IMAGE));
        drop(tiles);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn region_completion_wakes_only_after_live_publication() {
        let cancelled = AtomicBool::new(false);
        let (events, received) = mpsc::channel();
        let wake: ImageWake = Arc::new(move || {
            let _ = events.send(());
        });

        let (sender, result) = mpsc::channel();
        publish_region_result(sender, 7, &cancelled, Some(wake.clone()));
        assert_eq!(received.try_recv(), Ok(()));
        assert_eq!(result.try_recv(), Ok(7));

        let (sender, result) = mpsc::channel();
        drop(result);
        publish_region_result(sender, 8, &cancelled, Some(wake.clone()));
        assert_eq!(received.try_recv(), Err(mpsc::TryRecvError::Empty));

        let (sender, result) = mpsc::channel();
        cancelled.store(true, Ordering::Relaxed);
        publish_region_result(sender, 9, &cancelled, Some(wake.clone()));
        assert_eq!(result.try_recv(), Ok(9));
        assert_eq!(received.try_recv(), Err(mpsc::TryRecvError::Empty));

        // No callback: the periodic polling path still owns the result.
        let (sender, result) = mpsc::channel();
        cancelled.store(false, Ordering::Relaxed);
        publish_region_result(sender, 10, &cancelled, None);
        assert_eq!(result.try_recv(), Ok(10));
        assert_eq!(received.try_recv(), Err(mpsc::TryRecvError::Empty));
    }

    #[test]
    fn independent_region_viewports_continue_on_completion_events() {
        let root = std::env::temp_dir().join(format!("jwm-region-wake-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let (events, received) = mpsc::channel();
        let key = |x| Plan {
            x,
            y: 0,
            width: 1,
            height: 1,
            step: 1,
        };
        let consumer = |id: usize, red: u8| {
            let path = root.join(id.to_string()).with_extension("ppm");
            let mut bytes = b"P6\n3 1\n255\n".to_vec();
            bytes.extend_from_slice(&[red, 21, 31, red + 1, 22, 32, red + 2, 23, 33]);
            fs::write(&path, bytes).unwrap();
            let (file, version) = open_image_file(&path).unwrap();
            let header = region::Header::probe(&file).unwrap().unwrap();
            let mut tiles = Tiles::new(Source {
                file: Arc::new(file),
                path,
                version,
                geometry: region::Geometry::Raster(header),
            });
            tiles.credit = ByteBudget::new(1024 * 1024);
            tiles.visible = vec![key(0), key(2)];
            let events = events.clone();
            tiles.set_wake(Some(Arc::new(move || {
                let _ = events.send(id);
            })));
            tiles
        };
        let mut views = [consumer(0, 10), consumer(1, 40)];
        for tiles in &mut views {
            tiles.start();
        }
        let mut accepted = [0usize; 2];
        // No periodic polling before a completion: one published tile
        // wakes only its owning view, whose poll launches the next one.
        for _ in 0..4 {
            let id = received.recv_timeout(Duration::from_secs(2)).unwrap();
            let tiles = &mut views[id];
            assert!(tiles.poll(), "wake preceded publication");
            let index = accepted[id];
            assert_eq!(tiles.cells.len(), index + 1);
            let cell = tiles.cells.back_mut().unwrap();
            let x = if index == 0 { 0 } else { 2 };
            assert_eq!(cell.key, key(x));
            let offset = (x - cell.extent.x) as usize * 4;
            let red = if id == 0 { 10 } else { 40 };
            let expected = u32::from_be_bytes([255, red + x as u8, 21 + x as u8, 31 + x as u8]);
            let pixels = cell.image.data().unwrap();
            assert_eq!(&pixels[offset..offset + 4], &expected.to_ne_bytes());
            accepted[id] += 1;
        }
        assert_eq!(accepted, [2, 2]);
        assert!(views.iter().all(|v| v.job.is_none() && v.error.is_none()));
        assert_eq!(received.try_recv(), Err(mpsc::TryRecvError::Empty));
        drop(views);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn first_native_tile_is_the_visible_center_not_file_origin() {
        let path =
            std::env::temp_dir().join(format!("jwm-region-priority-{}.ppm", std::process::id()));
        {
            use std::io::Write;
            let mut file = File::create(&path).unwrap();
            file.write_all(b"P6\n16000 12000\n255\n").unwrap();
            file.set_len(19 + 16000 * 12000 * 3).unwrap();
        }
        let (file, version) = open_image_file(&path).unwrap();
        let header = region::Header::probe(&file).unwrap().unwrap();
        let mut tiles = Tiles::new(Source {
            file: Arc::new(file),
            path: path.clone(),
            version,
            geometry: region::Geometry::Raster(header),
        });
        let output = ImageSurface::create(Format::ARgb32, 960, 680).unwrap();
        let cr = cairo::Context::new(&output).unwrap();
        let mut transform = Matrix::identity();
        transform.translate(480., 378.);
        transform.translate(-8000., -6000.);
        cr.transform(transform);
        tiles.paint(&cr, Rect::new(0., 108., 960., 540.), transform, 1.);
        let job = tiles.job.as_ref().unwrap();
        assert_eq!(
            job.key,
            Plan {
                x: 7680,
                y: 5632,
                width: 512,
                height: 512,
                step: 1
            }
        );
        let cancelled = job.cancel.clone();
        drop(tiles);
        assert!(cancelled.load(Ordering::Relaxed));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn credit_pressure_keeps_visible_cells_and_retries_only_latest_missing_tile() {
        let path = std::env::temp_dir().join(format!(
            "jwm-region-credit-pressure-{}.ppm",
            std::process::id()
        ));
        let mut file_bytes = b"P6\n4 1\n255\n".to_vec();
        file_bytes.extend_from_slice(&[11, 21, 31, 12, 22, 32, 13, 23, 33, 14, 24, 34]);
        fs::write(&path, file_bytes).unwrap();
        let (file, version) = open_image_file(&path).unwrap();
        let header = region::Header::probe(&file).unwrap().unwrap();
        let mut tiles = Tiles::new(Source {
            file: Arc::new(file),
            path: path.clone(),
            version,
            geometry: region::Geometry::Raster(header),
        });
        tiles.credit = ByteBudget::new(8192);
        let key = |x| Plan {
            x,
            y: 0,
            width: 1,
            height: 1,
            step: 1,
        };
        for x in [0, 3] {
            let plan = key(x);
            let image = worker::region_credited(
                &tiles.source.file,
                plan,
                &AtomicBool::new(false),
                Some(
                    tiles
                        .credit
                        .reserve(&worker::region_credit_cost(plan).unwrap())
                        .unwrap(),
                ),
            )
            .unwrap();
            tiles.cells.push_back(Cell {
                key: plan,
                extent: plan,
                image: surface(image).unwrap(),
            });
        }

        let pinned = tiles.credit.reserve(&[4096]).unwrap();
        tiles.visible = vec![key(0), key(1)];
        assert!(!tiles.poll());
        assert!(tiles.job.is_none() && tiles.error.is_none());
        assert_eq!(tiles.cells.len(), 1);
        assert_eq!(tiles.cells[0].key, key(0));
        assert_eq!(tiles.credit.used(), 4096 + 16);

        tiles.visible = vec![key(0), key(2)];
        drop(pinned);
        assert!(!tiles.poll());
        assert_eq!(tiles.job.as_ref().unwrap().key, key(2));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !tiles.poll() {
            assert!(Instant::now() < deadline, "latest tile was not decoded");
            std::thread::yield_now();
        }
        assert!(tiles.error.is_none() && tiles.job.is_none());
        assert_eq!(tiles.cells.len(), 2);
        assert_eq!(tiles.cells[0].key, key(0));
        assert_eq!(tiles.cells[1].key, key(2));
        let bytes = tiles.cells[1].image.data().unwrap();
        assert_eq!(&bytes[4..8], &0xff0d_1721_u32.to_ne_bytes());
        drop(bytes);
        drop(tiles);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn independent_tile_consumers_share_credit_until_the_last_cairo_reference() {
        let root =
            std::env::temp_dir().join(format!("jwm-region-two-consumers-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let key = Plan {
            x: 1,
            y: 0,
            width: 1,
            height: 1,
            step: 1,
        };
        // The key above adds exactly one neighboring pixel on each side.
        let cost = worker::region_credit_cost(Plan {
            x: 0,
            width: 3,
            ..key
        })
        .unwrap();
        let packet_bytes = cost[2];
        let credit = ByteBudget::new(cost.into_iter().sum());
        let consumer = |name: &str, red: u8| {
            let path = root.join(name);
            let mut bytes = b"P6\n3 1\n255\n".to_vec();
            bytes.extend_from_slice(&[1, 2, 3, red, 20, 30, 4, 5, 6]);
            fs::write(&path, bytes).unwrap();
            let (file, version) = open_image_file(&path).unwrap();
            let header = region::Header::probe(&file).unwrap().unwrap();
            let mut tiles = Tiles::new(Source {
                file: Arc::new(file),
                path,
                version,
                geometry: region::Geometry::Raster(header),
            });
            tiles.credit = credit.clone();
            tiles.visible = vec![key];
            tiles
        };
        let mut left = consumer("left.ppm", 10);
        let mut right = consumer("right.ppm", 40);
        let settle = |tiles: &mut Tiles| {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !tiles.poll() {
                assert!(Instant::now() < deadline, "consumer tile was not decoded");
                std::thread::yield_now();
            }
            assert!(tiles.error.is_none() && tiles.job.is_none());
            assert_eq!(tiles.cells.len(), 1);
        };
        left.start();
        assert!(left.job.is_some());
        settle(&mut left);
        assert_eq!(credit.used(), packet_bytes);
        assert!(!right.poll());
        assert!(right.job.is_none() && right.error.is_none());

        let mut last = left.cells.front().unwrap().image.clone();
        drop(left);
        assert_eq!(&last.data().unwrap()[4..8], &0xff0a_141e_u32.to_ne_bytes());
        assert_eq!(credit.used(), packet_bytes);
        assert!(!right.poll());
        assert!(right.job.is_none() && right.error.is_none());

        drop(last);
        assert_eq!(credit.used(), 0);
        right.start();
        assert!(right.job.is_some());
        settle(&mut right);
        let image = &mut right.cells.front_mut().unwrap().image;
        assert_eq!(&image.data().unwrap()[4..8], &0xff28_141e_u32.to_ne_bytes());
        drop(right);
        assert_eq!(credit.used(), 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn full_cache_keeps_the_oldest_cell_when_it_is_still_visible() {
        let path =
            std::env::temp_dir().join(format!("jwm-region-full-cache-{}.ppm", std::process::id()));
        let mut bytes = b"P6\n50 1\n255\n".to_vec();
        for x in 0..50 {
            bytes.extend_from_slice(&[x, 21, 31]);
        }
        fs::write(&path, bytes).unwrap();
        let (file, version) = open_image_file(&path).unwrap();
        let header = region::Header::probe(&file).unwrap().unwrap();
        let mut tiles = Tiles::new(Source {
            file: Arc::new(file),
            path: path.clone(),
            version,
            geometry: region::Geometry::Raster(header),
        });
        tiles.credit = ByteBudget::new(1 << 20);
        let key = |x| Plan {
            x,
            y: 0,
            width: 1,
            height: 1,
            step: 1,
        };
        for x in 0..MAX_CELLS as u32 {
            let plan = key(x);
            let image = prepare_surface_pixels(
                region::read(&tiles.source.file, plan, 1, &AtomicBool::new(false)).unwrap(),
            );
            tiles.cells.push_back(Cell {
                key: plan,
                extent: plan,
                image: surface(image).unwrap(),
            });
        }
        tiles.visible = vec![key(0), key(49)];
        assert!(!tiles.poll());
        assert_eq!(tiles.job.as_ref().unwrap().key, key(49));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !tiles.poll() {
            assert!(
                Instant::now() < deadline,
                "new viewport tile was not decoded"
            );
            std::thread::yield_now();
        }
        assert!(tiles.error.is_none());
        assert_eq!(tiles.cells.len(), MAX_CELLS);
        assert_eq!(tiles.cells[0].key, key(0), "visible tile was evicted");
        assert_eq!(
            tiles.cells[1].key,
            key(2),
            "oldest stale tile must go first"
        );
        let last = tiles.cells.back_mut().unwrap();
        assert_eq!(last.key, key(49));
        let pixels = last.image.data().unwrap();
        assert_eq!(&pixels[4..8], &0xff31_151f_u32.to_ne_bytes());
        drop(pixels);
        assert!(
            tiles.job.is_none(),
            "avoided an unnecessary visible re-decode"
        );
        drop(tiles);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn halo_tiles_match_whole_raster_bilinear_at_fractional_seams() {
        let path = std::env::temp_dir().join(format!("jwm-region-seam-{}.ppm", std::process::id()));
        let mut bytes = b"P6\n1024 512\n255\n".to_vec();
        for y in 0..512 {
            for x in 0..1024 {
                bytes.extend_from_slice(&[if x < 512 { 0 } else { 255 }, (y % 251) as u8, 77]);
            }
        }
        fs::write(&path, bytes).unwrap();
        let (file, version) = open_image_file(&path).unwrap();
        let header = region::Header::probe(&file).unwrap().unwrap();
        let source = Source {
            file: Arc::new(file),
            path: path.clone(),
            version,
            geometry: region::Geometry::Raster(header),
        };
        let full = region::read(
            &source.file,
            Plan {
                x: 0,
                y: 0,
                width: 1024,
                height: 512,
                step: 1,
            },
            1024 * 1024,
            &AtomicBool::new(false),
        )
        .unwrap();
        let full = surface(prepare_surface_pixels(full)).unwrap();
        let mut tiles = Tiles::new(source);
        for x in [0, 512] {
            let key = Plan {
                x,
                y: 0,
                width: 512,
                height: 512,
                step: 1,
            };
            let extent = Plan {
                x: x.saturating_sub(1),
                y: 0,
                width: 513,
                height: 512,
                step: 1,
            };
            let decoded = region::read(
                &tiles.source.file,
                extent,
                1024 * 1024,
                &AtomicBool::new(false),
            )
            .unwrap();
            tiles.cells.push_back(Cell {
                key,
                extent,
                image: surface(prepare_surface_pixels(decoded)).unwrap(),
            });
        }
        for scale in [0.7, 1., 1.5625] {
            let mut reference = ImageSurface::create(Format::ARgb32, 800, 600).unwrap();
            let mut actual = ImageSurface::create(Format::ARgb32, 800, 600).unwrap();
            let mut matrix = Matrix::identity();
            matrix.translate(400., 300.);
            matrix.scale(scale, scale);
            matrix.translate(-512., -256.);
            {
                let cr = cairo::Context::new(&reference).unwrap();
                cr.transform(matrix);
                let _ = cr.set_source_surface(&full, 0., 0.);
                cr.source().set_filter(if scale == 1. {
                    cairo::Filter::Nearest
                } else {
                    cairo::Filter::Bilinear
                });
                cr.source().set_extend(cairo::Extend::Pad);
                cr.paint().unwrap();
            }
            {
                let cr = cairo::Context::new(&actual).unwrap();
                cr.transform(matrix);
                let _ = cr.set_source_surface(&full, 0., 0.);
                cr.source().set_filter(cairo::Filter::Bilinear);
                cr.paint().unwrap();
                tiles.paint(&cr, Rect::new(0., 0., 800., 600.), matrix, 1.);
            }
            let expected = reference.data().unwrap();
            let actual = actual.data().unwrap();
            for y in 200..400 {
                for x in 390..410 {
                    let p = (y * 800 + x) * 4;
                    for channel in 0..4 {
                        assert!(
                            (expected[p + channel] as i16 - actual[p + channel] as i16).abs() <= 1,
                            "seam at {x},{y} scale {scale}"
                        );
                    }
                }
            }
        }
        fs::remove_file(path).unwrap();
    }
}
