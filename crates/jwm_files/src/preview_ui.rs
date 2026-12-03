use crate::preview_race::{self as race, Event, RequestCause, record};
use crate::selection::PrimarySelectionExt;
mod images;
pub(crate) use images::format as image_format;

use super::{Browser, Shared, row_model::FileRowModel, tabs::TabId, wake::Completion};
use futures_channel::oneshot;
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4::{gio, glib};
use jwm_content_core::image_collection::{CLI_PREFIX, ImageCollection, MAX_IMAGES};
use jwm_file_core::{
    ArchiveEntryKind, ArchivePreview, Cancellation, DirectoryHandle, FileEntry, FileIdentity,
    FileKind, PreviewError, PreviewFormat, PreviewSize, PreviewVersion, TextPreview, WavePreview,
    archive_output_name, read_archive_preview,
};
use std::{
    cell::{Cell, RefCell},
    ffi::OsString,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone)]
struct Target {
    parent: Arc<DirectoryHandle>,
    path: PathBuf,
    name: OsString,
    identity: FileIdentity,
    bytes: Option<u64>,
    modified: Option<SystemTime>,
}

thread_local! {
    static PREVIEWS: RefCell<Vec<Weak<PreviewState>>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn paths(window: &gtk::ApplicationWindow) -> Vec<PathBuf> {
    PREVIEWS.with_borrow_mut(|previews| {
        previews.retain(|preview| preview.strong_count() != 0);
        previews
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|preview| preview.owner.upgrade().as_ref() == Some(window))
            .flat_map(|preview| preview.paths())
            .collect()
    })
}

pub(crate) fn release_for_mount(
    window: &gtk::ApplicationWindow,
    under: &dyn Fn(&Path) -> bool,
) -> Vec<mpsc::Receiver<()>> {
    PREVIEWS.with_borrow_mut(|previews| {
        previews.retain(|preview| preview.strong_count() != 0);
        let mut waiting = Vec::new();
        for preview in previews
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|preview| preview.owner.upgrade().as_ref() == Some(window))
        {
            if !preview.paths().iter().any(|path| under(path)) {
                continue;
            }
            let close = preview
                .cursor
                .borrow()
                .as_ref()
                .is_some_and(|cursor| under(&cursor.target.path))
                || preview
                    .pending
                    .borrow()
                    .as_ref()
                    .is_some_and(|request| under(&request.target.path));
            if let Some(job) = preview
                .viewer_handoff
                .borrow()
                .as_ref()
                .filter(|job| under(&job.path))
            {
                job.cancel.cancel();
                waiting.push(job.done.wait());
            }
            if preview
                .running_path
                .borrow()
                .as_ref()
                .is_some_and(|path| under(path))
            {
                if let Some(cancel) = preview.running.borrow().as_ref() {
                    cancel.cancel();
                }
                if let Some(completion) = preview.running_done.borrow().as_ref() {
                    waiting.push(completion.wait());
                }
            }
            if let Some(prefetch) = preview
                .prefetch
                .borrow()
                .as_ref()
                .filter(|job| under(job.path()))
            {
                waiting.push(prefetch.release());
            }
            if close {
                let popup = preview
                    .current
                    .borrow()
                    .as_ref()
                    .and_then(|view| view.window.upgrade());
                preview.reset();
                if let Some(popup) = popup {
                    popup.close();
                }
            }
        }
        waiting
    })
}

struct PreviewCursor {
    tab: TabId,
    position: usize,
    target: Target,
    collection: Option<SelectedImages>,
}

#[derive(Clone)]
struct SelectedImages {
    entries: Rc<[(usize, Target)]>,
    current: usize,
}

impl PreviewCursor {
    fn at(browser: &Browser, position: usize) -> Option<Self> {
        let entry = browser.entries.get(position)?;
        if entry.kind != FileKind::Regular {
            return None;
        }
        Some(Self {
            tab: browser.tabs.active_id(),
            position,
            target: Target {
                parent: browser.parent.as_ref()?.clone(),
                path: browser.path().clone(),
                name: entry.name.clone(),
                identity: entry.identity?,
                bytes: entry.bytes,
                modified: entry.modified,
            },
            collection: None,
        })
    }

    fn from_selection(browser: &Browser, selected: &gtk::Bitset) -> Option<Self> {
        match selected.size() as usize {
            0 => None,
            1 => Self::at(browser, selected.minimum() as usize),
            count if count <= MAX_IMAGES => {
                let entries: Vec<_> = crate::selection::positions(selected)
                    .map(|position| {
                        let cursor = Self::at(browser, position as usize)?;
                        images::format(Path::new(&cursor.target.name))?;
                        Some((cursor.position, cursor.target))
                    })
                    .collect::<Option<_>>()?;
                let (position, target) = entries.first()?.clone();
                Some(Self {
                    tab: browser.tabs.active_id(),
                    position,
                    target,
                    collection: Some(SelectedImages {
                        entries: entries.into(),
                        current: 0,
                    }),
                })
            }
            _ => None,
        }
    }

    fn in_browser(&self, browser: &Browser) -> bool {
        browser.tabs.active_id() == self.tab
            && browser.path() == &self.target.path
            && browser
                .parent
                .as_ref()
                .is_some_and(|parent| parent.identity() == self.target.parent.identity())
    }

    fn position_of(browser: &Browser, position: usize, target: &Target) -> Option<usize> {
        let current = |entry: &FileEntry| {
            entry.kind == FileKind::Regular
                && entry.name == target.name
                && entry.identity == Some(target.identity)
        };
        if browser.entries.get(position).is_some_and(current) {
            Some(position)
        } else {
            browser.entries.iter().position(current)
        }
    }

    fn step(&self, browser: &Browser, forward: bool) -> Option<Self> {
        if !self.in_browser(browser) {
            return None;
        }
        if let Some(collection) = &self.collection {
            let current = if forward {
                collection.current + 1
            } else {
                collection.current.checked_sub(1)?
            };
            let (row, target) = collection.entries.get(current)?;
            return Some(Self {
                tab: self.tab,
                position: Self::position_of(browser, *row, target).unwrap_or(usize::MAX),
                target: target.clone(),
                collection: Some(SelectedImages {
                    entries: collection.entries.clone(),
                    current,
                }),
            });
        }
        let position = Self::position_of(browser, self.position, &self.target)?;
        let valid = |entry: &FileEntry| entry.kind == FileKind::Regular && entry.identity.is_some();
        let next = if forward {
            position + 1 + browser.entries[position + 1..].iter().position(valid)?
        } else {
            browser.entries[..position].iter().rposition(valid)?
        };
        Self::at(browser, next)
    }
}

fn committed(selection: &gtk::MultiSelection, browser: &Browser) -> bool {
    browser.pending.is_none()
        && selection
            .model()
            .and_downcast::<FileRowModel>()
            .is_some_and(|model| model.represents(&browser.entries))
}

#[derive(Clone, Copy)]
struct Trace {
    id: u64,
    start: Option<Instant>,
}

// One pending frame observation per preview. Disconnect when superseded or
// closed: an unmapped window need not emit another after-paint signal.
struct PaintTrace {
    clock: gtk::gdk::FrameClock,
    handlers: Vec<glib::SignalHandlerId>,
}

impl Drop for PaintTrace {
    fn drop(&mut self) {
        for handler in self.handlers.drain(..) {
            self.clock.disconnect(handler);
        }
    }
}

impl Trace {
    fn new(id: u64) -> Self {
        Self {
            id,
            start: (std::env::var_os("JWM_FILE_PREVIEW_TRACE").as_deref()
                == Some(std::ffi::OsStr::new("1")))
            .then(Instant::now),
        }
    }

    fn fields(self, phase: &str, details: std::fmt::Arguments<'_>) {
        if let Some(start) = self.start {
            eprintln!(
                "JWM preview trace id={} phase={phase} elapsed_us={} {details}",
                self.id,
                start.elapsed().as_micros()
            );
        }
    }

    fn mark(self, phase: &str) {
        self.fields(phase, format_args!(""));
    }
}

struct Request {
    trace: Trace,
    target: Target,
    original: bool,
    expected: Option<PreviewVersion>,
}

#[derive(Clone, Copy)]
struct Shown {
    version: PreviewVersion,
    source_width: u32,
    source_height: u32,
    fit_width: u32,
    fit_height: u32,
}

impl Shown {
    fn needs_more_pixels(self, width: u32, height: u32) -> bool {
        (PreviewSize::Fit { width, height })
            .dimensions(self.source_width, self.source_height)
            .is_ok_and(|(w, h)| self.fit_width < w || self.fit_height < h)
    }
}

enum PreviewPayload {
    Text(PreviewBody),
    Wave(WavePreview),
    Archive(ArchivePreview),
    Image(images::Loaded, PreviewFormat),
}

fn format_target_meta(bytes: Option<u64>, modified: Option<SystemTime>) -> String {
    let mut parts = Vec::new();
    if let Some(bytes) = bytes {
        parts.push(glib::format_size_full(bytes, glib::FormatSizeFlags::IEC_UNITS).to_string());
    }
    if let Some(time) = modified {
        let seconds = match time.duration_since(UNIX_EPOCH) {
            Ok(duration) => i64::try_from(duration.as_secs()).ok(),
            Err(error) => {
                let duration = error.duration();
                i64::try_from(duration.as_secs())
                    .ok()
                    .map(|secs| -secs - i64::from(duration.subsec_nanos() != 0))
            }
        };
        if let Some(formatted) = seconds
            .and_then(|secs| glib::DateTime::from_unix_local(secs).ok())
            .and_then(|dt| dt.format("%Y-%m-%d %H:%M").ok())
        {
            parts.push(formatted.to_string());
        }
    }
    parts.join(" · ")
}

fn archive_summary(archive: &ArchivePreview) -> String {
    let total_size = glib::format_size_full(archive.total_bytes, glib::FormatSizeFlags::IEC_UNITS);
    let mut summary = format!(
        "{} 归档 · {} 个条目 · 未压缩 {total_size}",
        archive.format, archive.total_entries
    );
    if archive.encrypted {
        summary.push_str(" · 包含加密条目");
    }
    if archive.truncated {
        summary.push_str(&format!(" · 仅显示前 {} 项", archive.entries.len()));
    }
    summary
}

fn archive_listing_filtered(archive: &ArchivePreview, query: &str) -> (String, usize) {
    if archive.entries.is_empty() {
        return ("（归档为空）".to_owned(), 0);
    }
    let needle = query.trim().to_lowercase();
    let mut lines = Vec::with_capacity(archive.entries.len() + 2);
    let mut matched = 0usize;
    for entry in &archive.entries {
        if !needle.is_empty() && !entry.name.to_lowercase().contains(&needle) {
            continue;
        }
        matched += 1;
        let (badge, size) = match entry.kind {
            ArchiveEntryKind::Directory => ("目录", "—".to_owned()),
            ArchiveEntryKind::Regular => (
                "文件",
                glib::format_size_full(entry.bytes, glib::FormatSizeFlags::IEC_UNITS).to_string(),
            ),
            ArchiveEntryKind::Symlink => ("链接", "—".to_owned()),
            ArchiveEntryKind::Other => ("其他", "—".to_owned()),
        };
        lines.push(format!("[{badge}]  {size:>10}  {}", entry.name));
    }
    if matched == 0 {
        return (format!("（未找到匹配“{query}”的归档条目）"), 0);
    }
    if archive.truncated && needle.is_empty() {
        lines.push(format!(
            "\n… 其余 {} 个条目已省略（只读预览上限 {} 项）",
            archive.total_entries.saturating_sub(archive.entries.len()),
            jwm_file_core::ARCHIVE_PREVIEW_LIMIT
        ));
    }
    (lines.join("\n"), matched)
}

