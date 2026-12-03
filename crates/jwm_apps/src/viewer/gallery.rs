use super::{
    CollectionVersions, PreparedImage, open_expected_image_file, surface, verify_image_source,
    worker,
};
use crate::ui::{self, Icon, Rect};
use cairo::{Context, Filter, ImageSurface};
use jwm_content_core::{ByteCache, FileVersion};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
    time::{Duration, Instant},
};

const GRID_WIDTH: f64 = 148.;
const ROW_HEIGHT: f64 = 132.;
const STRIP_WIDTH: f64 = 116.;
const STRIP_HEIGHT: f64 = 105.;
const TILE_PAD: f64 = 5.;
const MAX_VISIBLE: usize = 48;
const CACHE_ENTRIES: usize = 72;
const CACHE_BYTES: usize = 12 * 1024 * 1024;
const REVALIDATE_AFTER: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
pub(crate) enum GridMove {
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    First,
    Last,
}

pub(crate) struct Cell {
    pub(crate) index: usize,
    pub(crate) area: Rect,
}

struct Cached {
    path: PathBuf,
    version: FileVersion,
    image: ImageSurface,
}

enum Thumbnail {
    Valid,
    Decoded(PreparedImage, FileVersion),
}

struct Job {
    cancelled: Arc<AtomicBool>,
    reply: Receiver<(PathBuf, Result<Thumbnail, String>)>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

pub(crate) struct Gallery {
    pub(crate) grid: bool,
    pub(crate) strip: bool,
    pub(crate) cursor: usize,
    row: usize,
    wanted: Vec<PathBuf>,
    pending: bool,
    next_check: Option<Instant>,
    ready: HashSet<PathBuf>,
    cache: ByteCache<Cached>,
    job: Option<Job>,
    collection_versions: Option<CollectionVersions>,
}

impl Gallery {
    pub(crate) fn new() -> Self {
        Self {
            grid: false,
            strip: false,
            cursor: 0,
            row: 0,
            wanted: Vec::new(),
            pending: false,
            next_check: None,
            ready: HashSet::new(),
            cache: ByteCache::new(CACHE_BYTES, CACHE_ENTRIES),
            job: None,
            collection_versions: None,
        }
    }

    pub(crate) fn reset(&mut self, current: usize) {
        self.cursor = current;
        self.row = 0;
        self.set_wanted(Vec::new());
        self.cache.clear();
    }

    pub(super) fn set_collection_versions(&mut self, versions: Option<CollectionVersions>) {
        self.collection_versions = versions;
    }

    pub(crate) fn toggle_grid(&mut self, current: usize, body: Rect, count: usize) {
        self.grid = !self.grid;
        if self.grid {
            self.cursor = current;
            self.reveal_cursor(body, count);
        }
        self.set_wanted(Vec::new());
    }

    pub(crate) fn toggle_strip(&mut self) {
        self.strip = !self.strip;
        self.set_wanted(Vec::new());
    }

    pub(crate) fn close_grid(&mut self) {
        self.grid = false;
        self.hide();
    }

    pub(crate) fn hide(&mut self) {
        self.set_wanted(Vec::new());
    }

    pub(crate) fn strip_area(&self, body: Rect, count: usize) -> Option<Rect> {
        (self.strip && !self.grid && count > 0 && body.h > STRIP_HEIGHT + 20.)
            .then(|| Rect::new(body.x, body.y + body.h - STRIP_HEIGHT, body.w, STRIP_HEIGHT))
    }

    pub(crate) fn photo_area(&self, body: Rect, count: usize) -> Rect {
        self.strip_area(body, count).map_or(body, |strip| Rect {
            h: body.h - strip.h,
            ..body
        })
    }

    pub(crate) fn move_cursor(&mut self, motion: GridMove, body: Rect, count: usize) {
        if count == 0 {
            return;
        }
        let (columns, rows) = grid_shape(body);
        self.cursor = match motion {
            GridMove::Left => self.cursor.saturating_sub(1),
            GridMove::Right => self.cursor.saturating_add(1),
            GridMove::Up => self.cursor.saturating_sub(columns),
            GridMove::Down => self.cursor.saturating_add(columns),
            GridMove::PageUp => self.cursor.saturating_sub(columns * rows),
            GridMove::PageDown => self.cursor.saturating_add(columns * rows),
            GridMove::First => 0,
            GridMove::Last => count - 1,
        }
        .min(count - 1);
        self.reveal_cursor(body, count);
    }

    fn reveal_cursor(&mut self, body: Rect, count: usize) {
        let (columns, page_rows) = grid_shape(body);
        let wanted = self.cursor / columns;
        if wanted < self.row {
            self.row = wanted;
        } else if wanted >= self.row + page_rows {
            self.row = wanted + 1 - page_rows;
        }
        self.row = self
            .row
            .min(count.div_ceil(columns).saturating_sub(page_rows));
    }

