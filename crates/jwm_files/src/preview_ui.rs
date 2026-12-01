use crate::preview_race::{self as race, Event, RequestCause, record};
use crate::selection::PrimarySelectionExt;
mod images;
pub(crate) use images::format as image_format;

use super::{Browser, Shared, row_model::FileRowModel, tabs::TabId, wake::Completion};
use futures_channel::oneshot;
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4::{gio, glib};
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
        })
    }

    fn step(&self, browser: &Browser, forward: bool) -> Option<Self> {
        if browser.tabs.active_id() != self.tab
            || browser.path() != &self.target.path
            || browser.parent.as_ref()?.identity() != self.target.parent.identity()
        {
            return None;
        }
        let current = |entry: &FileEntry| {
            entry.kind == FileKind::Regular
                && entry.name == self.target.name
                && entry.identity == Some(self.target.identity)
        };
        let position = if browser.entries.get(self.position).is_some_and(current) {
            self.position
        } else {
            browser.entries.iter().position(current)?
        };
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

fn archive_listing(archive: &ArchivePreview) -> String {
    if archive.entries.is_empty() {
        return "（归档为空）".to_owned();
    }
    let mut lines = Vec::with_capacity(archive.entries.len() + 2);
    for entry in &archive.entries {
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
    if archive.truncated {
        lines.push(format!(
            "\n… 其余 {} 个条目已省略（只读预览上限 {} 项）",
            archive.total_entries.saturating_sub(archive.entries.len()),
            jwm_file_core::ARCHIVE_PREVIEW_LIMIT
        ));
    }
    lines.join("\n")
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
struct View {
    window_cookie: u64,
    window: glib::WeakRef<gtk::Window>,
    heading: glib::WeakRef<gtk::Label>,
    meta: glib::WeakRef<gtk::Label>,
    previous: glib::WeakRef<gtk::Button>,
    next: glib::WeakRef<gtk::Button>,
    extract: glib::WeakRef<gtk::Button>,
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
}

impl ImageView {
    fn clear(&self) {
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
        let full = (raster.width, raster.height) == (raster.source_width, raster.source_height);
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
        if let Some(stack) = self.stack.upgrade() {
            stack.set_visible(true);
            if original_request {
                stack.set_visible_child_name("original");
            }
        }
        if let Some(button) = self.size_button.upgrade() {
            button.set_visible(true);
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
        let row = u32::try_from(cursor.position).ok()?;
        selection.set_selected(row);
        if selection.selected() == row && committed(&selection, &state.borrow()) {
            self.scroll_primary_to(&selection, row);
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
        let target = cursor.target.clone();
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
        if let Some(toggle) = view.source_toggle.upgrade() {
            toggle.set_visible(false);
            toggle.set_active(false);
        }
        if let Some(extract) = view.extract.upgrade() {
            extract.set_visible(false);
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
                notice.set_text(&archive_summary(&archive));
                if let Some(extract) = view.extract.upgrade() {
                    extract.set_visible(!archive.encrypted);
                }
                if let Some(text) = view.text.upgrade() {
                    text.set_monospace(true);
                    text.buffer().set_text(&archive_listing(&archive));
                }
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
        header.append(&bar);
        layout.append(&header);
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
            image_size.upcast_ref::<gtk::Widget>().downgrade(),
            previous.upcast_ref::<gtk::Widget>().downgrade(),
            next.upcast_ref::<gtk::Widget>().downgrade(),
            extract.upcast_ref::<gtk::Widget>().downgrade(),
            open_button.upcast_ref::<gtk::Widget>().downgrade(),
        ];
        let zoomed = image_size.downgrade();
        let preview = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, code, modifiers| {
            let generation = || {
                preview
                    .upgrade()
                    .and_then(|state| state.generation.requested.get())
                    .unwrap_or(0)
            };
            race::popup_key(cookie, key, code, modifiers, generation);
            let step_page = matches!(key, gtk::gdk::Key::Page_Up | gtk::gdk::Key::Page_Down)
                && modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK)
                && !modifiers.intersects(
                    gtk::gdk::ModifierType::ALT_MASK
                        | gtk::gdk::ModifierType::SHIFT_MASK
                        | gtk::gdk::ModifierType::SUPER_MASK,
                );
            let step_arrow = matches!(key, gtk::gdk::Key::Left | gtk::gdk::Key::Right)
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
            let focused_control = choices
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
        let view = View {
            window_cookie: cookie,
            window: window.downgrade(),
            heading: heading.downgrade(),
            meta: meta.downgrade(),
            previous: previous.downgrade(),
            next: next.downgrade(),
            extract: extract.downgrade(),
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
            },
            source_toggle: source_toggle.downgrade(),
            body: Rc::default(),
        };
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
            if let Some(state) = weak.upgrade()
                && let Some(job) = state.prefetch.borrow().as_ref()
            {
                job.cancel();
            }
        }
    });
    parent.connect_destroy({
        let preview = preview.clone();
        move |_| preview.reset()
    });
    action.connect_activate(move |_, _| {
        let Some(parent) = weak_parent.upgrade() else {
            record(Event::ParentGone, || []);
            return;
        };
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
            let selected = selection.selected();
            record(Event::Action, || {
                [
                    1,
                    0,
                    browser.entries.len() as u64,
                    selected.into(),
                    browser.selection_epoch.get(),
                ]
            });
            PreviewCursor::at(&browser, selected as usize)
        };
        let Some(cursor) = cursor else {
            status.set_text("请选择一个可预览的普通文件。");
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
            include_bytes!("../../jwm_file_core/tests/fixtures/preview-oriented-quadrants.jpg");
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