fn find_text_matches(text: &str, query: &str) -> Vec<(i32, i32)> {
    let needle: Vec<char> = query.to_lowercase().chars().collect();
    if needle.is_empty() {
        return Vec::new();
    }
    let mut folded: Vec<(char, i32)> = Vec::with_capacity(text.len());
    for (index, ch) in text.chars().enumerate() {
        let offset = index as i32;
        for lower in ch.to_lowercase() {
            folded.push((lower, offset));
        }
    }
    if folded.len() < needle.len() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    let mut i = 0;
    while i + needle.len() <= folded.len() {
        if needle
            .iter()
            .enumerate()
            .all(|(j, &want)| folded[i + j].0 == want)
        {
            let start = folded[i].1;
            let end = folded[i + needle.len() - 1].1 + 1;
            matches.push((start, end));
            i += needle.len();
        } else {
            i += 1;
        }
    }
    matches
}

fn rotate_rgba(width: u32, height: u32, src: &[u8], turns: u8) -> (u32, u32, Vec<u8>) {
    let turns = turns % 4;
    let w = width as usize;
    let h = height as usize;
    if turns == 0 || src.len() != w.saturating_mul(h).saturating_mul(4) {
        return (width, height, src.to_vec());
    }
    let (out_w, out_h) = if turns % 2 == 1 { (h, w) } else { (w, h) };
    let mut dst = vec![0u8; src.len()];
    for y in 0..h {
        for x in 0..w {
            let (nx, ny) = match turns {
                1 => (h - 1 - y, x),
                2 => (w - 1 - x, h - 1 - y),
                _ => (y, w - 1 - x),
            };
            let s = (y * w + x) * 4;
            let d = (ny * out_w + nx) * 4;
            dst[d..d + 4].copy_from_slice(&src[s..s + 4]);
        }
    }
    (out_w as u32, out_h as u32, dst)
}

fn wave_summary(wave: &WavePreview) -> String {
    format!(
        "WAV · {:.2} 秒 · {} Hz · {} 声道 · {} 位 PCM",
        wave.frames as f64 / f64::from(wave.sample_rate),
        wave.sample_rate,
        wave.channels,
        wave.bits_per_sample
    )
}

fn wave_peaks(wave: &WavePreview) -> String {
    const LEVELS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    wave.peaks
        .iter()
        .map(|peak| {
            if *peak == 0 {
                '·'
            } else {
                LEVELS[(usize::from(*peak) - 1) / 4096]
            }
        })
        .collect()
}

struct PreviewBody {
    source: TextPreview,
    rendered: Option<String>,
    markdown: bool,
}

impl PreviewBody {
    fn from_text(source: TextPreview, name: &Path) -> Self {
        let markdown = name.extension().is_some_and(|ext| {
            ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown")
        });
        let rendered = markdown
            .then(|| jwm_markdown::pango_markup(&source.text, jwm_file_core::TEXT_PREVIEW_LIMIT))
            .flatten()
            .filter(|markup| gtk::pango::parse_markup(markup, '\0').is_ok());
        Self {
            source,
            rendered,
            markdown,
        }
    }

    fn label(&self, raw: bool) -> &'static str {
        match (
            self.markdown,
            self.rendered.is_some(),
            raw,
            self.source.truncated,
        ) {
            (_, _, _, true) => "大文件，仅显示开头（最多 128 KiB）。",
            (true, true, false, false) => "Markdown 预览",
            (true, true, true, false) => "Markdown 源码",
            (true, false, _, false) => "无法渲染 Markdown，显示源码。",
            (false, _, _, false) => "纯文本预览",
        }
    }
}

#[derive(Default)]
struct Generation {
    latest: Cell<u64>,
    requested: Cell<Option<u64>>,
}

impl Generation {
    fn next(&self) -> u64 {
        let next = self
            .latest
            .get()
            .checked_add(1)
            .expect("preview generation exhausted");
        self.latest.set(next);
        self.requested.set(Some(next));
        next
    }

    fn accepts(&self, id: u64) -> bool {
        self.requested.get() == Some(id)
    }

    fn clear(&self) {
        self.requested.set(None);
    }
}

#[derive(Clone)]
struct StoredRaster {
    width: u32,
    height: u32,
    source_width: u32,
    source_height: u32,
    bytes: glib::Bytes,
}

#[derive(Clone)]
struct PreviewFind {
    revealer: glib::WeakRef<gtk::Revealer>,
    entry: glib::WeakRef<gtk::SearchEntry>,
    count: glib::WeakRef<gtk::Label>,
    matches: Rc<RefCell<Vec<(i32, i32)>>>,
    current: Rc<Cell<Option<usize>>>,
}

impl PreviewFind {
    fn reset(&self) {
        self.matches.borrow_mut().clear();
        self.current.set(None);
        if let Some(entry) = self.entry.upgrade()
            && !entry.text().is_empty()
        {
            entry.set_text("");
        }
        if let Some(count) = self.count.upgrade() {
            count.set_text("");
        }
        if let Some(revealer) = self.revealer.upgrade() {
            revealer.set_reveal_child(false);
        }
    }

    fn is_open(&self) -> bool {
        self.revealer
            .upgrade()
            .is_some_and(|revealer| revealer.reveals_child())
    }

    fn has_focus(&self) -> bool {
        self.entry.upgrade().is_some_and(|entry| entry.has_focus())
    }

    fn open(&self) {
        if let Some(revealer) = self.revealer.upgrade() {
            revealer.set_reveal_child(true);
        }
        if let Some(entry) = self.entry.upgrade() {
            entry.grab_focus();
            entry.select_region(0, -1);
        }
    }

    fn run(&self, text: &gtk::TextView, query: &str) {
        let buffer = text.buffer();
        let all = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
        let found = find_text_matches(all.as_str(), query);
        let total = found.len();
        *self.matches.borrow_mut() = found;
        if query.is_empty() {
            self.current.set(None);
            if let Some(count) = self.count.upgrade() {
                count.set_text("");
            }
            return;
        }
        if total == 0 {
            self.current.set(None);
            if let Some(count) = self.count.upgrade() {
                count.set_text("无匹配");
            }
            return;
        }
        self.current.set(Some(0));
        self.select_current(text);
    }

    fn step(&self, text: &gtk::TextView, forward: bool) {
        let total = self.matches.borrow().len();
        if total == 0 {
            return;
        }
        let next = match self.current.get() {
            Some(idx) if forward => (idx + 1) % total,
            Some(idx) => (idx + total - 1) % total,
            None => 0,
        };
        self.current.set(Some(next));
        self.select_current(text);
    }

    fn select_current(&self, text: &gtk::TextView) {
        let matches = self.matches.borrow();
        let Some(index) = self.current.get().filter(|&i| i < matches.len()) else {
            return;
        };
        let (start, end) = matches[index];
        let buffer = text.buffer();
        let mut s = buffer.iter_at_offset(start);
        let e = buffer.iter_at_offset(end);
        buffer.select_range(&s, &e);
        text.scroll_to_iter(&mut s, 0.15, false, 0.0, 0.5);
        if let Some(count) = self.count.upgrade() {
            count.set_text(&format!("{}/{}", index + 1, matches.len()));
        }
    }
}

#[derive(Clone)]
struct View {
    window_cookie: u64,
    window: glib::WeakRef<gtk::Window>,
    heading: glib::WeakRef<gtk::Label>,
    meta: glib::WeakRef<gtk::Label>,
    previous: glib::WeakRef<gtk::Button>,
    next: glib::WeakRef<gtk::Button>,
    extract: glib::WeakRef<gtk::Button>,
    open_selection: glib::WeakRef<gtk::Button>,
    open_viewer: glib::WeakRef<gtk::Button>,
    copy_text: glib::WeakRef<gtk::Button>,
    wrap_toggle: glib::WeakRef<gtk::ToggleButton>,
    find_toggle: glib::WeakRef<gtk::Button>,
    find: PreviewFind,
    archive_filter_bar: glib::WeakRef<gtk::Box>,
    archive_filter: glib::WeakRef<gtk::SearchEntry>,
    archive: Rc<RefCell<Option<ArchivePreview>>>,
    notice: glib::WeakRef<gtk::Label>,
    text: glib::WeakRef<gtk::TextView>,
    text_scroll: glib::WeakRef<gtk::ScrolledWindow>,
    image: ImageView,
    source_toggle: glib::WeakRef<gtk::ToggleButton>,
    body: Rc<RefCell<Option<PreviewBody>>>,
}

#[derive(Clone)]
struct ImageView {
    viewport: glib::WeakRef<gtk::DrawingArea>,
    stack: glib::WeakRef<gtk::Stack>,
    fit: glib::WeakRef<gtk::Picture>,
    original: glib::WeakRef<gtk::Picture>,
    scroll: glib::WeakRef<gtk::ScrolledWindow>,
    size_button: glib::WeakRef<gtk::ToggleButton>,
    rotate_box: glib::WeakRef<gtk::Box>,
    rotation: Rc<Cell<u8>>,
    fit_raster: Rc<RefCell<Option<StoredRaster>>>,
    original_raster: Rc<RefCell<Option<StoredRaster>>>,
}

impl ImageView {
    fn clear(&self) {
        self.rotation.set(0);
        self.fit_raster.take();
        self.original_raster.take();
        if let Some(rotate_box) = self.rotate_box.upgrade() {
            rotate_box.set_visible(false);
        }
        if let Some(button) = self.size_button.upgrade() {
            button.set_visible(false);
            button.set_active(false);
        }
        if let Some(stack) = self.stack.upgrade() {
            stack.set_visible(false);
            stack.set_visible_child_name("fit");
        }
        if let Some(scroll) = self.scroll.upgrade() {
            for axis in [scroll.hadjustment(), scroll.vadjustment()] {
                axis.set_value(axis.lower());
            }
        }
        if let Some(original) = self.original.upgrade() {
            original.set_size_request(-1, -1);
        }
        for picture in [&self.fit, &self.original]
            .into_iter()
            .filter_map(glib::WeakRef::upgrade)
        {
            picture.set_paintable(None::<&gtk::gdk::Paintable>);
            picture.set_alternative_text(None);
        }
    }

    fn texture_for(raster: &StoredRaster, turns: u8) -> gtk::gdk::MemoryTexture {
        let turns = turns % 4;
        if turns == 0 {
            return gtk::gdk::MemoryTexture::new(
                raster.width as i32,
                raster.height as i32,
                gtk::gdk::MemoryFormat::R8g8b8a8,
                &raster.bytes,
                raster.width as usize * 4,
            );
        }
        let (w, h, rotated) =
            rotate_rgba(raster.width, raster.height, raster.bytes.as_ref(), turns);
        let bytes = glib::Bytes::from_owned(rotated);
        gtk::gdk::MemoryTexture::new(
            w as i32,
            h as i32,
            gtk::gdk::MemoryFormat::R8g8b8a8,
            &bytes,
            w as usize * 4,
        )
    }