    pub(crate) fn scroll(&mut self, direction: f64, body: Rect, count: usize) {
        if !direction.is_finite() || direction == 0. {
            return;
        }
        let (columns, rows) = grid_shape(body);
        self.row = if direction > 0. {
            self.row.saturating_sub(1)
        } else {
            self.row.saturating_add(1)
        }
        .min(count.div_ceil(columns).saturating_sub(rows));
        if count > 0 {
            self.cursor = self.cursor.clamp(
                (self.row * columns).min(count - 1),
                ((self.row + rows) * columns)
                    .saturating_sub(1)
                    .min(count - 1),
            );
        }
    }

    pub(crate) fn draw(
        &mut self,
        cr: &Context,
        area: Rect,
        paths: &[PathBuf],
        current: usize,
        pointer: (f64, f64),
    ) -> Vec<Cell> {
        let cells = if self.grid {
            self.grid_cells(area, paths.len())
        } else {
            strip_cells(area, paths.len(), current)
        };
        self.set_wanted(cells.iter().map(|cell| paths[cell.index].clone()).collect());
        let selected = if self.grid { self.cursor } else { current };
        let _ = cr.save();
        cr.rectangle(area.x, area.y, area.w, area.h);
        cr.clip();
        ui::fill(cr, area, ui::canvas());
        if !self.grid {
            ui::fill(cr, Rect::new(area.x, area.y, area.w, 1.), ui::line());
        }
        for cell in &cells {
            let path = &paths[cell.index];
            let tile = cell.area;
            let active = cell.index == selected;
            let hovered = tile.contains(pointer.0, pointer.1);
            if active {
                ui::rounded(cr, tile, ui::accent());
            }
            let inset = Rect::new(tile.x + 2., tile.y + 2., tile.w - 4., tile.h - 4.);
            ui::rounded(cr, inset, if hovered { ui::hover() } else { ui::panel() });
            let picture = Rect::new(inset.x + 4., inset.y + 4., inset.w - 8., inset.h - 27.);
            if picture.w > 0. && picture.h > 0. {
                if let Some(image) = self.cached_thumbnail(path) {
                    paint(cr, image, picture);
                } else {
                    ui::icon(
                        cr,
                        Icon::Image,
                        picture.x + (picture.w - 20.) / 2.,
                        picture.y + (picture.h - 20.) / 2.,
                    );
                }
                if let Some(name) = path.file_name() {
                    ui::text(
                        cr,
                        &name.to_string_lossy(),
                        Rect::new(inset.x + 6., picture.y + picture.h, inset.w - 12., 23.),
                        11.,
                        ui::text_color(),
                    );
                }
            }
        }
        let _ = cr.restore();
        cells
    }

    fn grid_cells(&mut self, area: Rect, count: usize) -> Vec<Cell> {
        let (columns, page_rows) = grid_shape(area);
        self.row = self
            .row
            .min(count.div_ceil(columns).saturating_sub(page_rows));
        let cell_width = area.w / columns as f64;
        let first = self.row * columns;
        let visible_rows = (area.h / ROW_HEIGHT).ceil().max(1.) as usize;
        cells(
            area,
            first,
            (visible_rows * columns).min(MAX_VISIBLE),
            count,
            columns,
            cell_width,
            ROW_HEIGHT,
        )
    }

    fn cached_thumbnail(&self, path: &Path) -> Option<&ImageSurface> {
        if !self.ready.contains(path) {
            return None;
        }
        self.cache
            .iter()
            .find(|entry| entry.path == path)
            .map(|entry| &entry.image)
    }

    fn set_wanted(&mut self, wanted: Vec<PathBuf>) {
        if self.wanted == wanted {
            return;
        }
        if let Some(job) = &self.job {
            job.cancelled.store(true, Ordering::Relaxed);
        }
        self.wanted = wanted;
        self.pending = !self.wanted.is_empty();
        self.next_check = None;
        self.ready.clear();
        self.start();
    }

    pub(crate) fn loading(&self) -> bool {
        self.job.is_some()
    }