    fn apply_rotation(&self) {
        let turns = self.rotation.get() % 4;
        if let Some(raster) = self.fit_raster.borrow().as_ref()
            && let Some(fit) = self.fit.upgrade()
        {
            let texture = Self::texture_for(raster, turns);
            fit.set_paintable(Some(&texture));
        }
        if let Some(raster) = self.original_raster.borrow().as_ref()
            && let Some(original) = self.original.upgrade()
        {
            let (sw, sh) = if turns % 2 == 1 {
                (raster.source_height as i32, raster.source_width as i32)
            } else {
                (raster.source_width as i32, raster.source_height as i32)
            };
            original.set_size_request(sw, sh);
            let texture = Self::texture_for(raster, turns);
            original.set_paintable(Some(&texture));
        }
    }

    fn rotate(&self, delta: u8) {
        self.rotation
            .set((self.rotation.get().wrapping_add(delta)) % 4);
        self.apply_rotation();
    }

    fn fit_size(&self) -> Option<PreviewSize> {
        let area = self.viewport.upgrade()?;
        let scale = area.scale_factor() as u32;
        // Round up to small physical-pixel buckets to avoid decoding each resize step.
        let bucket = |logical: i32| {
            (logical.max(0) as u32)
                .saturating_mul(scale)
                .min(8192)
                .next_multiple_of(64)
        };
        let (width, height) = (bucket(area.width()), bucket(area.height()));
        (width > 0 && height > 0).then_some(PreviewSize::Fit { width, height })
    }

    fn show(
        &self,
        raster: &images::Raster,
        texture: &gtk::gdk::MemoryTexture,
        description: &str,
        original_request: bool,
    ) {
        let stored = StoredRaster {
            width: raster.width,
            height: raster.height,
            source_width: raster.source_width,
            source_height: raster.source_height,
            bytes: raster.bytes.clone(),
        };
        let full = (raster.width, raster.height) == (raster.source_width, raster.source_height);
        let turns = self.rotation.get() % 4;
        if full {
            self.original_raster.replace(Some(stored.clone()));
        }
        if !original_request {
            self.fit_raster.replace(Some(stored));
        }
        if turns != 0 {
            self.apply_rotation();
            if let Some(original) = self.original.upgrade() {
                original.set_alternative_text(Some(description));
            }
            if !original_request && let Some(fit) = self.fit.upgrade() {
                fit.set_alternative_text(Some(description));
            }
        } else {
            if let Some(original) = self.original.upgrade() {
                original.set_size_request(raster.source_width as i32, raster.source_height as i32);
                if full {
                    original.set_paintable(Some(texture));
                    original.set_alternative_text(Some(description));
                }
            }
            if !original_request && let Some(fit) = self.fit.upgrade() {
                fit.set_paintable(Some(texture));
                fit.set_alternative_text(Some(description));
            }
        }
        if let Some(stack) = self.stack.upgrade() {
            stack.set_visible(true);
            if original_request {
                stack.set_visible_child_name("original");
            }
        }
        if let Some(button) = self.size_button.upgrade() {
            button.set_visible(true);
        }
        if let Some(rotate_box) = self.rotate_box.upgrade() {
            rotate_box.set_visible(true);
        }
    }
}

impl View {
    fn paint_body(&self, show_source: bool) {
        let body = self.body.borrow();
        let (Some(body), Some(notice), Some(text)) =
            (body.as_ref(), self.notice.upgrade(), self.text.upgrade())
        else {
            return;
        };
        let markup = body.rendered.as_deref().filter(|_| !show_source);
        let buffer = text.buffer();
        text.set_monospace(markup.is_none());
        notice.set_text(body.label(show_source));
        if let Some(markup) = markup {
            buffer.set_text("");
            buffer.insert_markup(&mut buffer.start_iter(), markup);
        } else {
            buffer.set_text(&body.source.text);
        }
        if self.find.is_open()
            && let Some(entry) = self.find.entry.upgrade()
        {
            self.find.run(&text, entry.text().as_str());
        }
    }

    fn paint_archive(&self, query: &str) {
        let archive = self.archive.borrow();
        let (Some(archive), Some(notice), Some(text)) =
            (archive.as_ref(), self.notice.upgrade(), self.text.upgrade())
        else {
            return;
        };
        let (listing, matched) = archive_listing_filtered(archive, query);
        text.set_monospace(true);
        text.buffer().set_text(&listing);
        if query.trim().is_empty() {
            notice.set_text(&archive_summary(archive));
        } else {
            notice.set_text(&format!(
                "{} 归档 · 筛选显示 {matched} / {} 项",
                archive.format,
                archive.entries.len()
            ));
        }
    }
}

#[derive(Default)]
struct PreviewState {
    generation: Generation,
    browser: Weak<RefCell<Browser>>,
    owner: glib::WeakRef<gtk::ApplicationWindow>,
    selection: glib::WeakRef<gtk::MultiSelection>,
    primary_views: glib::WeakRef<gtk::Stack>,
    cursor: RefCell<Option<PreviewCursor>>,
    current: RefCell<Option<View>>,
    running: RefCell<Option<Cancellation>>,
    running_path: RefCell<Option<PathBuf>>,
    running_done: RefCell<Option<Completion>>,
    pending: RefCell<Option<Request>>,
    shown: Cell<Option<Shown>>,
    cache: RefCell<Arc<Mutex<images::Cache>>>,
    prefetch: RefCell<Option<Arc<images::Prefetch>>>,
    reverse: Cell<bool>,
    layout_queued: Cell<bool>,
    paint_trace: RefCell<Option<PaintTrace>>,
    active_trace: Cell<Option<Trace>>,
    viewer_handoff: RefCell<Option<ViewerHandoff>>,
}

struct ViewerHandoff {
    path: PathBuf,
    cancel: Cancellation,
    done: Completion,
}

fn prepare_viewer_collection(
    targets: Vec<Target>,
    index: usize,
    expected: PreviewVersion,
    actual: bool,
    cancel: &Cancellation,
) -> Result<(Vec<PathBuf>, ImageCollection), PreviewError> {
    let (mut paths, mut versions) = (
        Vec::with_capacity(targets.len()),
        Vec::with_capacity(targets.len()),
    );
    for target in targets {
        let source = target.parent.open_preview_source(
            &target.path,
            &target.name,
            target.identity,
            cancel,
        )?;
        let version = source.version();
        if index == paths.len() && version != expected {
            return Err(PreviewError::Changed);
        }
        paths.push(target.path.join(target.name));
        versions.push(version);
    }
    Ok((
        paths,
        ImageCollection {
            index,
            actual,
            versions,
        },
    ))
}

fn launch_viewer(paths: &[PathBuf], collection: &ImageCollection) -> Result<(), glib::Error> {
    use std::ffi::OsStr;

    let hint = format!("{CLI_PREFIX}{}", collection.encode());
    let mut args = vec![
        OsStr::new("jwm-image-viewer"),
        OsStr::new(&hint),
        OsStr::new("--"),
    ];
    args.extend(paths.iter().map(|path| path.as_os_str()));
    gio::Subprocess::newv(&args, gio::SubprocessFlags::NONE).map(|_| ())
}

impl PreviewState {
    fn paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        if let Some(cursor) = self.cursor.borrow().as_ref() {
            paths.push(cursor.target.path.clone());
        }
        if let Some(pending) = self.pending.borrow().as_ref() {
            paths.push(pending.target.path.clone());
        }
        if let Some(path) = self.running_path.borrow().as_ref() {
            paths.push(path.clone());
        }
        if let Some(prefetch) = self.prefetch.borrow().as_ref() {
            paths.push(prefetch.path().to_owned());
        }
        if let Some(job) = self.viewer_handoff.borrow().as_ref() {
            paths.push(job.path.clone());
        }
        paths
    }

    fn cancel_window(&self, window: &gtk::Window) {
        let same = self
            .current
            .borrow()
            .as_ref()
            .and_then(|view| view.window.upgrade())
            .as_ref()
            == Some(window);
        if same {
            self.reset();
        }
    }

    fn reset(&self) {
        record(Event::Reset, || {
            [self.generation.requested.get().unwrap_or(0)]
        });
        if let Some(trace) = self.active_trace.take() {
            trace.mark("closed");
        }
        self.paint_trace.take();
        self.current.take();
        self.cursor.take();
        self.generation.clear();
        self.pending.take();
        self.shown.set(None);
        self.cache.replace(Arc::default());
        if let Some(job) = self.prefetch.borrow().as_ref() {
            job.cancel();
        }
        if let Some(cancel) = self.running.borrow().as_ref() {
            cancel.cancel();
        }
        self.cancel_viewer_handoff();
    }

    fn cancel_viewer_handoff(&self) {
        if let Some(job) = self.viewer_handoff.borrow().as_ref() {
            job.cancel.cancel();
        }
    }

    fn open_viewer(self: &Rc<Self>) {
        if self.viewer_handoff.borrow().is_some() {
            return;
        }
        let (Some(view), Some(shown), Some(browser), Some(selection)) = (
            self.current.borrow().clone(),
            self.shown.get(),
            self.browser.upgrade(),
            self.selection.upgrade(),
        ) else {
            return;
        };
        let (path, targets, index) = {
            let current = self.cursor.borrow();
            let Some(cursor) = current.as_ref() else {
                return;
            };
            let browser = browser.borrow();
            if !committed(&selection, &browser)
                || !cursor.in_browser(&browser)
                || crate::device_release::is_preparing(&cursor.target.path)
            {
                return;
            }
            let (targets, index) = cursor.collection.as_ref().map_or_else(
                || (vec![cursor.target.clone()], 0),
                |collection| {
                    (
                        collection
                            .entries
                            .iter()
                            .map(|(_, target)| target.clone())
                            .collect(),
                        collection.current,
                    )
                },
            );
            (cursor.target.path.clone(), targets, index)
        };
        let actual = view
            .image
            .size_button
            .upgrade()
            .is_some_and(|button| button.is_active());
        let cancel = Cancellation::default();
        let done = Completion::default();
        let (send, receive) = oneshot::channel();
        let (worker_cancel, worker_done) = (cancel.clone(), done.clone());
        if let Err(error) = thread::Builder::new()
            .name("jwm-files-viewer-handoff".into())
            .spawn(move || {
                let result = prepare_viewer_collection(
                    targets,
                    index,
                    shown.version,
                    actual,
                    &worker_cancel,
                );
                worker_done.finish();
                let _ = send.send(result);
            })
        {
            if let Some(notice) = view.notice.upgrade() {
                notice.set_text(&format!("无法检查图片集合：{error}"));
            }
            return;
        }
        self.viewer_handoff.replace(Some(ViewerHandoff {
            path,
            cancel: cancel.clone(),
            done,
        }));
        if let Some(button) = view.open_viewer.upgrade() {
            button.set_sensitive(false);
        }
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = receive.await;
            let Some(state) = weak.upgrade() else { return };
            state.viewer_handoff.take();
            if let Some(button) = state
                .current
                .borrow()
                .as_ref()
                .and_then(|view| view.open_viewer.upgrade())
            {
                button.set_sensitive(true);
            }
            let (Some(browser), Some(selection)) =
                (state.browser.upgrade(), state.selection.upgrade())
            else {
                return;
            };
            if cancel.check().is_err()
                || !state.cursor.borrow().as_ref().is_some_and(|cursor| {
                    let browser = browser.borrow();
                    cursor.in_browser(&browser) && committed(&selection, &browser)
                })
            {
                return;
            }
            let result = result
                .map_err(|error| error.to_string())
                .and_then(|checked| checked.map_err(|error| error.to_string()))
                .and_then(|(paths, collection)| {
                    launch_viewer(&paths, &collection).map_err(|error| error.to_string())
                });
            match result {
                Ok(()) => {
                    if let Some(window) = view.window.upgrade() {
                        window.close();
                    }
                }
                Err(error) => {
                    if let Some(notice) = view.notice.upgrade() {
                        notice.set_text(&format!("无法在图片查看器中打开：{error}"));
                    }
                }
            }
        });
    }

    fn step(self: &Rc<Self>, forward: bool) -> Option<()> {
        let (state, parent, selection) = (
            self.browser.upgrade()?,
            self.owner.upgrade()?,
            self.selection.upgrade()?,
        );
        let cursor = {
            let browser = state.borrow();
            if !committed(&selection, &browser) {
                return None;
            }
            self.cursor.borrow().as_ref()?.step(&browser, forward)?
        };
        if let Ok(row) = u32::try_from(cursor.position) {
            if cursor.collection.is_none() {
                selection.set_selected(row);
            }
            if (cursor.collection.is_some() || selection.selected() == row)
                && committed(&selection, &state.borrow())
            {
                self.scroll_primary_to(&selection, row);
            }
        }
        self.reverse.set(!forward);
        let cause = if forward {
            RequestCause::Next
        } else {
            RequestCause::Previous
        };
        self.show(&parent, cursor, cause);
        Some(())
    }

    fn scroll_primary_to(&self, selection: &gtk::MultiSelection, row: u32) {
        let Some(view) = self
            .primary_views
            .upgrade()
            .and_then(|stack| crate::primary_list::active_view(&stack))
            .filter(|view| view.is_mapped())
        else {
            return;
        };
        let model = view
            .downcast_ref::<gtk::ListView>()
            .and_then(gtk::ListView::model)
            .or_else(|| {
                view.downcast_ref::<gtk::GridView>()
                    .and_then(gtk::GridView::model)
            });
        if model.as_ref() == Some(selection.upcast_ref::<gtk::SelectionModel>()) {
            // Do not move GTK focus to a row behind the still-open popup.
            let _ = view.activate_action("list.scroll-to-item", Some(&row.to_variant()));
        }
    }

    fn show(
        self: &Rc<Self>,
        parent: &gtk::ApplicationWindow,
        cursor: PreviewCursor,
        cause: RequestCause,
    ) {
        self.cancel_viewer_handoff();
        let target = cursor.target.clone();
        let multiple = cursor.collection.is_some();
        let neighbors = self.browser.upgrade().map(|state| {
            let browser = state.borrow();
            (
                cursor.step(&browser, false).is_some(),
                cursor.step(&browser, true).is_some(),
            )
        });
        self.cursor.replace(Some(cursor));
        let view = self.current.borrow().clone();
        let (view, window) = match view.and_then(|view| {
            let window = view.window.upgrade()?;
            window.is_visible().then_some((view, window))
        }) {
            Some(current) => current,
            None => self.build_view(parent),
        };
        let (has_previous, has_next) = neighbors.unwrap_or_default();
        if let Some(previous) = view.previous.upgrade() {
            previous.set_sensitive(has_previous);
        }
        if let Some(next) = view.next.upgrade() {
            next.set_sensitive(has_next);
        }
        if let Some(button) = view.open_selection.upgrade() {
            button.set_visible(!multiple);
        }
        if let Some(button) = view.open_viewer.upgrade() {
            button.set_visible(false);
        }
        self.shown.set(None);
        let source = jwm_file_core::display_native_name(target.path.join(&target.name).as_os_str());
        if let Some(heading) = view.heading.upgrade() {
            heading.set_text(&source);
            heading.set_tooltip_text(Some(&format!(
                "{source}\nCtrl+Page Up / Ctrl+Page Down 或 ← / →：上一个 / 下一个文件"
            )));
        }
        if let Some(meta) = view.meta.upgrade() {
            let meta_text = format_target_meta(target.bytes, target.modified);
            meta.set_text(&meta_text);
            meta.set_visible(!meta_text.is_empty());
        }
        view.body.take();
        view.archive.take();
        view.find.reset();
        if let Some(filter_bar) = view.archive_filter_bar.upgrade() {
            filter_bar.set_visible(false);
        }
        if let Some(filter) = view.archive_filter.upgrade()
            && !filter.text().is_empty()
        {
            filter.set_text("");
        }
        if let Some(toggle) = view.source_toggle.upgrade() {
            toggle.set_visible(false);
            toggle.set_active(false);
        }
        if let Some(extract) = view.extract.upgrade() {
            extract.set_visible(false);
        }
        if let Some(copy_text) = view.copy_text.upgrade() {
            copy_text.set_visible(false);
        }
        if let Some(wrap_toggle) = view.wrap_toggle.upgrade() {
            wrap_toggle.set_visible(false);
        }
        if let Some(find_toggle) = view.find_toggle.upgrade() {
            find_toggle.set_visible(false);
        }
        if let Some(notice) = view.notice.upgrade() {
            notice.set_text("正在读取预览…");
        }
        view.image.clear();
        if let Some(scroll) = view.text_scroll.upgrade() {
            scroll.set_visible(true);
        }
        if let Some(text) = view.text.upgrade() {
            text.buffer().set_text("");
        }
        record(Event::Present, || {
            [
                view.window_cookie,
                self.generation.requested.get().unwrap_or(0),
            ]
        });
        window.present();
        self.request(false, None, cause);
    }

    fn request(
        self: &Rc<Self>,
        original: bool,
        expected: Option<PreviewVersion>,
        cause: RequestCause,
    ) {
        let Some(target) = self.cursor.borrow().as_ref().map(|c| c.target.clone()) else {
            return;
        };
        let trace = Trace::new(self.generation.next());
        record(Event::Requested, || {
            [
                trace.id,
                original.into(),
                target.identity.device,
                target.identity.inode,
            ]
        });
        record(Event::RequestCause, || {
            [
                trace.id,
                self.active_trace.get().map_or(0, |prior| prior.id),
                cause as u64,
            ]
        });
        self.active_trace.set(Some(trace));
        self.paint_trace.take();
        trace.fields(
            "queued",
            format_args!("mode={}", if original { "original" } else { "fit" }),
        );
        if let Some(cancel) = self.running.borrow().as_ref() {
            cancel.cancel();
            trace.mark("cancel_previous");
        }
        if let Some(job) = self.prefetch.borrow().as_ref()
            && !job.matches(&target)
        {
            job.cancel();
        }
        self.pending.replace(Some(Request {
            trace,
            target,
            original,
            expected,
        }));
        self.start_pending();
    }

    fn viewport_changed(self: &Rc<Self>) {
        if self.layout_queued.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            let Some(state) = weak.upgrade() else { return };
            state.layout_queued.set(false);
            if state.pending.borrow().is_some() {
                state.start_pending();
                return;
            }
            if state.running.borrow().is_some() {
                return;
            }
            let Some(shown) = state.shown.get() else {
                return;
            };
            let Some(view) = state.current.borrow().clone() else {
                return;
            };
            if !view
                .image
                .size_button
                .upgrade()
                .is_some_and(|b| b.is_active())
                && let Some(PreviewSize::Fit { width, height }) = view.image.fit_size()
                && shown.needs_more_pixels(width, height)
            {
                state.request(false, Some(shown.version), RequestCause::ViewportUpgrade);
            }
        });
    }

    fn change_size(self: &Rc<Self>, button: &gtk::ToggleButton) {
        let Some(shown) = self.shown.get() else {
            return;
        };
        let Some(view) = self.current.borrow().clone() else {
            return;
        };
        let Some(stack) = view.image.stack.upgrade() else {
            return;
        };
        if !button.is_active() {
            stack.set_visible_child_name("fit");
            // Reject an original completion that races the second toggle.
            if self.running.borrow().is_some() || self.pending.borrow().is_some() {
                self.request(false, Some(shown.version), RequestCause::SizeToggle);
            } else {
                self.viewport_changed();
            }
        } else if view
            .image
            .original
            .upgrade()
            .and_then(|p| p.paintable())
            .is_some()
        {
            stack.set_visible_child_name("original");
        } else {
            self.request(true, Some(shown.version), RequestCause::SizeToggle);
        }
    }

    fn read_ahead(&self, trace: Trace) {
        if std::env::var_os("JWM_FILE_PREVIEW_PREFETCH").as_deref()
            == Some(std::ffi::OsStr::new("0"))
        {
            return;
        }
        let (Some(browser), Some(selection)) = (self.browser.upgrade(), self.selection.upgrade())
        else {
            return;
        };
        let browser = browser.borrow();
        if !committed(&selection, &browser) {
            return;
        }
        let next = self
            .cursor
            .borrow()
            .as_ref()
            .and_then(|c| c.step(&browser, !self.reverse.get()));
        let Some(cursor) = next else { return };
        if images::format(Path::new(&cursor.target.name)).is_none() {
            return;
        }
        let mut slot = self.prefetch.borrow_mut();
        if slot
            .as_ref()
            .is_some_and(|p| p.matches(&cursor.target) || !p.finished())
        {
            return;
        }
        *slot = images::Prefetch::start(cursor.target, trace);
    }

    fn start_pending(self: &Rc<Self>) {
        if self.running.borrow().is_some() {
            return;
        }
        let size = {
            let pending = self.pending.borrow();
            let Some(request) = pending.as_ref() else {
                return;
            };
            if request.original || images::format(Path::new(&request.target.name)).is_none() {
                PreviewSize::Original
            } else {
                // First open waits for the real content allocation, including scale factor.
                let Some(size) = self
                    .current
                    .borrow()
                    .as_ref()
                    .and_then(|v| v.image.fit_size())
                else {
                    return;
                };
                size
            }
        };
        let Request {
            trace,
            target,
            original: _,
            expected,
        } = self.pending.take().expect("queued preview");
        let cancel = Cancellation::default();
        let worker_cancel = cancel.clone();
        let cache = self.cache.borrow().clone();
        let prefetch = self
            .prefetch
            .borrow()
            .as_ref()
            .filter(|p| p.matches(&target))
            .cloned();
        let (send, receive) = oneshot::channel();
        let completion = Completion::default();
        let done = completion.clone();
        let running_path = target.path.clone();
        if let Err(error) = thread::Builder::new()
            .name("jwm-files-preview".into())
            .spawn(move || {
                record(Event::WorkerStart, || [trace.id]);
                trace.mark("worker_start");
                let path = Path::new(&target.name);
                let result = if let Some(format) = images::format(path) {
                    images::Load {
                        target: &target,
                        size,
                        expected,
                        cancel: &worker_cancel,
                        cache: &cache,
                        prefetch: prefetch.as_deref(),
                        trace,
                    }
                    .run(format)
                    .map(|image| PreviewPayload::Image(image, format))
                } else if path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("wav"))
                {
                    target
                        .parent
                        .read_wave_preview(
                            &target.path,
                            &target.name,
                            target.identity,
                            &worker_cancel,
                        )
                        .map(PreviewPayload::Wave)
                } else if archive_output_name(&target.name).is_some() {
                    read_archive_preview(
                        &target.parent,
                        &target.path,
                        &target.name,
                        target.identity,
                        &worker_cancel,
                    )
                    .map(PreviewPayload::Archive)
                    .map_err(|error| {
                        if error.kind() == std::io::ErrorKind::Interrupted {
                            PreviewError::Cancelled
                        } else {
                            PreviewError::Io(error)
                        }
                    })
                } else {
                    target
                        .parent
                        .read_text_preview(
                            &target.path,
                            &target.name,
                            target.identity,
                            &worker_cancel,
                        )
                        .map(|source| PreviewPayload::Text(PreviewBody::from_text(source, path)))
                };
                let (status, code) = match &result {
                    Ok(_) => ("ok", 0),
                    Err(PreviewError::Cancelled) => ("cancelled", 1),
                    Err(_) => ("error", 2),
                };
                record(Event::WorkerEnd, || [trace.id, code]);
                trace.fields("worker_end", format_args!("status={status}"));
                drop(target);
                drop(prefetch);
                done.finish();
                let _ = send.send(result);
            })
        {
            self.finish(trace, size, Err(PreviewError::Io(error)));
            return;
        }
        self.running.replace(Some(cancel));
        self.running_path.replace(Some(running_path));
        self.running_done.replace(Some(completion));
        let state = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let result = receive.await.unwrap_or_else(|_| {
                Err(PreviewError::Io(std::io::Error::other(
                    "preview worker exited",
                )))
            });
            state.running.take();
            state.running_path.take();
            state.running_done.take();
            state.finish(trace, size, result);
            state.start_pending();
        });
    }

    fn finish(
        self: &Rc<Self>,
        trace: Trace,
        size: PreviewSize,
        result: Result<PreviewPayload, PreviewError>,
    ) {
        let original = size == PreviewSize::Original;
        if !self.generation.accepts(trace.id) {
            record(Event::Stale, || {
                [trace.id, self.generation.requested.get().unwrap_or(0)]
            });
            trace.mark("stale");
            return;
        }
        record(Event::Accepted, || [trace.id]);
        trace.mark("main_received");
        let Some(view) = self.current.borrow().clone() else {
            return;
        };
        let Some(notice) = view.notice.upgrade() else {
            return;
        };
        match result {
            Ok(PreviewPayload::Text(result)) => {
                if let Some(toggle) = view.source_toggle.upgrade() {
                    toggle.set_visible(result.rendered.is_some());
                }
                if let Some(copy_text) = view.copy_text.upgrade() {
                    copy_text.set_visible(true);
                }
                if let Some(wrap_toggle) = view.wrap_toggle.upgrade() {
                    wrap_toggle.set_visible(true);
                }
                if let Some(find_toggle) = view.find_toggle.upgrade() {
                    find_toggle.set_visible(true);
                }
                if let Some(meta) = view.meta.upgrade() {
                    let line_count = result.source.text.lines().count();
                    let current = meta.text();
                    let updated = if current.is_empty() {
                        format!("{line_count} 行")
                    } else {
                        format!("{current} · {line_count} 行")
                    };
                    meta.set_text(&updated);
                    meta.set_visible(true);
                }
                view.body.replace(Some(result));
                view.paint_body(false);
            }
            Ok(PreviewPayload::Wave(wave)) => {
                notice.set_text(&wave_summary(&wave));
                if let Some(text) = view.text.upgrade() {
                    text.set_monospace(true);
                    text.buffer().set_text(&format!(
                        "峰值波形（从左到右）\n{}\n\n此预览不播放声音。",
                        wave_peaks(&wave)
                    ));
                }
            }
            Ok(PreviewPayload::Archive(archive)) => {
                if let Some(extract) = view.extract.upgrade() {
                    extract.set_visible(!archive.encrypted);
                }
                if let Some(copy_text) = view.copy_text.upgrade() {
                    copy_text.set_visible(true);
                }
                if let Some(filter_bar) = view.archive_filter_bar.upgrade() {
                    filter_bar.set_visible(!archive.entries.is_empty());
                }
                view.archive.replace(Some(archive));
                view.paint_archive("");
            }
            Ok(PreviewPayload::Image(loaded, format)) => {
                let image = loaded.accept(&self.cache.borrow(), trace);
                let name = match format {
                    PreviewFormat::Png => "PNG",
                    PreviewFormat::Jpeg => "JPEG",
                };
                let description = format!(
                    "{name} 图片 · {} × {}",
                    image.source_width, image.source_height
                );
                let texture_start = Instant::now();
                let texture = gtk::gdk::MemoryTexture::new(
                    image.width as i32,
                    image.height as i32,
                    gtk::gdk::MemoryFormat::R8g8b8a8,
                    &image.bytes,
                    image.width as usize * 4,
                );
                // MemoryTexture wraps CPU bytes. This is not a GPU upload or
                // a completion fence; Cairo has no GPU upload stage at all.
                trace.fields(
                    "texture_ready",
                    format_args!(
                        "construct_us={} rgba_bytes={}",
                        texture_start.elapsed().as_micros(),
                        image.bytes.len()
                    ),
                );
                if !original {
                    self.shown.set(Some(Shown {
                        version: image.version,
                        source_width: image.source_width,
                        source_height: image.source_height,
                        fit_width: image.width,
                        fit_height: image.height,
                    }));
                    if let Some(button) = view.open_viewer.upgrade() {
                        button.set_visible(true);
                    }
                }
                notice.set_text(&description);
                if let Some(scroll) = view.text_scroll.upgrade() {
                    scroll.set_visible(false);
                }
                let bind_start = Instant::now();
                view.image.show(&image, &texture, &description, original);
                record(Event::ImageBound, || {
                    [trace.id, image.width.into(), image.height.into()]
                });
                trace.fields(
                    "bound",
                    format_args!("bind_us={}", bind_start.elapsed().as_micros()),
                );
                self.observe_paint(&view, trace);
                if !original {
                    self.read_ahead(trace);
                    self.viewport_changed();
                }
            }
            Err(error) => {
                self.shown.set(None);
                self.cancel_viewer_handoff();
                if let Some(button) = view.open_viewer.upgrade() {
                    button.set_visible(false);
                }
                view.image.clear();
                let message = match error {
                    PreviewError::NotStaticPng => "不是有效的静态 PNG，无法预览。".into(),
                    PreviewError::NotJpeg => "不是受支持的 JPEG，无法预览。".into(),
                    PreviewError::NotPcmWave => {
                        "只支持 16 或 24 位单声道或双声道 PCM WAV 预览。".into()
                    }
                    PreviewError::WaveLimit => "WAV 文件超过快速预览的 8 MiB 限制。".into(),
                    PreviewError::ImageLimit => "图片超过快速预览的大小限制。".into(),
                    PreviewError::NotText | PreviewError::NotRegular => {
                        "此文件不支持纯文本预览。".into()
                    }
                    other => format!("无法预览：{other}"),
                };
                notice.set_text(&message);
                trace.mark("error");
            }
        }
    }

    fn observe_paint(self: &Rc<Self>, view: &View, trace: Trace) {
        self.paint_trace.take();
        if trace.start.is_none() {
            return;
        }
        let Some(clock) = view.window.upgrade().and_then(|w| w.frame_clock()) else {
            return;
        };
        let begin = Rc::new(Cell::new(None::<Instant>));
        let begin_frame = begin.clone();
        let before = clock.connect_before_paint(move |clock| {
            begin_frame.set(Some(Instant::now()));
            trace.fields(
                "before_paint",
                format_args!("frame={}", clock.frame_counter()),
            );
        });
        let weak = Rc::downgrade(self);
        let after = clock.connect_after_paint(move |clock| {
            let Some(state) = weak.upgrade() else { return };
            if state.generation.accepts(trace.id) {
                // Includes GTK frame updates/layout/paint, not physical present
                // or isolated GPU work. -1 means binding happened mid-frame.
                let frame_us = begin.get().map_or(-1, |t| t.elapsed().as_micros() as i64);
                trace.fields(
                    "after_paint",
                    format_args!("frame={} gtk_frame_us={frame_us}", clock.frame_counter()),
                );
            }
            state.paint_trace.take();
        });
        self.paint_trace.replace(Some(PaintTrace {
            clock,
            handlers: vec![before, after],
        }));
    }

    fn build_view(self: &Rc<Self>, parent: &gtk::ApplicationWindow) -> (View, gtk::Window) {
        let window = gtk::Window::builder()
            .title("JWM Files · Preview")
            .transient_for(parent)
            .destroy_with_parent(true)
            .default_width(720)
            .default_height(480)
            .build();
        crate::browser_chrome::style(&window);
        window.add_css_class("jwm-preview-window");
        window.set_application(parent.application().as_ref());
        let layout = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let header = gtk::Box::new(gtk::Orientation::Vertical, 6);
        header.add_css_class("jwm-preview-header");

        let title_row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let heading = gtk::Label::new(None);
        heading.add_css_class("heading");
        heading.set_xalign(0.0);
        heading.set_hexpand(true);
        heading.set_selectable(true);
        heading.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        title_row.append(&heading);
        let meta = gtk::Label::new(None);
        meta.add_css_class("dim-label");
        meta.add_css_class("jwm-numeric");
        meta.set_visible(false);
        title_row.append(&meta);
        header.append(&title_row);

        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let navigation = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        navigation.add_css_class("linked");
        let previous = gtk::Button::with_label("上一个文件");
        previous.set_widget_name("jwm-files-preview-previous");
        previous.set_tooltip_text(Some("上一个文件（Ctrl+Page Up / ←）"));
        let next = gtk::Button::with_label("下一个文件");
        next.set_widget_name("jwm-files-preview-next");
        next.set_tooltip_text(Some("下一个文件（Ctrl+Page Down / →）"));
        for (button, forward) in [(&previous, false), (&next, true)] {
            let preview = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(preview) = preview.upgrade() {
                    let _ = preview.step(forward);
                }
            });
            navigation.append(button);
        }
        bar.append(&navigation);

        let notice = gtk::Label::new(None);
        notice.add_css_class("jwm-preview-notice");
        notice.set_xalign(0.0);
        notice.set_hexpand(true);
        notice.set_ellipsize(gtk::pango::EllipsizeMode::End);
        bar.append(&notice);

        let source_toggle = gtk::ToggleButton::with_label("查看源码");
        source_toggle.set_visible(false);
        bar.append(&source_toggle);
        let wrap_toggle = gtk::ToggleButton::with_label("自动换行");
        wrap_toggle.set_widget_name("jwm-files-preview-wrap");
        wrap_toggle.set_active(true);
        wrap_toggle.set_tooltip_text(Some("切换文本自动换行"));
        wrap_toggle.set_visible(false);
        bar.append(&wrap_toggle);
        let find_toggle = gtk::Button::from_icon_name("edit-find-symbolic");
        find_toggle.set_widget_name("jwm-files-preview-find-toggle");
        find_toggle.set_tooltip_text(Some("在预览中查找（Ctrl+F）"));
        crate::browser_chrome::accessible_text(&find_toggle, "在预览中查找", Some("Ctrl+F"));
        find_toggle.set_visible(false);
        bar.append(&find_toggle);
        let copy_text = gtk::Button::from_icon_name("edit-copy-symbolic");
        copy_text.set_widget_name("jwm-files-preview-copy");
        copy_text.set_tooltip_text(Some("复制预览文本"));
        crate::browser_chrome::accessible_text(&copy_text, "复制预览文本", None);
        copy_text.set_visible(false);
        bar.append(&copy_text);

        let rotate_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        rotate_box.add_css_class("linked");
        rotate_box.set_visible(false);
        let rotate_left = gtk::Button::from_icon_name("object-rotate-left-symbolic");
        rotate_left.set_widget_name("jwm-files-preview-rotate-left");
        rotate_left.set_tooltip_text(Some("向左旋转 90°（仅预览，不修改文件）"));
        crate::browser_chrome::accessible_text(&rotate_left, "向左旋转", None);
        let rotate_right = gtk::Button::from_icon_name("object-rotate-right-symbolic");
        rotate_right.set_widget_name("jwm-files-preview-rotate-right");
        rotate_right.set_tooltip_text(Some("向右旋转 90°（仅预览，不修改文件）"));
        crate::browser_chrome::accessible_text(&rotate_right, "向右旋转", None);
        rotate_box.append(&rotate_left);
        rotate_box.append(&rotate_right);
        bar.append(&rotate_box);

        let image_size = gtk::ToggleButton::with_label("原始尺寸（100%）");
        image_size.set_tooltip_text(Some("按图像原始大小显示（GTK 逻辑像素）"));
        image_size.set_visible(false);
        bar.append(&image_size);
        let extract = gtk::Button::with_label("解压到当前文件夹");
        extract.set_widget_name("jwm-files-preview-extract");
        extract.add_css_class("suggested-action");
        extract.set_visible(false);
        {
            let owner = self.owner.clone();
            let weak_window = window.downgrade();
            extract.connect_clicked(move |_| {
                if let Some(window) = weak_window.upgrade() {
                    window.close();
                }
                if let Some(parent) = owner.upgrade() {
                    let _ = gtk::prelude::WidgetExt::activate_action(
                        &parent,
                        "win.extract-archive",
                        None,
                    );
                }
            });
        }
        bar.append(&extract);
        let open_button = gtk::Button::with_label("打开");
        open_button.set_widget_name("jwm-files-preview-open");
        open_button.set_tooltip_text(Some("用系统默认应用打开此文件"));
        {
            let owner = self.owner.clone();
            let weak_window = window.downgrade();
            open_button.connect_clicked(move |_| {
                if let Some(window) = weak_window.upgrade() {
                    window.close();
                }
                if let Some(parent) = owner.upgrade() {
                    let _ = gtk::prelude::WidgetExt::activate_action(
                        &parent,
                        "win.open-selection",
                        None,
                    );
                }
            });
        }
        bar.append(&open_button);
        let open_viewer = gtk::Button::with_label("在图片查看器中打开");
        open_viewer.set_widget_name("jwm-files-preview-open-viewer");
        open_viewer.set_visible(false);
        {
            let preview = Rc::downgrade(self);
            open_viewer.connect_clicked(move |_| {
                if let Some(preview) = preview.upgrade() {
                    preview.open_viewer();
                }
            });
        }
        bar.append(&open_viewer);
        header.append(&bar);
        layout.append(&header);

        let find_revealer = gtk::Revealer::new();
        find_revealer.set_widget_name("jwm-files-preview-find");
        find_revealer.set_transition_type(gtk::RevealerTransitionType::SlideDown);
        let find_bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        find_bar.add_css_class("jwm-preview-find-bar");
        let find_entry = gtk::SearchEntry::new();
        find_entry.set_widget_name("jwm-files-preview-find-entry");
        find_entry.set_placeholder_text(Some("在预览中查找…"));
        find_entry.set_hexpand(true);
        let find_count = gtk::Label::new(None);
        find_count.set_widget_name("jwm-files-preview-find-count");
        find_count.add_css_class("dim-label");
        find_count.add_css_class("jwm-numeric");
        let find_nav = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        find_nav.add_css_class("linked");
        let find_prev = gtk::Button::from_icon_name("go-up-symbolic");
        find_prev.set_tooltip_text(Some("上一个匹配（Shift+Enter）"));
        let find_next = gtk::Button::from_icon_name("go-down-symbolic");
        find_next.set_tooltip_text(Some("下一个匹配（Enter）"));
        find_nav.append(&find_prev);
        find_nav.append(&find_next);
        let find_close = gtk::Button::from_icon_name("window-close-symbolic");
        find_close.add_css_class("flat");
        find_close.set_tooltip_text(Some("关闭查找（Esc）"));
        find_bar.append(&find_entry);
        find_bar.append(&find_count);
        find_bar.append(&find_nav);
        find_bar.append(&find_close);
        find_revealer.set_child(Some(&find_bar));
        layout.append(&find_revealer);

        let archive_filter_bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        archive_filter_bar.add_css_class("jwm-preview-find-bar");
        archive_filter_bar.set_visible(false);
        let archive_filter = gtk::SearchEntry::new();
        archive_filter.set_widget_name("jwm-files-preview-archive-filter");
        archive_filter.set_placeholder_text(Some("筛选归档条目（按路径名）…"));
        archive_filter.set_hexpand(true);
        archive_filter_bar.append(&archive_filter);
        layout.append(&archive_filter_bar);

        let text = gtk::TextView::builder()
            .monospace(true)
            .editable(false)
            .cursor_visible(false)
            .wrap_mode(gtk::WrapMode::WordChar)
            .left_margin(12)
            .right_margin(12)
            .build();
        let scroll = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hexpand(true)
            .child(&text)
            .build();
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&scroll);
        let image_fit = gtk::Picture::builder()
            .can_shrink(true)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build();
        let image_original = gtk::Picture::builder()
            .can_shrink(false)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build();
        let image_scroll = gtk::ScrolledWindow::builder()
            .propagate_natural_width(false)
            .propagate_natural_height(false)
            .child(&image_original)
            .build();
        let image_stack = gtk::Stack::builder()
            .hexpand(true)
            .vexpand(true)
            .hhomogeneous(false)
            .vhomogeneous(false)
            .visible(false)
            .build();
        image_stack.add_named(&image_fit, Some("fit"));
        image_stack.add_named(&image_scroll, Some("original"));
        image_stack.set_visible_child_name("fit");
        image_size.connect_toggled({
            let weak = Rc::downgrade(self);
            move |button| {
                if button.is_visible()
                    && let Some(state) = weak.upgrade()
                {
                    state.change_size(button);
                }
            }
        });
        content.append(&image_stack);
        let area = gtk::DrawingArea::new();
        area.set_can_target(false);
        area.connect_resize({
            let weak = Rc::downgrade(self);
            move |_, _, _| {
                if let Some(state) = weak.upgrade() {
                    state.viewport_changed();
                }
            }
        });
        area.connect_scale_factor_notify({
            let weak = Rc::downgrade(self);
            move |_| {
                if let Some(state) = weak.upgrade() {
                    state.viewport_changed();
                }
            }
        });
        let overlay = gtk::Overlay::new();
        overlay.set_vexpand(true);
        overlay.set_child(Some(&content));
        overlay.add_overlay(&area);
        layout.append(&overlay);
        window.set_child(Some(&layout));
        let cookie = race::window_cookie();
        window.connect_destroy({
            let state = self.clone();
            move |window| {
                record(Event::Destroy, || {
                    [cookie, state.generation.requested.get().unwrap_or(0)]
                });
                state.cancel_window(window);
            }
        });
        window.connect_close_request({
            let state = self.clone();
            move |window| {
                record(Event::CloseRequest, || {
                    [cookie, state.generation.requested.get().unwrap_or(0)]
                });
                state.cancel_window(window);
                glib::Propagation::Proceed
            }
        });
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = window.downgrade();
        let choices = [
            source_toggle.upcast_ref::<gtk::Widget>().downgrade(),
            wrap_toggle.upcast_ref::<gtk::Widget>().downgrade(),
            find_toggle.upcast_ref::<gtk::Widget>().downgrade(),
            copy_text.upcast_ref::<gtk::Widget>().downgrade(),
            rotate_left.upcast_ref::<gtk::Widget>().downgrade(),
            rotate_right.upcast_ref::<gtk::Widget>().downgrade(),
            image_size.upcast_ref::<gtk::Widget>().downgrade(),
            previous.upcast_ref::<gtk::Widget>().downgrade(),
            next.upcast_ref::<gtk::Widget>().downgrade(),
            extract.upcast_ref::<gtk::Widget>().downgrade(),
            open_button.upcast_ref::<gtk::Widget>().downgrade(),
            open_viewer.upcast_ref::<gtk::Widget>().downgrade(),
        ];
        let view = View {
            window_cookie: cookie,
            window: window.downgrade(),
            heading: heading.downgrade(),
            meta: meta.downgrade(),
            previous: previous.downgrade(),
            next: next.downgrade(),
            extract: extract.downgrade(),
            open_selection: open_button.downgrade(),
            open_viewer: open_viewer.downgrade(),
            copy_text: copy_text.downgrade(),
            wrap_toggle: wrap_toggle.downgrade(),
            find_toggle: find_toggle.downgrade(),
            find: PreviewFind {
                revealer: find_revealer.downgrade(),
                entry: find_entry.downgrade(),
                count: find_count.downgrade(),
                matches: Rc::default(),
                current: Rc::default(),
            },
            archive_filter_bar: archive_filter_bar.downgrade(),
            archive_filter: archive_filter.downgrade(),
            archive: Rc::default(),
            notice: notice.downgrade(),
            text: text.downgrade(),
            text_scroll: scroll.downgrade(),
            image: ImageView {
                viewport: area.downgrade(),
                stack: image_stack.downgrade(),
                fit: image_fit.downgrade(),
                original: image_original.downgrade(),
                scroll: image_scroll.downgrade(),
                size_button: image_size.downgrade(),
                rotate_box: rotate_box.downgrade(),
                rotation: Rc::new(Cell::new(0)),
                fit_raster: Rc::default(),
                original_raster: Rc::default(),
            },
            source_toggle: source_toggle.downgrade(),
            body: Rc::default(),
        };

        wrap_toggle.connect_toggled({
            let text = text.downgrade();
            move |toggle| {
                if let Some(text) = text.upgrade() {
                    text.set_wrap_mode(if toggle.is_active() {
                        gtk::WrapMode::WordChar
                    } else {
                        gtk::WrapMode::None
                    });
                }
            }
        });
        copy_text.connect_clicked({
            let view = view.clone();
            move |button| {
                let copied = view
                    .body
                    .borrow()
                    .as_ref()
                    .map(|body| body.source.text.clone())
                    .or_else(|| {
                        view.text.upgrade().map(|text| {
                            let buf = text.buffer();
                            buf.text(&buf.start_iter(), &buf.end_iter(), false)
                                .to_string()
                        })
                    });
                if let Some(content) = copied {
                    gtk::prelude::WidgetExt::display(button)
                        .clipboard()
                        .set_text(&content);
                    button.set_icon_name("object-select-symbolic");
                    let weak = button.downgrade();
                    glib::timeout_add_local_once(std::time::Duration::from_secs(2), move || {
                        if let Some(button) = weak.upgrade() {
                            button.set_icon_name("edit-copy-symbolic");
                        }
                    });
                }
            }
        });
        for (button, delta) in [(&rotate_left, 3u8), (&rotate_right, 1u8)] {
            let image = view.image.clone();
            button.connect_clicked(move |_| image.rotate(delta));
        }
        find_toggle.connect_clicked({
            let find = view.find.clone();
            move |_| {
                if find.is_open() {
                    find.reset();
                } else {
                    find.open();
                }
            }
        });
        find_close.connect_clicked({
            let find = view.find.clone();
            move |_| find.reset()
        });
        find_entry.connect_search_changed({
            let (find, text) = (view.find.clone(), text.downgrade());
            move |entry| {
                if let Some(text) = text.upgrade() {
                    find.run(&text, entry.text().as_str());
                }
            }
        });
        find_entry.connect_activate({
            let (find, text) = (view.find.clone(), text.downgrade());
            move |_| {
                if let Some(text) = text.upgrade() {
                    find.step(&text, true);
                }
            }
        });
        {
            let find_keys = gtk::EventControllerKey::new();
            let (find, text) = (view.find.clone(), text.downgrade());
            find_keys.connect_key_pressed(move |_, key, _, modifiers| {
                if matches!(key, gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter)
                    && modifiers.contains(gtk::gdk::ModifierType::SHIFT_MASK)
                {
                    if let Some(text) = text.upgrade() {
                        find.step(&text, false);
                    }
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
            find_entry.add_controller(find_keys);
        }
        for (button, forward) in [(&find_prev, false), (&find_next, true)] {
            let (find, text) = (view.find.clone(), text.downgrade());
            button.connect_clicked(move |_| {
                if let Some(text) = text.upgrade() {
                    find.step(&text, forward);
                }
            });
        }
        archive_filter.connect_search_changed({
            let view = view.clone();
            move |entry| view.paint_archive(entry.text().as_str())
        });

        let zoomed = image_size.downgrade();
        let find_for_keys = view.find.clone();
        let find_toggle_for_keys = find_toggle.downgrade();
        let archive_filter_for_keys = archive_filter.downgrade();
        let preview = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, code, modifiers| {
            let generation = || {
                preview
                    .upgrade()
                    .and_then(|state| state.generation.requested.get())
                    .unwrap_or(0)
            };
            race::popup_key(cookie, key, code, modifiers, generation);
            if matches!(key, gtk::gdk::Key::f | gtk::gdk::Key::F)
                && modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK)
                && !modifiers.intersects(
                    gtk::gdk::ModifierType::ALT_MASK | gtk::gdk::ModifierType::SUPER_MASK,
                )
            {
                if find_toggle_for_keys
                    .upgrade()
                    .is_some_and(|button| button.is_visible())
                {
                    find_for_keys.open();
                    return glib::Propagation::Stop;
                }
                if let Some(filter) = archive_filter_for_keys
                    .upgrade()
                    .filter(|entry| entry.is_mapped())
                {
                    filter.grab_focus();
                    filter.select_region(0, -1);
                    return glib::Propagation::Stop;
                }
            }
            let editing_search = find_for_keys.has_focus()
                || archive_filter_for_keys
                    .upgrade()
                    .is_some_and(|entry| entry.has_focus());
            if key == gtk::gdk::Key::Escape
                && !modifiers.intersects(
                    gtk::gdk::ModifierType::CONTROL_MASK | gtk::gdk::ModifierType::ALT_MASK,
                )
            {
                if find_for_keys.is_open() {
                    find_for_keys.reset();
                    return glib::Propagation::Stop;
                }
                if let Some(filter) = archive_filter_for_keys
                    .upgrade()
                    .filter(|entry| entry.is_mapped() && !entry.text().is_empty())
                {
                    filter.set_text("");
                    return glib::Propagation::Stop;
                }
            }
            let step_page = matches!(key, gtk::gdk::Key::Page_Up | gtk::gdk::Key::Page_Down)
                && modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK)
                && !modifiers.intersects(
                    gtk::gdk::ModifierType::ALT_MASK
                        | gtk::gdk::ModifierType::SHIFT_MASK
                        | gtk::gdk::ModifierType::SUPER_MASK,
                );
            let step_arrow = !editing_search
                && matches!(key, gtk::gdk::Key::Left | gtk::gdk::Key::Right)
                && (modifiers == gtk::gdk::ModifierType::ALT_MASK
                    || (modifiers.is_empty()
                        && !zoomed
                            .upgrade()
                            .is_some_and(|toggle| toggle.is_visible() && toggle.is_active())));
            if step_page || step_arrow {
                if let Some(preview) = preview.upgrade() {
                    let forward = matches!(key, gtk::gdk::Key::Page_Down | gtk::gdk::Key::Right);
                    let _ = preview.step(forward);
                }
                return glib::Propagation::Stop;
            }
            let focused_control = editing_search
                || choices
                    .iter()
                    .filter_map(glib::WeakRef::upgrade)
                    .any(|button| button.is_mapped() && button.has_focus());
            // Let GTK activate the focused control instead of closing the preview.
            let dismiss =
                key == gtk::gdk::Key::Escape || (key == gtk::gdk::Key::space && !focused_control);
            if dismiss
                && !modifiers.intersects(
                    gtk::gdk::ModifierType::CONTROL_MASK | gtk::gdk::ModifierType::ALT_MASK,
                )
                && let Some(window) = weak.upgrade()
            {
                record(Event::Dismiss, || [cookie, generation()]);
                window.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        window.add_controller(keys);
        race::observe_window(&window, cookie, 2);
        source_toggle.connect_toggled({
            let view = view.clone();
            move |button| view.paint_body(button.is_active())
        });
        self.current.replace(Some(view.clone()));
        (view, window)
    }
}

pub(super) fn install(
    parent: &gtk::ApplicationWindow,
    state: &Shared,
    selection: &gtk::MultiSelection,
    primary_views: &gtk::Stack,
    status: &gtk::Label,
    remote: &Rc<crate::remote_workspace::Workspace>,
) {
    race::observe_window(parent.upcast_ref(), race::window_cookie(), 1);
    let action = gio::SimpleAction::new("quick-preview", None);
    let weak_parent = parent.downgrade();
    let (state, selection, status) = (state.clone(), selection.clone(), status.clone());
    let preview = Rc::new(PreviewState {
        browser: Rc::downgrade(&state),
        owner: parent.downgrade(),
        selection: selection.downgrade(),
        primary_views: primary_views.downgrade(),
        ..PreviewState::default()
    });
    PREVIEWS.with_borrow_mut(|previews| previews.push(Rc::downgrade(&preview)));
    // Replacing/refreshing a listing (including a tab switch) retires read-ahead
    // for the old snapshot. A plain selection move can still join the same read.
    selection.connect_items_changed({
        let weak = Rc::downgrade(&preview);
        move |selection, position, removed, added| {
            record(Event::Items, || {
                [
                    position.into(),
                    removed.into(),
                    added.into(),
                    selection.n_items().into(),
                ]
            });
            if let Some(state) = weak.upgrade() {
                if let Some(job) = state.prefetch.borrow().as_ref() {
                    job.cancel();
                }
                state.cancel_viewer_handoff();
            }
        }
    });
    parent.connect_destroy({
        let preview = preview.clone();
        move |_| preview.reset()
    });
    let remote = Rc::downgrade(remote);
    action.connect_activate(move |_, _| {
        let Some(parent) = weak_parent.upgrade() else {
            record(Event::ParentGone, || []);
            return;
        };
        if let Some(remote) = remote.upgrade()
            && remote.location().is_some()
        {
            remote.preview_selection();
            return;
        }
        let cursor = {
            let browser = state.borrow();
            let committed = committed(&selection, &browser);
            if !committed {
                record(Event::Action, || {
                    [
                        0,
                        browser.pending.is_some().into(),
                        browser.entries.len() as u64,
                        selection.selected().into(),
                        browser.selection_epoch.get(),
                    ]
                });
                return;
            }
            let selected = selection.selection();
            record(Event::Action, || {
                [
                    1,
                    0,
                    browser.entries.len() as u64,
                    selected.minimum().into(),
                    browser.selection_epoch.get(),
                ]
            });
            PreviewCursor::from_selection(&browser, &selected)
        };
        let Some(cursor) = cursor else {
            status.set_text(&format!(
                "请选择一个可预览的普通文件，或选择不超过 {MAX_IMAGES} 张 PNG/JPEG 图片。"
            ));
            return;
        };
        record(Event::Cursor, || {
            [
                cursor.position as u64,
                cursor.target.identity.device,
                cursor.target.identity.inode,
            ]
        });
        preview.reverse.set(false);
        preview.show(&parent, cursor, RequestCause::Open);
    });
    parent.add_action(&action);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires private X11 and D-Bus sessions plus jwm-image-viewer on PATH"]
    fn native_viewer_opens_the_current_image_of_the_files_selection() {
        use std::{
            fs,
            process::{Child, Command},
            time::Duration,
        };

        fn until<T>(why: &str, mut observe: impl FnMut() -> Option<T>) -> T {
            let limit = Instant::now() + Duration::from_secs(8);
            loop {
                for _ in 0..16 {
                    if !glib::MainContext::default().iteration(false) {
                        break;
                    }
                }
                if let Some(value) = observe() {
                    return value;
                }
                assert!(Instant::now() < limit, "Viewer handoff timed out: {why}");
                thread::sleep(Duration::from_millis(10));
            }
        }

        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        struct ViewerProcess(Child);
        impl Drop for ViewerProcess {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let xd = |args: &[&str]| {
            let output = Command::new("xdotool").args(args).output().unwrap();
            output
                .status
                .success()
                .then(|| String::from_utf8(output.stdout).unwrap().trim().to_owned())
        };
        gtk::init().unwrap();
        let directory = Fixture(
            std::env::temp_dir().join(format!("jwm-viewer-handoff-{}", std::process::id())),
        );
        fs::create_dir(&directory.0).unwrap();
        let fixture =
            include_bytes!("../../jwm_content_image/tests/fixtures/preview-oriented-quadrants.jpg");
        let names = ["a first.jpg", "m excluded.jpg", "z current.jpg"];
        for name in names {
            fs::write(directory.0.join(name), fixture).unwrap();
        }
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.ViewerHandoffTest")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        crate::open_window(
            &app,
            &directory.0,
            &directory.0,
            &[],
            &crate::copy_ui::CopyBuffer::default(),
        );
        let preview = PREVIEWS.with_borrow(|all| all.last().unwrap().upgrade().unwrap());
        let browser = preview.browser.upgrade().unwrap();
        let selection = preview.selection.upgrade().unwrap();
        until("Files listed all three images", || {
            (committed(&selection, &browser.borrow()) && browser.borrow().entries.len() == 3)
                .then_some(())
        });
        let viewer = ViewerProcess(
            Command::new("jwm-image-viewer")
                .arg("--")
                .arg(directory.0.join(names[1]))
                .spawn()
                .unwrap(),
        );
        until("the existing Viewer opened", || {
            xd(&["search", "--onlyvisible", "--name", "^m excluded[.]jpg"])
        });

        selection.select_item(2, true);
        selection.select_item(0, false);
        let saved = selection.selection();
        let owner = preview.owner.upgrade().unwrap();
        gtk::prelude::WidgetExt::activate_action(&owner, "win.quick-preview", None).unwrap();
        until("preview decoded the first selected image", || {
            preview.shown.get()
        });
        assert_eq!(
            preview.cursor.borrow().as_ref().unwrap().target.name,
            names[0]
        );
        preview.step(true).unwrap();
        until("preview decoded the second selected image", || {
            preview.shown.get()
        });
        assert_eq!(
            preview.cursor.borrow().as_ref().unwrap().target.name,
            names[2]
        );
        let view = preview.current.borrow().as_ref().unwrap().clone();
        view.open_viewer.upgrade().unwrap().emit_clicked();
        let opened = until("the promoted Viewer opened at the current image", || {
            xd(&["search", "--onlyvisible", "--name", "^z current[.]jpg"])
        });
        assert_eq!(
            xd(&["getwindowpid", &opened]).unwrap(),
            viewer.0.id().to_string()
        );
        assert!(xd(&["windowfocus", "--sync", &opened]).is_some());
        assert!(xd(&["key", "Right"]).is_some());
        assert_eq!(
            until("Right wrapped to the first selected image", || xd(&[
                "search",
                "--onlyvisible",
                "--name",
                "^a first[.]jpg"
            ])),
            opened
        );
        assert_eq!(
            crate::selection::positions(&selection.selection()).collect::<Vec<_>>(),
            crate::selection::positions(&saved).collect::<Vec<_>>()
        );
        assert!(preview.current.borrow().is_none());
        owner.close();
    }

    #[test]
    fn completion_waiters_survive_registration_before_and_after_worker_exit() {
        let completion = Completion::default();
        let pending = completion.wait();
        assert_eq!(pending.try_recv(), Err(mpsc::TryRecvError::Empty));
        completion.finish();
        assert_eq!(pending.try_recv(), Ok(()));
        assert_eq!(completion.wait().try_recv(), Ok(()));
    }

    #[test]
    fn markdown_preview_formats_only_markdown_and_keeps_raw_source() {
        let raw = "# 标题\n\n**粗体** [link](https://invalid.example)";
        let source = || TextPreview {
            text: raw.to_owned(),
            truncated: false,
        };
        let markdown = PreviewBody::from_text(source(), Path::new("README.MD"));
        let markup = markdown.rendered.as_deref().unwrap();
        assert!(markup.contains("<b>粗体</b>"));
        assert!(!markup.contains("https://"));
        assert_eq!(markdown.source.text, raw);
        assert_eq!(markdown.label(false), "Markdown 预览");
        assert_eq!(markdown.label(true), "Markdown 源码");
        let tsx = PreviewBody::from_text(source(), Path::new("example.tsx"));
        assert!(tsx.rendered.is_none());
        assert_eq!(tsx.source.text, raw);
    }

    #[test]
    fn occupied_worker_coalesces_requests_and_close_discards_the_last_one() {
        let state = Rc::new(PreviewState::default());
        let root = std::env::temp_dir();
        let parent = Arc::new(DirectoryHandle::open(&root).unwrap());
        let old = state.generation.next();
        let cancel = Cancellation::default();
        state.running.replace(Some(cancel.clone()));
        for name in ["intermediate.jpg", "last.png"] {
            state.cursor.replace(Some(PreviewCursor {
                tab: TabId::from_action_parameter(1),
                position: 0,
                collection: None,
                target: Target {
                    parent: parent.clone(),
                    path: root.clone(),
                    name: name.into(),
                    identity: parent.identity(),
                    bytes: None,
                    modified: None,
                },
            }));
            state.request(false, None, RequestCause::Open);
        }
        assert!(cancel.check().is_err());
        assert!(!state.generation.accepts(old));
        {
            let pending = state.pending.borrow();
            let last = pending.as_ref().unwrap();
            assert_eq!(last.target.name, "last.png");
            assert!(state.generation.accepts(last.trace.id));
        }
        state.reset();
        assert!(state.pending.borrow().is_none());
        assert!(state.generation.requested.get().is_none());
    }

    #[test]
    fn preview_generation_rejects_superseded_and_closed_requests() {
        let generation = Generation::default();
        let old = generation.next();
        assert!(generation.accepts(old));
        let latest = generation.next();
        assert!(!generation.accepts(old));
        assert!(generation.accepts(latest));
        generation.clear();
        assert!(!generation.accepts(latest));
        let reopened = generation.next();
        assert!(!generation.accepts(latest));
        assert!(generation.accepts(reopened));
    }

    #[test]
    fn text_find_and_rgba_rotation_handle_unicode_and_four_turns() {
        let matches = find_text_matches("Alpha 中文 alpha BETA", "alpha");
        assert_eq!(matches, vec![(0, 5), (9, 14)]);
        assert!(find_text_matches("hello", "").is_empty());

        // 2x1 RGBA image: pixel (0,0)=R, pixel (1,0)=G
        let src = [255, 0, 0, 255, 0, 255, 0, 255];
        let (w1, h1, r1) = rotate_rgba(2, 1, &src, 1);
        assert_eq!((w1, h1), (1, 2));
        assert_eq!(r1, [255, 0, 0, 255, 0, 255, 0, 255]);
        let (w2, h2, r2) = rotate_rgba(w1, h1, &r1, 1);
        assert_eq!((w2, h2), (2, 1));
        assert_eq!(r2, [0, 255, 0, 255, 255, 0, 0, 255]);
        let (w4, h4, r4) = rotate_rgba(w2, h2, &r2, 2);
        assert_eq!((w4, h4), (2, 1));
        assert_eq!(r4, src);
    }

    #[test]
    #[ignore = "requires a private GTK display; run separately from other GTK tests"]
    fn native_preview_held_completions_cannot_paint_after_replace_or_reopen() {
        use std::{fs, os::unix::fs::MetadataExt, sync::mpsc, time::Duration};

        gtk::init().expect("private GTK display");
        let directory = std::env::temp_dir().join(format!(
            "jwm-preview-held-completion-{}",
            std::process::id()
        ));
        fs::create_dir(&directory).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(directory.clone());
        let bytes =
            include_bytes!("../../jwm_content_image/tests/fixtures/preview-oriented-quadrants.jpg");
        fs::write(directory.join("frame.jpg"), bytes).unwrap();
        let metadata = fs::metadata(directory.join("frame.jpg")).unwrap();
        let target = Target {
            parent: Arc::new(DirectoryHandle::open(&directory).unwrap()),
            path: directory,
            name: "frame.jpg".into(),
            identity: FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            },
            bytes: None,
            modified: None,
        };
        let size = PreviewSize::Fit {
            width: 16,
            height: 16,
        };
        let parent = gtk::ApplicationWindow::builder().build();
        let state = Rc::new(PreviewState::default());
        let (mut view, mut window) = state.build_view(&parent);

        // Hold a real decoded worker result at the UI boundary. This guarantees
        // an overlap even on machines where the fixture decodes before a key.
        for reopen in [false, true] {
            let trace = Trace::new(state.generation.next());
            let cancel = Cancellation::default();
            state.running.replace(Some(cancel.clone()));
            let (ready_send, ready) = mpsc::sync_channel(0);
            let (release, released) = mpsc::sync_channel(0);
            let (send, receive) = mpsc::sync_channel(1);
            let worker_target = target.clone();
            let cache = state.cache.borrow().clone();
            let worker = thread::spawn(move || {
                let result = images::Load {
                    target: &worker_target,
                    size,
                    expected: None,
                    cancel: &cancel,
                    cache: &cache,
                    prefetch: None,
                    trace,
                }
                .run(PreviewFormat::Jpeg)
                .unwrap();
                ready_send.send(()).unwrap();
                released.recv_timeout(Duration::from_secs(5)).unwrap();
                // Cancellation can race a completed decode and channel send.
                send.send(PreviewPayload::Image(result, PreviewFormat::Jpeg))
                    .unwrap();
            });
            ready.recv_timeout(Duration::from_secs(5)).unwrap();
            if reopen {
                state.cancel_window(&window);
                window.close();
                (view, window) = state.build_view(&parent);
            } else {
                state.running.borrow().as_ref().unwrap().cancel();
            }
            let current = state.generation.next();
            view.notice
                .upgrade()
                .unwrap()
                .set_text("new request pending");
            release.send(()).unwrap();
            let result = receive.recv_timeout(Duration::from_secs(5)).unwrap();
            worker.join().unwrap();
            state.running.take();
            state.finish(trace, size, Ok(result));
            assert!(state.generation.accepts(current));
            assert!(view.image.fit.upgrade().unwrap().paintable().is_none());
            assert!(view.image.original.upgrade().unwrap().paintable().is_none());
            assert!(state.shown.get().is_none());
            assert_eq!(view.notice.upgrade().unwrap().text(), "new request pending");
        }

        // The current generation can display pixels, and an error then retires
        // both Fit and Original paintables rather than leaving an old frame.
        for size in [size, PreviewSize::Original] {
            let trace = Trace::new(state.generation.next());
            let cancel = Cancellation::default();
            let cache = state.cache.borrow().clone();
            let loaded = images::Load {
                target: &target,
                size,
                expected: None,
                cancel: &cancel,
                cache: &cache,
                prefetch: None,
                trace,
            }
            .run(PreviewFormat::Jpeg)
            .unwrap();
            state.finish(
                trace,
                size,
                Ok(PreviewPayload::Image(loaded, PreviewFormat::Jpeg)),
            );
        }
        assert!(view.image.fit.upgrade().unwrap().paintable().is_some());
        assert!(view.image.original.upgrade().unwrap().paintable().is_some());
        let trace = Trace::new(state.generation.next());
        state.finish(trace, size, Err(PreviewError::NotJpeg));
        assert!(view.image.fit.upgrade().unwrap().paintable().is_none());
        assert!(view.image.original.upgrade().unwrap().paintable().is_none());
        assert!(state.shown.get().is_none());
        assert!(view.notice.upgrade().unwrap().text().contains("JPEG"));
        state.reset();
        assert!(state.paint_trace.borrow().is_none());
        window.close();
        parent.close();
    }
}