    fn start(&mut self) {
        if self.job.is_some() || !std::mem::take(&mut self.pending) {
            return;
        }
        let mut seen = HashSet::new();
        let mut lanes = [Vec::new(), Vec::new()];
        for (index, path) in self
            .wanted
            .iter()
            .filter(|path| seen.insert(*path))
            .enumerate()
        {
            let decoded = self
                .cache
                .iter()
                .find(|item| item.path == *path)
                .map(|item| item.version);
            let expected = self
                .collection_versions
                .as_ref()
                .and_then(|versions| versions.get(path))
                .copied();
            lanes[index % 2].push((path.clone(), decoded, expected));
        }
        let (send, reply) = mpsc::sync_channel(4);
        let cancelled = Arc::new(AtomicBool::new(false));
        for lane in lanes.into_iter().filter(|lane| !lane.is_empty()) {
            let token = cancelled.clone();
            let send = send.clone();
            let _ = std::thread::Builder::new()
                .name("jwm-thumbnail".into())
                .spawn(move || {
                    for (target, decoded, expected) in lane {
                        if token.load(Ordering::Relaxed) {
                            break;
                        }
                        let result = (|| {
                            if let Some(decoded) = decoded {
                                let (source, version) =
                                    open_expected_image_file(&target, expected)?;
                                if decoded == version {
                                    verify_image_source(&source, &target, version)?;
                                    return Ok(Thumbnail::Valid);
                                }
                            }
                            worker::thumbnail(&target, expected, &token)
                                .map(|(image, version)| Thumbnail::Decoded(image, version))
                        })();
                        if token.load(Ordering::Relaxed) || send.send((target, result)).is_err() {
                            break;
                        }
                    }
                });
        }
        self.job = Some(Job { cancelled, reply });
    }

    pub(crate) fn poll(&mut self) -> bool {
        let Some(job) = &self.job else {
            if self.next_check.is_some_and(|time| Instant::now() >= time) {
                self.next_check = None;
                self.pending = !self.wanted.is_empty();
                self.start();
            }
            return false;
        };
        let active = !job.cancelled.load(Ordering::Relaxed);
        let mut dirty = false;
        let mut ended = false;
        // Drain a bounded group of completions to leave time for keyboard and
        // pointer input while a cached page is being validated.
        for _ in 0..8 {
            let (path, reply) = match job.reply.try_recv() {
                Ok(reply) => reply,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    ended = true;
                    break;
                }
            };
            if !active {
                continue;
            }
            match reply {
                Ok(Thumbnail::Valid) => {
                    let position = self.cache.iter().position(|entry| entry.path == path);
                    if position
                        .and_then(|position| self.cache.touch(position))
                        .is_some()
                    {
                        dirty |= self.ready.insert(path);
                    }
                }
                Ok(Thumbnail::Decoded(image, version)) => {
                    self.cache.retain(|entry| entry.path != path);
                    let bytes = image.pixels.as_ref().len();
                    if let Ok(image) = surface(image)
                        && self.cache.insert(
                            Cached {
                                path: path.clone(),
                                version,
                                image,
                            },
                            bytes,
                        )
                    {
                        self.ready.insert(path);
                        dirty = true;
                    } else {
                        dirty |= self.ready.remove(&path);
                    }
                }
                Err(_) => {
                    self.cache.retain(|entry| entry.path != path);
                    dirty |= self.ready.remove(&path);
                }
            }
        }
        if ended {
            self.job = None;
            if active && !self.wanted.is_empty() {
                self.next_check = Some(Instant::now() + REVALIDATE_AFTER);
            }
            self.start();
        }
        dirty
    }
}

fn grid_shape(area: Rect) -> (usize, usize) {
    let columns = ((area.w / GRID_WIDTH).floor() as usize).clamp(1, 12);
    let rows = ((area.h / ROW_HEIGHT).floor() as usize).clamp(1, MAX_VISIBLE / columns);
    (columns, rows)
}

fn strip_cells(area: Rect, count: usize, current: usize) -> Vec<Cell> {
    let columns = ((area.w / STRIP_WIDTH).floor() as usize)
        .clamp(1, 22)
        .min(count.max(1));
    let first = current
        .saturating_sub(columns / 2)
        .min(count.saturating_sub(columns));
    cells(
        area,
        first,
        columns,
        count,
        columns,
        area.w / columns as f64,
        area.h,
    )
}

fn cells(
    area: Rect,
    first: usize,
    visible: usize,
    count: usize,
    columns: usize,
    width: f64,
    height: f64,
) -> Vec<Cell> {
    (first..first.saturating_add(visible).min(count))
        .filter_map(|index| {
            let local = index - first;
            let x = area.x + (local % columns) as f64 * width + TILE_PAD;
            let y = area.y + (local / columns) as f64 * height + TILE_PAD;
            let width = width - 2. * TILE_PAD;
            let height = (area.y + area.h - y).min(height - 2. * TILE_PAD);
            (width > 12. && height > 12.).then_some(Cell {
                index,
                area: Rect::new(x, y, width, height),
            })
        })
        .collect()
}

fn paint(cr: &Context, image: &ImageSurface, area: Rect) {
    let scale = (area.w / f64::from(image.width())).min(area.h / f64::from(image.height()));
    let x = area.x + (area.w - f64::from(image.width()) * scale) / 2.;
    let y = area.y + (area.h - f64::from(image.height()) * scale) / 2.;
    let _ = cr.save();
    cr.translate(x, y);
    cr.scale(scale, scale);
    if cr.set_source_surface(image, 0., 0.).is_ok() {
        cr.source().set_filter(Filter::Bilinear);
        let _ = cr.paint();
    }
    let _ = cr.restore();
}
