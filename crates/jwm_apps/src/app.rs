#[cfg(feature = "accessibility")]
pub(crate) mod accessibility;
mod find_bar;
mod media;
mod palette;
mod photo_search;
mod sync_import;
mod sync_preview;
mod writing;

use crate::{
    editor::Editor,
    notes::{
        AttachmentPreview, CaptureView, ConflictTarget, EvidenceTemplate, HistoryView, Notes,
        SaveError,
    },
    ui::{self, Icon, Rect},
    viewer::{GridMove, ImageMetadataView, PhotoSearch, Viewer},
};
use gio::prelude::*;
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use winit::{
    event::KeyEvent,
    keyboard::{Key, ModifiersState, NamedKey},
};

/// Locate the exact range of visible list rows without walking the full
/// notebook on every paint. Match the existing row rectangle's arithmetic
/// and half-open clipping tests (including partly visible first/last rows).
fn notes_visible_row_range(
    count: usize,
    body_y: f64,
    body_height: f64,
    scroll: f64,
) -> std::ops::Range<usize> {
    let top = body_y + 60.;
    let bottom = body_y + body_height;
    if !top.is_finite() || !bottom.is_finite() || !scroll.is_finite() {
        // Preserve the existing clipping predicate for invalid geometry.
        return 0..count;
    }
    fn lower_bound(count: usize, before: impl Fn(usize) -> bool) -> usize {
        let (mut lo, mut hi) = (0, count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if before(mid) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }
    let row_y = |index: usize| top + index as f64 * 48. - scroll;
    let first = lower_bound(count, |index| row_y(index) + 44. <= top);
    let end = lower_bound(count, |index| row_y(index) < bottom);
    first..end.max(first)
}

/// Match the painted Notes list intersection, not the unscrolled row height.
fn notes_visible_hit_rect(rect: Rect, body: Rect) -> Option<Rect> {
    let upper = body.y + 60.;
    let lower = body.y + body.h;
    // An empty or invalid list viewport cannot own a clickable row.
    if ![upper, lower, rect.x, rect.y, rect.w, rect.h]
        .into_iter()
        .all(f64::is_finite)
        || lower <= upper
        || rect.w <= 0.
        || rect.h <= 0.
    {
        return None;
    }
    let top = rect.y.max(upper);
    let bottom = (rect.y + rect.h).min(lower);
    (bottom > top).then_some(Rect::new(rect.x, top, rect.w, bottom - top))
}

pub(crate) enum Document {
    Notes(Box<Notes>),
    Image(Box<Viewer>),
    Media(Box<crate::notes_media::MediaPreview>),
}
#[derive(Clone, PartialEq)]
enum Action {
    New,
    Palette,
    Outline,
    GoToLine,
    CopyBlockLink,
    PaletteField,
    PaletteClear(u64, u64),
    PaletteExecute(usize, u64, u64),
    CreateMenu,
    Daily,
    Template,
    EvidenceTemplate(EvidenceTemplate),
    QuickCapture,
    SaveCapture,
    CaptureField,
    Open,
    Save,
    History,
    Attach,
    TogglePlayback,
    MediaStop,
    MediaSkip(bool),
    MediaTimeline(u64),
    InlineMedia(u64, usize),
    RecordVoice,
    FinishRecording,
    CaptureVideo,
    CapturePicture,
    SyncPreview,
    SyncOffers,
    SyncPage(u64, usize, bool),
    SyncSelect(u64, usize, usize),
    SyncBack(u64, usize),
    SyncDismiss(u64),
    SyncConfirm(u64, usize),
    SyncImportCancel(u64),
    SyncImportDismiss(u64),
    HistoryPick(usize),
    HistoryRestore(usize),
    KeepConflictCopy,
    SaveAs(bool),
    Trash,
    Previous,
    Next,
    First,
    Last,
    ZoomIn,
    ZoomOut,
    Actual,
    Fit,
    Rotate,
    Gallery,
    Filmstrip,
    ImageMetadata,
    SearchPhotos,
    PhotoSearchField,
    PhotoSearchHit(usize, u64, u64),
    Mirror(bool),
    Crop,
    ExportCrop,
    ImageTile(usize, PathBuf),
    Fullscreen,
    Minimize,
    Maximize,
    Close,
    Search,
    RefreshNotebook,
    Backlinks,
    FollowLink,
    ReloadExternal,
    Find,
    FindReplace,
    ReplacementField,
    ToggleReplace,
    ReplaceMatch(bool, Box<find_bar::Target>),
    FindSelection,
    FindField,
    FindNext(bool),
    FindClose,
    Edit,
    TogglePreview,
    ToggleReading,
    ToggleFormatBar,
    Format(crate::editor::markdown::FormatAction),
    FindCase,
    FindWord,
    ToggleCodeView,
    Preview,
    Note(PathBuf, u64),
    Cancel,
    Accept,
    Parent,
    PickerList,
    PickerPath,
    Entry(PathBuf),
    Discard,
    SaveClose,
    ConfirmTrash,
    Overwrite(PathBuf, bool),
}
fn sync_buttons(view: &sync_preview::SyncPreview) -> Vec<(&'static str, Action)> {
    let mut buttons = Vec::new();
    if view.can_page(false) {
        buttons.push((
            "上一页",
            Action::SyncPage(view.session, view.revision(), false),
        ));
    }
    if view.can_page(true) {
        buttons.push((
            "下一页",
            Action::SyncPage(view.session, view.revision(), true),
        ));
    }
    if view.viewing_detail() {
        buttons.push(("返回列表", Action::SyncBack(view.session, view.revision())));
    }
    if view.can_confirm() {
        buttons.push((
            "导入新笔记",
            Action::SyncConfirm(view.session, view.revision()),
        ));
    }
    buttons.push((view.button(), Action::SyncDismiss(view.session)));
    buttons
}

// The same row and footer identities drive pointer, keyboard and AccessKit.
fn sync_rows(view: &sync_preview::SyncPreview) -> Vec<(usize, String, Action)> {
    view.row_indices()
        .into_iter()
        .zip(
            view.message()
                .lines()
                .enumerate()
                .filter(|(_, line)| line.starts_with("• ")),
        )
        .map(|(index, (line, label))| {
            (
                line,
                format!("查看 {label}"),
                Action::SyncSelect(view.session, view.revision(), index),
            )
        })
        .collect()
}

fn sync_controls(view: &sync_preview::SyncPreview) -> Vec<(String, Action)> {
    let mut controls: Vec<_> = sync_rows(view)
        .into_iter()
        .map(|(_, label, action)| (label, action))
        .collect();
    controls.extend(
        sync_buttons(view)
            .into_iter()
            .map(|(label, action)| (label.into(), action)),
    );
    controls
}

pub(crate) enum Effect {
    OpenNote(PathBuf),
    OpenResearchExcerpt(String),
    SaveAs(PathBuf, bool),
    KeepConflictCopy(u64),
    Notebook,
    Close,
    Minimize,
    Maximize,
    Fullscreen,
    LeaveFullscreen,
}
#[derive(Clone, Copy, PartialEq)]
enum Focus {
    Preview,
    Editor,
    Search,
    Results,
    Find,
    Replace,
}
enum PickerMode {
    Notes,
    Images,
    Attachment,
    VideoCitation,
    PictureCitation,
    SyncPair,
    SyncOfferPair,
    Template,
    Save(bool),
    CropExport,
}
impl PickerMode {
    fn title(&self) -> &'static str {
        match self {
            Self::Notes => "打开文档、图片、语音或视频",
            Self::Images => "打开图片",
            Self::Attachment => "插入图片、语音、视频或其他附件",
            Self::VideoCitation => "选择已收录的 Video 文件",
            Self::PictureCitation => "选择已收录的 Picture 文件",
            Self::SyncPair => "选择可信 SSH 配对 JSON（只读预览）",
            Self::SyncOfferPair => "选择已启用正文读取的可信 SSH 配对 JSON",
            Self::Template => "从只读模板新建笔记",
            Self::CropExport => "另存裁剪 PNG",
            Self::Save(_) => "导出 / 另存为文本文件",
        }
    }
}
// The list is the first Tab stop after the path field.
const PICKER_LIST_FOCUS: usize = 0;

struct Picker {
    mode: PickerMode,
    path: Editor,
    exact_path: Option<(PathBuf, u64)>,
    entries: Vec<PathBuf>,
    offset: usize,
    selected: Option<usize>,
}
const CONFLICT_TITLE: &str = "原文件已被修改";
const CONFLICT_DESCRIPTION: &str =
    "原文件未覆盖。可将当前修改保存为同目录的恢复副本并继续编辑，或另存到其他位置。";
const CONFLICT_ACTIONS: [(&str, Action); 3] = [
    ("取消", Action::Cancel),
    ("另存为", Action::SaveAs(false)),
    ("保留两份", Action::KeepConflictCopy),
];

enum Dialog {
    Picker(Box<Picker>),
    History(Box<HistoryView>),
    Attachment(Box<AttachmentPreview>),
    Media(Box<crate::notes_media::MediaPreview>),
    Recording(Box<crate::notes_recording::Recording>),
    Capture(Box<CaptureView>),
    CreateMenu,
    Palette(Box<palette::Palette>),
    ImageMetadata(Box<ImageMetadataView>),
    PhotoSearch(Box<PhotoSearch>),
    SyncPreview(Box<sync_preview::SyncPreview>),
    SyncImport,
    Error(String),
    SaveConflict(ConflictTarget),
    Unsaved,
    Trash,
    Overwrite(PathBuf, bool),
}
struct Hit {
    rect: Rect,
    action: Action,
    label: String,
}
/// Cache only a first-match lookup that was actually resolved against a
/// finalized result generation. The reveal ordinal is not such a proof:
/// keyboard navigation can assign it before resolving a new path.
#[derive(Default)]
struct ResultLookup {
    resolved: RefCell<Option<(u64, PathBuf, usize)>>,
}

impl ResultLookup {
    fn index(
        &self,
        rows: &[(PathBuf, String)],
        generation: Option<u64>,
        path: Option<&PathBuf>,
    ) -> Option<usize> {
        let (Some(generation), Some(path)) = (generation, path) else {
            *self.resolved.borrow_mut() = None;
            return None;
        };
        {
            let cached = self.resolved.borrow();
            if let Some((cached_generation, cached_path, index)) = cached.as_ref()
                && *cached_generation == generation
                && cached_path == path
                && rows.get(*index).is_some_and(|(row, _)| row == path)
            {
                return Some(*index);
            }
        }
        // Notes::publish_rows invalidates the generation on every publication,
        // even if the query text hasn't changed. Resolve the first occurrence
        // again on a new snapshot, path, or invalidated ordinal.
        let index = rows.iter().position(|(row, _)| row == path);
        *self.resolved.borrow_mut() = index.map(|index| (generation, path.clone(), index));
        index
    }
}

pub(crate) struct App {
    pub document: Document,
    pub effects: Vec<Effect>,
    dialog: Option<Dialog>,
    dialog_focus: Option<usize>,
    conflict_revision: u64,
    palette_revision: u64,
    sync_revision: u64,
    media_revision: u64,
    sync_import: Option<sync_import::SyncImport>,
    focus: Focus,
    result_path: Option<PathBuf>,
    result_index: Option<usize>,
    result_lookup: ResultLookup,
    result_enter: bool,
    hits: Vec<Hit>,
    pub pointer: (f64, f64),
    pub size: (f64, f64),
    dragging: bool,
    split: ui::SplitPane,
    reading: Option<(Focus, bool)>,
    format_bar: bool,
    media_drag: Option<u64>,
    pub focused: bool,
    pub caret: bool,
    next_blink: Instant,
}
impl App {
    pub fn new(notes: bool, paths: Vec<PathBuf>) -> Result<Self, String> {
        let document = if notes {
            match paths.into_iter().next() {
                Some(path) if crate::notes_media::kind(&path).is_some() => {
                    Document::Media(Box::new(crate::notes_media::MediaPreview::open(&path)?))
                }
                path => Document::Notes(Box::new(Notes::new(path)?)),
            }
        } else {
            Document::Image(Box::new(Viewer::new(paths)))
        };
        Ok(Self::with_document(document))
    }

    pub(crate) fn new_picture_capture(
        path: PathBuf,
        reply: crate::picture_capture::CaptureReply,
    ) -> Result<Self, String> {
        Ok(Self::with_document(Document::Image(Box::new(
            Viewer::new_capture(path, reply)?,
        ))))
    }

    pub(crate) fn new_scoped(
        scope: crate::notes_scope::NotebookScope,
        path: Option<PathBuf>,
        expected: Option<[u8; 56]>,
    ) -> Result<Self, String> {
        let notes = Notes::new_scoped(scope, path, expected)?;
        Ok(Self::with_document(Document::Notes(Box::new(notes))))
    }

    fn with_document(document: Document) -> Self {
        Self {
            document,
            effects: vec![],
            dialog: None,
            dialog_focus: None,
            conflict_revision: 0,
            palette_revision: 0,
            sync_revision: 0,
            media_revision: 0,
            sync_import: None,
            focus: Focus::Editor,
            result_path: None,
            result_index: None,
            result_lookup: ResultLookup::default(),
            result_enter: false,
            hits: vec![],
            pointer: (0., 0.),
            size: (960., 680.),
            dragging: false,
            split: ui::SplitPane::default(),
            reading: None,
            format_bar: false,
            media_drag: None,
            focused: true,
            caret: true,
            next_blink: Instant::now() + Duration::from_millis(500),
        }
    }
    pub fn title(&self) -> String {
        match &self.document {
            Document::Notes(n) => format!("{} — JWM 备忘录", n.title()),
            Document::Media(view) => format!("{} — JWM 备忘录", media::title(view)),
            Document::Image(v) if v.picture_capture() => {
                format!("{} — JWM Picture 引用", v.title())
            }
            Document::Image(v) => format!("{} — JWM 图片查看器", v.title()),
        }
    }
    pub fn set_search_wake(&mut self, wake: crate::notes::SearchWake) {
        if let Document::Notes(notes) = &mut self.document {
            notes.set_search_wake(wake);
        }
    }
    pub fn poll_search(&mut self) -> bool {
        if self.sync_import_active() {
            return false;
        }
        match &mut self.document {
            Document::Notes(notes) => {
                let changed = notes.poll_search()
                    | notes.poll_knowledge()
                    | notes.poll_attachment()
                    | notes.preview.poll(notes.editor.revision);
                if let Some(backlinks) = notes.knowledge_focus.take() {
                    self.reading = None;
                    self.focus = if backlinks {
                        Focus::Results
                    } else {
                        Focus::Editor
                    };
                    self.result_path = None;
                }
                // An asynchronous open must not displace a newer modal or a save prompt.
                if self.dialog.is_some() {
                    return changed;
                }
                let ready = notes.attachment_ready.take();
                let error = notes.attachment_error.take();
                if let Some(error) = error {
                    self.show_save_error(error);
                    return true;
                }
                if let Some(preview) = ready {
                    self.show_attachment(preview);
                    return true;
                }
                changed
            }
            Document::Image(_) | Document::Media(_) => false,
        }
    }
    pub fn apply_knowledge_clipboard(&mut self, clipboard: &mut Option<arboard::Clipboard>) {
        if self.sync_import_active() {
            return;
        }
        if let Document::Notes(notes) = &mut self.document
            && let Some(link) = notes.knowledge_clipboard.take()
        {
            let result = clipboard
                .as_mut()
                .ok_or_else(|| "剪贴板不可用。".to_owned())
                .and_then(|clipboard| clipboard.set_text(link).map_err(|e| e.to_string()));
            if let Err(error) = result {
                self.error(error);
            }
        }
    }

    pub fn loading(&self) -> bool {
        self.sync_import.as_ref().is_some_and(|job| job.pending())
            || matches!(&self.document,Document::Image(v) if v.loading())
            || matches!(&self.document,Document::Media(v) if v.loading())
            || matches!(&self.dialog,Some(Dialog::Media(v)) if v.loading())
            || matches!(&self.dialog, Some(Dialog::SyncPreview(view)) if view.pending())
            || matches!(&self.dialog, Some(Dialog::ImageMetadata(view)) if view.loading())
            || matches!(&self.dialog, Some(Dialog::PhotoSearch(view)) if view.loading())
    }
    pub fn show_error(&mut self, error: String) {
        self.error(error);
    }
    fn error(&mut self, error: String) {
        if self.sync_import_active() {
            return;
        }
        self.dialog_focus = None;
        self.dialog = Some(Dialog::Error(error));
    }
    fn show_save_error(&mut self, error: SaveError) {
        if self.sync_import_active() {
            return;
        }
        self.dragging = false;
        // A timer can open the prompt before the next redraw.
        self.hits.clear();
        if let SaveError::Conflict = error
            && let Document::Notes(notes) = &self.document
            && let Some(target) = notes.conflict_target()
        {
            self.conflict_revision = self.conflict_revision.wrapping_add(1);
            self.dialog_focus = None;
            self.dialog = Some(Dialog::SaveConflict(target));
        } else {
            self.error(error.message());
        }
    }

    fn conflict_is_current(&self) -> bool {
        matches!((&self.dialog, &self.document),
            (Some(Dialog::SaveConflict(target)), Document::Notes(notes)) if target.matches(notes))
    }

    pub fn tick(&mut self) -> bool {
        if let Some(job) = &mut self.sync_import {
            // The operation owner is independent of the modal. A timer or
            // external dialog must never discard its terminal receipt.
            let notes = match &mut self.document {
                Document::Notes(notes) => Some(notes.as_mut()),
                Document::Image(_) | Document::Media(_) => None,
            };
            let was_pending = job.pending();
            let changed = job.poll(notes);
            if !matches!(self.dialog, Some(Dialog::SyncImport)) || was_pending != job.pending() {
                self.dialog = Some(Dialog::SyncImport);
                self.dialog_focus = None;
                self.hits.clear();
                return true;
            }
            return changed;
        }
        let mut dirty = self.poll_search();
        dirty |= self.poll_recording();
        if let Some(Dialog::Media(view)) = &mut self.dialog {
            dirty |= view.poll();
        }
        match &mut self.document {
            // The host already polls at a fixed bounded interval. Defer a
            // due write during an active dialog instead of replacing it or
            // retrying on every tick. persist() disarms the deadline on exit.
            Document::Notes(n)
                if self.dialog.is_none() && n.due.is_some_and(|due| Instant::now() >= due) =>
            {
                if let Err(error) = n.save_with_refresh() {
                    n.status = "保存失败；内容仍在编辑器中，请重试或另存为".into();
                    self.show_save_error(error);
                }
                dirty = true;
            }
            Document::Image(v) => dirty = v.poll(),
            Document::Media(view) => dirty |= view.poll(),
            _ => (),
        }
        if let Some(Dialog::ImageMetadata(view)) = &mut self.dialog {
            if matches!(&self.document, Document::Image(v) if v.owns_metadata_view(view)) {
                dirty |= view.poll();
            } else {
                self.dialog = None;
                dirty = true;
            }
        }
        if let Some(Dialog::PhotoSearch(view)) = &mut self.dialog {
            if matches!(&self.document, Document::Image(v) if v.owns_photo_search(view)) {
                dirty |= view.poll();
            } else {
                self.dialog = None;
                dirty = true;
            }
        }
        if let Some(Dialog::SyncPreview(view)) = &mut self.dialog {
            let current = match &self.document {
                Document::Notes(notes) => notes.sync_scope(),
                Document::Image(_) | Document::Media(_) => None,
            };
            dirty |= view.poll(current);
        }
        if Instant::now() >= self.next_blink {
            self.caret = !self.caret;
            self.next_blink = Instant::now() + Duration::from_millis(500);
            // Static previews hide the document's caret. The recording
            // dialog still uses this timer for its elapsed-time label.
            dirty |= self.focused
                && match (&self.dialog, &self.document) {
                    (Some(Dialog::Recording(_)), _) => true,
                    (None, _) if self.reading.is_some() => false,
                    (None, Document::Notes(n)) if self.focus == Focus::Editor => {
                        self.ime_target() != 0 && n.editor.caret_may_be_visible()
                    }
                    _ => self.ime_target() != 0,
                };
        }
        dirty
    }
    fn sidebar(&self) -> f64 {
        if matches!(&self.document,Document::Notes(n) if n.managed) {
            236. * ui::density()
        } else {
            0.
        }
    }
    fn body(&self) -> Rect {
        let y = if self.reading.is_some() {
            ui::header()
        } else {
            ui::header() + ui::tools() + self.find_height() + self.writing_height()
        };
        Rect::new(0., y, self.size.0, (self.size.1 - y - ui::status()).max(1.))
    }
    fn button(
        &mut self,
        cr: &cairo::Context,
        rect: Rect,
        icon: Icon,
        action: Action,
        label: &str,
        enabled: bool,
    ) {
        if rect.contains(self.pointer.0, self.pointer.1) && enabled {
            ui::rounded(cr, rect, ui::hover());
        }
        let _ = cr.save();
        if !enabled {
            cr.push_group();
        }
        ui::icon(
            cr,
            icon,
            rect.x + (rect.w - 19.2) / 2.,
            rect.y + (rect.h - 19.2) / 2.,
        );
        if !enabled {
            let _ = cr.pop_group_to_source();
            let _ = cr.paint_with_alpha(0.3);
        }
        let _ = cr.restore();
        if enabled {
            self.hits.push(Hit {
                rect,
                action,
                label: label.into(),
            });
        }
    }
    fn text_button(
        &mut self,
        cr: &cairo::Context,
        rect: Rect,
        label: &str,
        action: Action,
        accent: bool,
    ) {
        self.text_button_state(cr, rect, label, Some(action), accent);
    }
    fn text_button_state(
        &mut self,
        cr: &cairo::Context,
        rect: Rect,
        label: &str,
        action: Option<Action>,
        accent: bool,
    ) {
        ui::rounded(
            cr,
            rect,
            if action.is_none() {
                ui::panel()
            } else if accent {
                ui::select()
            } else {
                ui::hover()
            },
        );
        ui::text(
            cr,
            label,
            Rect::new(rect.x + 12., rect.y, rect.w - 20., rect.h),
            13.,
            if action.is_some() {
                ui::text_color()
            } else {
                ui::muted()
            },
        );
        if let Some(action) = action {
            self.hits.push(Hit {
                rect,
                action,
                label: label.into(),
            });
        }
    }
    pub fn draw(&mut self, cr: &cairo::Context, width: f64, height: f64, maximized: bool) {
        let resized = self.size != (width, height);
        self.size = (width, height);
        if self.focus == Focus::Results
            && !matches!(&self.document, Document::Notes(n) if n.painted_refresh())
        {
            let index = self.result_index();
            if resized || index != self.result_index {
                self.reveal_result(index);
            }
        }
        self.hits.clear();
        ui::fill(cr, Rect::new(0., 0., width, height), ui::canvas());
        ui::fill(cr, Rect::new(0., 0., width, ui::header()), ui::panel());
        let notes = !matches!(self.document, Document::Image(_));
        ui::icon(
            cr,
            if notes { Icon::Notes } else { Icon::Image },
            20.,
            (ui::header() - 20.) / 2.,
        );
        ui::text(
            cr,
            if notes {
                "JWM 备忘录"
            } else {
                "JWM 图片查看器"
            },
            Rect::new(
                50.,
                0.,
                if notes && width < 760. { 112. } else { 170. },
                ui::header(),
            ),
            14.,
            ui::text_color(),
        );
        let title = match &self.document {
            Document::Notes(n) => n.title(),
            Document::Media(view) => media::title(view),
            Document::Image(v) => v.title(),
        };
        let mut right = width - 128.;
        if matches!(self.document, Document::Notes(_)) {
            right -= 108.;
            self.text_button(
                cr,
                Rect::new(right, (ui::header() - 32.) / 2., 100., 32.),
                if self.reading.is_some() {
                    "返回 · F8"
                } else {
                    "阅读 · F8"
                },
                Action::ToggleReading,
                self.reading.is_some(),
            );
            if self.reading.is_none() && self.markdown_source() {
                right -= 78.;
                self.text_button(
                    cr,
                    Rect::new(right, (ui::header() - 32.) / 2., 70., 32.),
                    "格式",
                    Action::ToggleFormatBar,
                    self.format_bar,
                );
            }
        }
        let title_start = if notes && width < 760. { 170. } else { 230. };
        ui::text(
            cr,
            &title,
            Rect::new(
                title_start,
                0.,
                (right - title_start - 12.).max(1.),
                ui::header(),
            ),
            13.,
            ui::muted(),
        );
        for (offset, icon, action, label) in [
            (118., Icon::Minimize, Action::Minimize, "最小化"),
            (
                80.,
                if maximized {
                    Icon::Restore
                } else {
                    Icon::Maximize
                },
                Action::Maximize,
                "最大化 / 还原",
            ),
            (42., Icon::Close, Action::Close, "关闭 (Ctrl+W)"),
        ] {
            self.button(
                cr,
                Rect::new(width - offset, (ui::header() - 32.) / 2., 32., 32.),
                icon,
                action,
                label,
                true,
            );
        }
        ui::fill(cr, Rect::new(0., ui::header(), width, 1.), ui::line());
        if self.reading.is_some() {
            self.draw_reading(cr);
            self.draw_footer(cr, width, height);
            return;
        }
        let mut tools = vec![(Icon::Folder, Action::Open, "打开 (Ctrl+O)", true)];
        match &self.document {
            Document::Notes(n) => {
                tools.extend([
                    (
                        Icon::New,
                        if n.managed {
                            Action::CreateMenu
                        } else {
                            Action::New
                        },
                        "新建备忘录 (Ctrl+N)",
                        true,
                    ),
                    (
                        Icon::Save,
                        Action::Save,
                        "保存 (Ctrl+S)",
                        n.document.is_some(),
                    ),
                    (
                        Icon::Export,
                        Action::SaveAs(false),
                        "导出 / 另存为 (Ctrl+Shift+S)",
                        true,
                    ),
                ]);
                if n.managed {
                    tools.push((Icon::Trash, Action::Trash, "移至废纸篓", true));
                }
            }
            Document::Media(_) => (),
            Document::Image(v) => {
                let loaded = v.has_navigation_source() && !v.gallery.grid;
                let multiple = v.paths.len() > 1;
                tools.extend([
                    (Icon::Previous, Action::Previous, "上一张 (←)", multiple),
                    (Icon::Next, Action::Next, "下一张 (→)", multiple),
                    (
                        Icon::ZoomOut,
                        Action::ZoomOut,
                        "缩小 (- / Ctrl+滚轮)",
                        loaded,
                    ),
                    (Icon::ZoomIn, Action::ZoomIn, "放大 (+ / Ctrl+滚轮)", loaded),
                    (Icon::Actual, Action::Actual, "原始大小 (1)", loaded),
                    (
                        Icon::Fit,
                        Action::Fit,
                        "适应窗口 (F)",
                        loaded && v.can_request_fit(),
                    ),
                    (Icon::Rotate, Action::Rotate, "顺时针旋转 (R)", loaded),
                    (
                        Icon::Crop,
                        Action::Crop,
                        if v.cropping() {
                            "取消裁剪 (Esc)"
                        } else {
                            "裁剪 (C)"
                        },
                        loaded && v.can_crop(),
                    ),
                    (Icon::Fullscreen, Action::Fullscreen, "全屏 (F11)", true),
                    (
                        Icon::Gallery,
                        Action::Gallery,
                        if v.gallery.grid {
                            "返回图片 (G)"
                        } else {
                            "图片网格 (G)"
                        },
                        !v.paths.is_empty(),
                    ),
                    (
                        Icon::Filmstrip,
                        Action::Filmstrip,
                        if v.gallery.strip {
                            "隐藏胶片栏 (T)"
                        } else {
                            "显示胶片栏 (T)"
                        },
                        !v.paths.is_empty() && !v.gallery.grid,
                    ),
                    (
                        Icon::FlipHorizontal,
                        Action::Mirror(true),
                        "水平翻转 (H)",
                        loaded,
                    ),
                    (
                        Icon::FlipVertical,
                        Action::Mirror(false),
                        "垂直翻转 (V)",
                        loaded,
                    ),
                ]);
                if v.cropping() && !v.gallery.grid {
                    tools.push((
                        Icon::Export,
                        Action::ExportCrop,
                        if v.picture_capture() {
                            "发送图片引用 (Enter)"
                        } else {
                            "另存裁剪 PNG (Enter)"
                        },
                        v.can_export_crop(),
                    ));
                }
                tools.push((
                    Icon::Information,
                    Action::ImageMetadata,
                    "图片信息 (I)",
                    v.can_inspect_image(),
                ));
            }
        }
        if matches!(&self.document, Document::Image(viewer) if viewer.picture_capture()) {
            tools.retain(|(_, action, _, _)| {
                matches!(
                    action,
                    Action::ZoomIn
                        | Action::ZoomOut
                        | Action::Fit
                        | Action::Actual
                        | Action::Crop
                        | Action::ExportCrop
                        | Action::Fullscreen
                )
            });
        }
        for (i, (icon, action, label, enabled)) in tools.into_iter().enumerate() {
            self.button(
                cr,
                Rect::new(
                    12. + i as f64 * 38.,
                    ui::header() + (ui::tools() - 32.) / 2.,
                    32.,
                    32.,
                ),
                icon,
                action,
                label,
                enabled,
            );
        }
        if let Document::Media(view) = &self.document {
            let buttons = media::controls(view);
            self.draw_media_buttons(cr, 58., ui::header() + (ui::tools() - 32.) / 2., &buttons);
        }
        if let Document::Notes(n) = &self.document {
            let managed = n.managed;
            let split = n.preview.enabled;
            let code = n.editor.monospace;
            let format = n.preview.format;
            let name = if format == crate::preview::Format::Markdown {
                "MD"
            } else {
                format.title()
            };
            let label = if split {
                format!("关闭 {name} 预览")
            } else {
                format!("{name} 预览")
            };
            if !managed {
                self.button(
                    cr,
                    Rect::new(164., ui::header() + (ui::tools() - 32.) / 2., 32., 32.),
                    Icon::Reload,
                    Action::ReloadExternal,
                    "从磁盘重新载入 (F5)",
                    true,
                );
            }
            // Compact windows keep the primary controls. All actions remain in Ctrl+K.
            let mut x = 212.;
            let mut add = |label: &str, w: f64, action, selected| {
                if x + w <= width - 8. {
                    self.text_button(
                        cr,
                        Rect::new(x, ui::header() + 6., w, ui::tools() - 12.),
                        label,
                        action,
                        selected,
                    );
                }
                x += w + 8.;
            };
            add(
                &label,
                if managed { 116. } else { 160. },
                Action::TogglePreview,
                split,
            );
            if managed {
                add("插入附件", 86., Action::Attach, false);
                add("录音", 66., Action::RecordVoice, false);
                add("打开链接", 88., Action::FollowLink, false);
                add("刷新列表 F5", 110., Action::RefreshNotebook, false);
                add("反向链接", 88., Action::Backlinks, false);
                add("版本历史", 88., Action::History, false);
                add("查找替换", 92., Action::FindReplace, false);
                add("大纲", 68., Action::Outline, false);
            } else {
                add("查找 Ctrl+F", 108., Action::Find, false);
                add(
                    if code { "主题正文" } else { "等宽代码" },
                    100.,
                    Action::ToggleCodeView,
                    false,
                );
                add("大纲", 68., Action::Outline, false);
                add("替换 Ctrl+H", 111., Action::FindReplace, false);
                if format == crate::preview::Format::Markdown {
                    add("打开链接", 96., Action::FollowLink, false);
                }
            }
        }
        self.draw_find_bar(cr, width);
        self.draw_writing_bar(cr, width);
        let body = self.body();
        let sidebar = self.sidebar();
        match &mut self.document {
            Document::Notes(n) => {
                ui::fill(cr, body, ui::panel());
                if n.managed {
                    ui::fill(cr, Rect::new(sidebar - 1., body.y, 1., body.h), ui::line());
                    ui::rounded(
                        cr,
                        Rect::new(12., body.y + 12., sidebar - 24., 36.),
                        ui::canvas(),
                    );
                    let search = Rect::new(20., body.y + 20., sidebar - 40., 22.);
                    n.search.draw(
                        cr,
                        search,
                        self.dialog.is_none() && self.focus == Focus::Search,
                        self.caret,
                        false,
                    );
                    if n.search.text.is_empty() && self.focus != Focus::Search {
                        ui::text(cr, "搜索备忘录 (Ctrl+F)", search, 13., ui::muted());
                    }
                    self.hits.push(Hit {
                        rect: Rect::new(12., body.y + 12., sidebar - 24., 36.),
                        action: Action::Search,
                        label: String::new(),
                    });
                    let _ = cr.save();
                    cr.rectangle(0., body.y + 60., sidebar, body.h - 60.);
                    cr.clip();
                    let keep_painted = n.painted_refresh();
                    if n.search_pending() && !keep_painted {
                        let provisional = n.provisional_titles();
                        if !provisional.is_empty() {
                            n.trace_visible_search_preview();
                        }
                        ui::text(
                            cr,
                            if provisional.is_empty() {
                                "正在搜索…"
                            } else {
                                "预览 · 正在核对…"
                            },
                            Rect::new(20., body.y + 60., sidebar - 40., 32.),
                            13.,
                            ui::muted(),
                        );
                        // These labels never become hit targets, keyboard or
                        // accessibility result nodes. Only final rows may open.
                        for (index, title) in provisional.iter().enumerate() {
                            let y = body.y + 92. + index as f64 * 44.;
                            if y >= body.y + body.h {
                                break;
                            }
                            ui::text(
                                cr,
                                title,
                                Rect::new(20., y, sidebar - 40., 40.),
                                14.,
                                ui::muted(),
                            );
                        }
                    }
                    let generation = n.current_rows();
                    let rows = if generation.is_some() || keep_painted {
                        n.rows.as_slice()
                    } else {
                        &[]
                    };
                    let visible =
                        notes_visible_row_range(rows.len(), body.y, body.h, n.list_scroll);
                    for (offset, (path, title)) in rows[visible.clone()].iter().enumerate() {
                        let i = visible.start + offset;
                        let rect = Rect::new(
                            8.,
                            body.y + 60. + i as f64 * 48. - n.list_scroll,
                            sidebar - 16.,
                            44.,
                        );
                        if rect.y + rect.h <= body.y + 60. || rect.y >= body.y + body.h {
                            continue;
                        }
                        let selected = if self.focus == Focus::Results {
                            self.result_path.as_ref() == Some(path)
                        } else {
                            n.document.as_ref().and_then(|d| d.file.path()).as_ref() == Some(path)
                        };
                        let hit = generation.zip(notes_visible_hit_rect(rect, body));
                        if selected {
                            ui::rounded(cr, rect, ui::select());
                        } else if hit.is_some_and(|(_, bounds)| {
                            bounds.contains(self.pointer.0, self.pointer.1)
                        }) {
                            ui::rounded(cr, rect, ui::hover());
                        }
                        ui::text(
                            cr,
                            title,
                            Rect::new(rect.x + 12., rect.y, rect.w - 24., rect.h),
                            14.,
                            ui::text_color(),
                        );
                        if let Some((generation, hit_rect)) = hit {
                            self.hits.push(Hit {
                                rect: hit_rect,
                                action: Action::Note(path.clone(), generation),
                                label: title.clone(),
                            });
                        }
                    }
                    let _ = cr.restore();
                }
                let split = if n.preview.enabled {
                    self.split.divider(sidebar, body.w)
                } else {
                    body.w
                };
                let edit = Rect::new(
                    sidebar + 24.,
                    body.y + 24.,
                    (split - sidebar - 48.).max(1.),
                    (body.h - 48.).max(1.),
                );
                n.editor.highlight_selection =
                    n.find.enabled && self.focus.in_find() && n.find.has_current_match(&n.editor);
                n.editor.draw(
                    cr,
                    edit,
                    self.dialog.is_none() && self.focus == Focus::Editor && self.focused,
                    self.caret,
                    true,
                );
                self.hits.push(Hit {
                    rect: Rect::new(sidebar, body.y, split - sidebar, body.h),
                    action: Action::Edit,
                    label: String::new(),
                });
                if n.preview.enabled {
                    let divider =
                        if self.focus == Focus::Preview && self.focused && self.dialog.is_none() {
                            ui::accent()
                        } else {
                            ui::line()
                        };
                    let handle = self.split.handle(body, sidebar);
                    let active = self.dialog.is_none()
                        && (self.split.dragging()
                            || handle.contains(self.pointer.0, self.pointer.1));
                    let divider = if active { ui::accent() } else { divider };
                    ui::fill(cr, Rect::new(split, body.y, 1., body.h), divider);
                    ui::rounded(
                        cr,
                        Rect::new(split - 1.5, body.y + body.h / 2. - 16., 4., 32.),
                        if active { divider } else { ui::muted() },
                    );
                    ui::text(
                        cr,
                        &format!(
                            "{} · {}",
                            n.preview.format.title(),
                            if n.preview.media_hits().is_empty() {
                                "只读 / 无网络"
                            } else {
                                "单击媒体查看 · 拖动分隔线调整宽度"
                            }
                        ),
                        Rect::new(split + 20., body.y, (body.w - split - 40.).max(1.), 30.),
                        12.,
                        ui::muted(),
                    );
                    n.preview.draw(
                        cr,
                        Rect::new(
                            split + 24.,
                            body.y + 38.,
                            (body.w - split - 48.).max(1.),
                            (body.h - 54.).max(1.),
                        ),
                        &n.editor.text,
                        n.editor.revision,
                    );
                    self.hits.push(Hit {
                        rect: Rect::new(split, body.y, body.w - split, body.h),
                        action: Action::Preview,
                        label: String::new(),
                    });
                    writing::preview_hits(&mut self.hits, n);
                }
            }
            Document::Media(view) => {
                view.draw(cr, body);
                if let Some(rect) = view.timeline_rect(body) {
                    self.hits.push(media::timeline(rect, self.media_revision));
                }
            }
            Document::Image(v) => {
                let count = v.paths.len();
                let gallery_area = if v.gallery.grid {
                    Some(body)
                } else {
                    v.gallery.strip_area(body, count)
                };
                let photo_area = v.gallery.photo_area(body, count);
                if v.gallery.grid {
                    v.status = format!(
                        "图片网格 · {} / {} · Enter 打开 · Esc 返回",
                        (v.gallery.cursor + 1).min(count),
                        count
                    );
                } else {
                    let body = photo_area;
                    v.set_device_scale(cr.target().device_scale().0);
                    v.clamp_pan(body.w, body.h);
                    if let Some(transform) = v.image_transform(body) {
                        let (w, h) = v.dimensions();
                        let _ = cr.save();
                        cr.rectangle(body.x, body.y, body.w, body.h);
                        cr.clip();
                        cr.transform(transform);
                        v.paint_image(cr, body, transform);
                        let _ = cr.restore();
                        v.draw_crop(cr, body, &transform);
                        v.status = v.crop_status().unwrap_or_else(|| {
                            format!(
                                "{}  ·  {} × {}  ·  {}  ·  {}",
                                v.collection_status(),
                                w as u32,
                                h as u32,
                                if v.fit {
                                    "适应窗口".into()
                                } else {
                                    format!("{:.0}%", v.zoom * 100.)
                                },
                                v.paths[v.index].display()
                            )
                        });
                    } else {
                        let layout = ui::layout(cr, &v.message, 14., (width - 100.).max(1.), true);
                        layout.set_alignment(pango::Alignment::Center);
                        ui::color(cr, ui::muted());
                        cr.move_to(50., body.y + (body.h - layout.pixel_size().1 as f64) / 2.);
                        pangocairo::functions::show_layout(cr, &layout);
                    }
                }
                if let Some(area) = gallery_area {
                    for cell in v.gallery.draw(cr, area, &v.paths, v.index, self.pointer) {
                        let path = v.paths[cell.index].clone();
                        self.hits.push(Hit {
                            rect: cell.area,
                            label: path
                                .file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                                .unwrap_or_default(),
                            action: Action::ImageTile(cell.index, path),
                        });
                    }
                } else {
                    v.gallery.hide();
                }
            }
        }
        self.draw_footer(cr, width, height);
    }

    fn draw_footer(&mut self, cr: &cairo::Context, width: f64, height: f64) {
        ui::fill(
            cr,
            Rect::new(0., height - ui::status(), width, ui::status()),
            ui::panel(),
        );
        ui::fill(
            cr,
            Rect::new(0., height - ui::status(), width, 1.),
            ui::line(),
        );
        let status = match &mut self.document {
            Document::Notes(n) if self.reading.is_some() => format!(
                "{} · 阅读模式 · ↑ ↓ 滚动 · Esc 或 F8 返回",
                n.preview.format.title()
            ),
            Document::Notes(n) => n.editor_status(),
            Document::Media(view) if view.is_playable() => {
                "空格 播放 / 暂停 · ← → 前后 5 秒 · S 停止 · Ctrl+O 打开".into()
            }
            Document::Media(view) => format!(
                "图片 · {:.0}% · 滚轮缩放 · 0 适应窗口 · Ctrl+O 打开",
                view.zoom() * 100.
            ),
            Document::Image(v) => v.status.clone(),
        };
        let tooltip = self
            .hits
            .iter()
            .find(|h| h.rect.contains(self.pointer.0, self.pointer.1) && !h.label.is_empty())
            .map(|h| h.label.as_str())
            .unwrap_or(&status);
        ui::text(
            cr,
            tooltip,
            Rect::new(16., height - ui::status(), width - 32., ui::status()),
            12.,
            ui::muted(),
        );
        if self.dialog.is_some() {
            self.draw_dialog(cr);
            if let Some(action) = self
                .dialog_focus
                .and_then(|i| self.dialog_actions().get(i).cloned())
                && let Some(hit) = self.hits.iter().find(|h| h.action == action)
            {
                ui::color(cr, ui::accent());
                cr.set_line_width(2.);
                cr.rectangle(hit.rect.x, hit.rect.y, hit.rect.w, hit.rect.h);
                let _ = cr.stroke();
            }
        }
    }
    fn picker_rows(&self) -> usize {
        let height = (self.size.1 - 48.).min(480.);
        ((height - 170.) / 32.).max(0.) as usize
    }

    fn dialog_rect(&self) -> Rect {
        let w = (self.size.0 - 48.).min(640.);
        let h = if matches!(&self.dialog, Some(Dialog::Palette(view)) if matches!(view.catalog, palette::Catalog::LineJump(_)))
        {
            (self.size.1 - 32.).min(212.)
        } else if matches!(&self.dialog, Some(Dialog::SyncPreview(view)) if view.offers_mode())
            || matches!(
                self.dialog,
                Some(
                    Dialog::Picker(_)
                        | Dialog::History(_)
                        | Dialog::Attachment(_)
                        | Dialog::Media(_)
                        | Dialog::Capture(_)
                        | Dialog::Palette(_)
                        | Dialog::ImageMetadata(_)
                        | Dialog::PhotoSearch(_)
                )
            )
        {
            (self.size.1 - 48.).min(480.)
        } else {
            300_f64.min(self.size.1 - 32.)
        };
        Rect::new((self.size.0 - w) / 2., (self.size.1 - h) / 2., w, h)
    }

    fn picker_list_rect(&self, rows: usize) -> Rect {
        let r = self.dialog_rect();
        Rect::new(r.x + 24., r.y + 102., r.w - 48., rows as f64 * 32.)
    }

    fn draw_dialog(&mut self, cr: &cairo::Context) {
        self.hits.clear();
        cr.set_source_rgba(0., 0., 0., 0.65);
        let _ = cr.paint();
        let r = self.dialog_rect();
        let rows = self.picker_rows();
        let list = self.picker_list_rect(rows);
        ui::rounded(cr, r, ui::panel());
        let dialog = self.dialog.take().unwrap();
        match dialog {
            Dialog::Picker(mut picker) => {
                picker.offset = picker.offset.min(picker.entries.len().saturating_sub(rows));
                let title = picker.mode.title();
                let built_in = matches!(picker.mode, PickerMode::Template);
                let heading_width = r.w - if built_in { 244. } else { 48. };
                ui::text(
                    cr,
                    title,
                    Rect::new(r.x + 24., r.y + 12., heading_width, 32.),
                    16.,
                    ui::text_color(),
                );
                if built_in {
                    for (index, template) in EvidenceTemplate::ALL.into_iter().enumerate() {
                        self.text_button(
                            cr,
                            Rect::new(r.x + r.w - 220. + 100. * index as f64, r.y + 12., 92., 32.),
                            template.label(),
                            Action::EvidenceTemplate(template),
                            false,
                        );
                    }
                }
                let field = Rect::new(r.x + 20., r.y + 56., r.w - 40., 38.);
                ui::rounded(cr, field, ui::canvas());
                self.hits.push(Hit {
                    rect: field,
                    action: Action::PickerPath,
                    label: String::new(),
                });
                picker.path.draw(
                    cr,
                    Rect::new(r.x + 30., r.y + 64., r.w - 60., 24.),
                    self.dialog_focus.is_none(),
                    self.caret,
                    false,
                );
                let list_focused = self.dialog_focus == Some(PICKER_LIST_FOCUS);
                for (i, path) in picker
                    .entries
                    .iter()
                    .skip(picker.offset)
                    .take(rows)
                    .enumerate()
                {
                    let rect = Rect::new(list.x, list.y + i as f64 * 32., list.w, 30.);
                    if rect.contains(self.pointer.0, self.pointer.1) {
                        ui::rounded(cr, rect, ui::hover());
                    }
                    let label = format!(
                        "{}{}",
                        if path.is_dir() { "▸  " } else { "    " },
                        path.file_name().unwrap_or_default().to_string_lossy()
                    );
                    ui::text(cr, &label, rect, 13., ui::text_color());
                    if list_focused && picker.selected == Some(picker.offset + i) {
                        ui::color(cr, ui::accent());
                        cr.set_line_width(2.);
                        cr.rectangle(rect.x + 1., rect.y + 1., rect.w - 2., rect.h - 2.);
                        let _ = cr.stroke();
                    }
                    self.hits.push(Hit {
                        rect,
                        action: Action::Entry(path.clone()),
                        label,
                    });
                }
                self.text_button(
                    cr,
                    Rect::new(r.x + 24., r.y + r.h - 52., 100., 32.),
                    "上级目录",
                    Action::Parent,
                    false,
                );
                self.text_button(
                    cr,
                    Rect::new(r.x + r.w - 204., r.y + r.h - 52., 80., 32.),
                    "取消",
                    Action::Cancel,
                    false,
                );
                self.text_button(
                    cr,
                    Rect::new(r.x + r.w - 112., r.y + r.h - 52., 88., 32.),
                    if matches!(picker.mode, PickerMode::Save(_) | PickerMode::CropExport) {
                        "保存"
                    } else {
                        "打开"
                    },
                    Action::Accept,
                    true,
                );
                self.dialog = Some(Dialog::Picker(picker));
            }
            Dialog::Palette(mut view) => {
                self.draw_palette(cr, r, &mut view);
                self.dialog = Some(Dialog::Palette(view));
            }
            Dialog::Capture(mut view) => {
                ui::text(
                    cr,
                    "快速记录",
                    Rect::new(r.x + 24., r.y + 16., r.w - 48., 32.),
                    17.,
                    ui::text_color(),
                );
                ui::text(
                    cr,
                    view.error
                        .as_deref()
                        .unwrap_or("Ctrl+Enter 保存为独立笔记，当前笔记保持打开。"),
                    Rect::new(r.x + 24., r.y + 52., r.w - 48., 28.),
                    13.,
                    ui::muted(),
                );
                let area = Rect::new(r.x + 24., r.y + 88., r.w - 48., r.h - 160.);
                ui::rounded(cr, area, ui::canvas());
                view.editor.draw(
                    cr,
                    Rect::new(area.x + 8., area.y + 8., area.w - 16., area.h - 16.),
                    self.dialog_focus.is_none(),
                    self.caret,
                    true,
                );
                self.hits.push(Hit {
                    rect: area,
                    action: Action::CaptureField,
                    label: "快速记录内容".into(),
                });
                self.text_button(
                    cr,
                    Rect::new(r.x + r.w - 216., r.y + r.h - 52., 88., 32.),
                    "取消",
                    Action::Cancel,
                    false,
                );
                self.text_button(
                    cr,
                    Rect::new(r.x + r.w - 112., r.y + r.h - 52., 88., 32.),
                    "保存记录",
                    Action::SaveCapture,
                    true,
                );
                self.dialog = Some(Dialog::Capture(view));
            }
            Dialog::Media(view) => {
                self.draw_media_dialog(cr, r, &view);
                self.dialog = Some(Dialog::Media(view));
            }
            Dialog::Recording(recording) => {
                self.draw_recording_dialog(cr, r, &recording);
                self.dialog = Some(Dialog::Recording(recording));
            }
            Dialog::Attachment(preview) => {
                ui::text(
                    cr,
                    "只读附件预览",
                    Rect::new(r.x + 24., r.y + 16., r.w - 48., 32.),
                    17.,
                    ui::text_color(),
                );
                let heading = ui::layout(cr, &preview.title, 14., r.w - 48., false);
                heading.set_ellipsize(pango::EllipsizeMode::End);
                ui::color(cr, ui::text_color());
                cr.move_to(r.x + 24., r.y + 52.);
                pangocairo::functions::show_layout(cr, &heading);
                ui::text(
                    cr,
                    &format!("{} B · SHA-256 {}", preview.bytes, preview.digest),
                    Rect::new(r.x + 24., r.y + 84., r.w - 48., 28.),
                    11.,
                    ui::muted(),
                );
                let layout = ui::layout(cr, &preview.body, 13., r.w - 48., true);
                layout.set_height(((r.h - 192.).max(24.) * pango::SCALE as f64) as i32);
                layout.set_ellipsize(pango::EllipsizeMode::End);
                ui::color(cr, ui::text_color());
                cr.move_to(r.x + 24., r.y + 124.);
                pangocairo::functions::show_layout(cr, &layout);
                self.text_button(
                    cr,
                    Rect::new(r.x + r.w - 112., r.y + r.h - 52., 88., 32.),
                    "关闭",
                    Action::Cancel,
                    true,
                );
                self.dialog = Some(Dialog::Attachment(preview));
            }
            Dialog::ImageMetadata(view) => {
                ui::text(
                    cr,
                    "图片信息",
                    Rect::new(r.x + 24., r.y + 16., r.w - 48., 32.),
                    17.,
                    ui::text_color(),
                );
                let filename = ui::layout(cr, &view.title, 14., r.w - 48., false);
                filename.set_ellipsize(pango::EllipsizeMode::End);
                ui::color(cr, ui::text_color());
                cr.move_to(r.x + 24., r.y + 51.);
                pangocairo::functions::show_layout(cr, &filename);
                let details = ui::layout(cr, &view.details, 14., r.w - 48., true);
                details.set_height(((r.h - 139.).max(24.) * pango::SCALE as f64) as i32);
                details.set_ellipsize(pango::EllipsizeMode::End);
                ui::color(cr, ui::muted());
                cr.move_to(r.x + 24., r.y + 85.);
                pangocairo::functions::show_layout(cr, &details);
                self.text_button(
                    cr,
                    Rect::new(r.x + r.w - 112., r.y + r.h - 52., 88., 32.),
                    "关闭",
                    Action::Cancel,
                    true,
                );
                self.dialog = Some(Dialog::ImageMetadata(view));
            }
            Dialog::PhotoSearch(mut view) => {
                self.draw_photo_search(cr, r, &mut view);
                self.dialog = Some(Dialog::PhotoSearch(view));
            }
            Dialog::History(view) => {
                ui::text(
                    cr,
                    "版本历史",
                    Rect::new(r.x + 24., r.y + 16., r.w - 48., 32.),
                    17.,
                    ui::text_color(),
                );
                ui::text(
                    cr,
                    "↑↓浏览 · Enter恢复；自动备份当前内容，保留文档 ID。",
                    Rect::new(r.x + 24., r.y + 52., r.w - 48., 28.),
                    13.,
                    ui::muted(),
                );
                for index in view.offset..(view.offset + 4).min(view.versions.len()) {
                    let rectangle = Rect::new(
                        r.x + 24.,
                        r.y + 88. + (index - view.offset) as f64 * 32.,
                        r.w - 48.,
                        30.,
                    );
                    if index == view.selected {
                        ui::rounded(cr, rectangle, ui::select());
                    }
                    ui::text(
                        cr,
                        &view.label(index),
                        Rect::new(rectangle.x + 8., rectangle.y + 3., rectangle.w - 16., 24.),
                        13.,
                        ui::text_color(),
                    );
                    self.hits.push(Hit {
                        rect: rectangle,
                        action: Action::HistoryPick(index),
                        label: "查看历史版本".into(),
                    });
                }
                let preview = if view.versions.is_empty() {
                    "还没有较早版本。正常保存后会保留本地历史。"
                } else {
                    &view.preview
                };
                let layout = ui::layout(cr, preview, 13., r.w - 48., true);
                layout.set_height(((r.h - 300.).max(20.) * pango::SCALE as f64) as i32);
                layout.set_ellipsize(pango::EllipsizeMode::End);
                ui::color(cr, ui::text_color());
                cr.move_to(r.x + 24., r.y + 232.);
                pangocairo::functions::show_layout(cr, &layout);
                self.text_button(
                    cr,
                    Rect::new(r.x + r.w - 216., r.y + r.h - 52., 88., 32.),
                    "取消",
                    Action::Cancel,
                    false,
                );
                if !view.versions.is_empty() {
                    self.text_button(
                        cr,
                        Rect::new(r.x + r.w - 112., r.y + r.h - 52., 88., 32.),
                        "恢复",
                        Action::HistoryRestore(view.selected),
                        true,
                    );
                }
                self.dialog = Some(Dialog::History(view));
            }
            dialog => {
                let import_message = self
                    .sync_import
                    .as_ref()
                    .map(|job| job.message().to_owned());
                let (title, message) = match &dialog {
                    Dialog::Error(e) => ("操作未完成", e.as_str()),
                    Dialog::SyncPreview(view) => (view.title(), view.message()),
                    Dialog::SyncImport => (
                        sync_import::TITLE,
                        import_message.as_deref().unwrap_or("导入状态未知。"),
                    ),
                    Dialog::CreateMenu => (
                        "新建笔记",
                        "空白 Ctrl+N · 日记 Ctrl+Shift+D · 模板 Ctrl+Shift+T · 快速记录 Ctrl+Shift+Q",
                    ),
                    Dialog::SaveConflict(_) => (CONFLICT_TITLE, CONFLICT_DESCRIPTION),
                    Dialog::Unsaved => (
                        "保存当前修改？",
                        "当前内容尚未保存。可以保存、另存为，或放弃修改。",
                    ),
                    Dialog::Trash => ("移至废纸篓？", "可以从系统废纸篓恢复此备忘录。"),
                    Dialog::Overwrite(_, _) => {
                        ("替换现有文件？", "目标文件已存在，保存将替换其内容。")
                    }
                    _ => unreachable!(),
                };
                ui::text(
                    cr,
                    title,
                    Rect::new(r.x + 24., r.y + 16., r.w - 48., 36.),
                    17.,
                    ui::text_color(),
                );
                if matches!(&dialog, Dialog::SyncPreview(view) if view.has_offers_receipt()) {
                    // Give every returned row its own visible line, even at
                    // the minimum window size. Never let a long path wrap
                    // and hide a later offer or the omitted-count warning.
                    let lines: Vec<_> = message.lines().collect();
                    let height = (r.h - 124.).max(1.) / lines.len().max(1) as f64;
                    let rows = match &dialog {
                        Dialog::SyncPreview(view) => sync_rows(view),
                        _ => vec![],
                    };
                    for (i, line) in lines.iter().enumerate() {
                        let rect =
                            Rect::new(r.x + 24., r.y + 56. + i as f64 * height, r.w - 48., height);
                        let _ = cr.save();
                        cr.rectangle(rect.x, rect.y, rect.w, rect.h);
                        cr.clip();
                        if let Some((_, label, action)) =
                            rows.iter().find(|(line, _, _)| *line == i)
                        {
                            self.text_button(cr, rect, label, action.clone(), false);
                        } else if matches!(&dialog, Dialog::SyncPreview(view) if view.viewing_detail())
                        {
                            // Identity details must never be ellipsized by Pango
                            // (including under a large configured font).
                            let layout = ui::layout(cr, line, 12., rect.w, false);
                            layout.set_ellipsize(pango::EllipsizeMode::None);
                            layout.set_width(-1);
                            let (w, h) = layout.pixel_size();
                            let scale = (rect.w / f64::from(w.max(1)))
                                .min(rect.h / f64::from(h.max(1)))
                                .min(1.);
                            ui::color(cr, ui::muted());
                            cr.translate(rect.x, rect.y + (rect.h - f64::from(h) * scale) / 2.);
                            cr.scale(scale, scale);
                            pangocairo::functions::show_layout(cr, &layout);
                        } else {
                            ui::text(cr, line, rect, 12., ui::muted());
                        }
                        let _ = cr.restore();
                    }
                } else {
                    let layout = ui::layout(cr, message, 14., r.w - 48., true);
                    layout.set_height(((r.h - 124.) * pango::SCALE as f64) as i32);
                    layout.set_ellipsize(pango::EllipsizeMode::End);
                    ui::color(cr, ui::muted());
                    cr.move_to(r.x + 24., r.y + 72.);
                    pangocairo::functions::show_layout(cr, &layout);
                }
                let buttons = match &dialog {
                    Dialog::CreateMenu => vec![
                        ("空白笔记", Action::New),
                        ("今日日记", Action::Daily),
                        ("从模板新建", Action::Template),
                        ("快速记录", Action::QuickCapture),
                        ("取消", Action::Cancel),
                    ],
                    Dialog::SaveConflict(_) => CONFLICT_ACTIONS.to_vec(),
                    Dialog::Unsaved => vec![
                        ("取消", Action::Cancel),
                        ("放弃修改", Action::Discard),
                        ("保存", Action::SaveClose),
                        ("另存为", Action::SaveAs(true)),
                    ],
                    Dialog::Trash => vec![
                        ("取消", Action::Cancel),
                        ("移至废纸篓", Action::ConfirmTrash),
                    ],
                    Dialog::Overwrite(path, close) => vec![
                        ("取消", Action::Cancel),
                        ("替换", Action::Overwrite(path.clone(), *close)),
                    ],
                    Dialog::SyncPreview(view) => sync_buttons(view),
                    Dialog::SyncImport => self.sync_import_buttons(),
                    _ => vec![("确定", Action::Cancel)],
                };
                let count = buttons.len();
                for (i, (label, action)) in buttons.into_iter().enumerate() {
                    self.text_button(
                        cr,
                        Rect::new(
                            r.x + r.w - 24. - (count - i) as f64 * 104.,
                            r.y + r.h - 56.,
                            96.,
                            32.,
                        ),
                        label,
                        action,
                        i == count - 1,
                    );
                }
                self.dialog = Some(dialog);
            }
        }
    }
    fn dialog_actions(&self) -> Vec<Action> {
        match &self.dialog {
            Some(Dialog::Picker(p)) => {
                let mut actions = Vec::new();
                if !p.entries.is_empty() {
                    actions.push(Action::PickerList);
                }
                actions.extend([Action::Cancel, Action::Accept, Action::Parent]);
                if matches!(p.mode, PickerMode::Template) {
                    actions.extend(
                        EvidenceTemplate::ALL
                            .into_iter()
                            .map(Action::EvidenceTemplate),
                    );
                }
                actions
            }
            Some(Dialog::History(view)) if !view.versions.is_empty() => {
                vec![Action::Cancel, Action::HistoryRestore(view.selected)]
            }
            Some(Dialog::History(_)) => vec![Action::Cancel],
            Some(Dialog::Media(view)) => media::controls(view)
                .into_iter()
                .map(|(_, action, _)| action)
                .chain(std::iter::once(Action::Cancel))
                .collect(),
            Some(Dialog::Recording(recording)) if !recording.finishing() => {
                vec![Action::Cancel, Action::FinishRecording]
            }
            Some(Dialog::Attachment(_) | Dialog::Recording(_)) => {
                vec![Action::Cancel]
            }
            Some(Dialog::ImageMetadata(_)) => vec![Action::Cancel],
            Some(Dialog::PhotoSearch(_)) => vec![Action::Cancel],
            Some(Dialog::Capture(_)) => vec![Action::Cancel, Action::SaveCapture],
            Some(Dialog::Palette(view)) => view
                .action()
                .into_iter()
                .chain(std::iter::once(Action::Cancel))
                .collect(),
            Some(Dialog::CreateMenu) => vec![
                Action::New,
                Action::Daily,
                Action::Template,
                Action::QuickCapture,
                Action::Cancel,
            ],
            Some(Dialog::Unsaved) => vec![
                Action::Cancel,
                Action::Discard,
                Action::SaveClose,
                Action::SaveAs(true),
            ],
            Some(Dialog::Trash) => vec![Action::Cancel, Action::ConfirmTrash],
            Some(Dialog::Overwrite(path, close)) => {
                vec![Action::Cancel, Action::Overwrite(path.clone(), *close)]
            }
            Some(Dialog::Error(_)) => vec![Action::Cancel],
            Some(Dialog::SyncImport) => self
                .sync_import_buttons()
                .into_iter()
                .map(|(_, action)| action)
                .collect(),
            Some(Dialog::SyncPreview(view)) => sync_controls(view)
                .into_iter()
                .map(|(_, action)| action)
                .collect(),
            Some(Dialog::SaveConflict(_)) => CONFLICT_ACTIONS
                .iter()
                .map(|(_, action)| action.clone())
                .collect(),
            None => vec![],
        }
    }
    fn picker(&mut self, mode: PickerMode) {
        self.dialog_focus = None;
        let path = match (&self.document, &mode) {
            (Document::Notes(n), PickerMode::Save(_)) => {
                let source = n.document.as_ref().and_then(|d| d.file.path());
                if !n.managed
                    && n.preview.format != crate::preview::Format::Markdown
                    && let Some(name) = source.as_deref().and_then(Path::file_name)
                {
                    // Preserve compound and extensionless names, e.g. foo.canvas.tsx or MD5SUMS.
                    gio::glib::home_dir().join(name)
                } else {
                    let extension = source
                        .as_ref()
                        .and_then(|path| path.extension())
                        .filter(|extension| {
                            ["md", "markdown"]
                                .iter()
                                .any(|supported| extension.eq_ignore_ascii_case(supported))
                        })
                        .and_then(|extension| extension.to_str())
                        .unwrap_or(if n.managed { "md" } else { "txt" });
                    gio::glib::home_dir().join(format!(
                        "{}.{}",
                        crate::note_title(&n.editor.text).replace(['/', '\\'], "_"),
                        extension
                    ))
                }
            }
            (Document::Notes(n), PickerMode::Template) => n.template_directory(),
            (Document::Notes(n), _) => n
                .document
                .as_ref()
                .and_then(|d| d.file.path())
                .and_then(|p| p.parent().map(Path::to_path_buf))
                .unwrap_or_else(gio::glib::home_dir),
            (Document::Media(view), _) => view
                .path()
                .parent()
                .map(Path::to_owned)
                .unwrap_or_else(gio::glib::home_dir),
            (Document::Image(v), PickerMode::CropExport) => {
                v.crop_destination().unwrap_or_else(gio::glib::home_dir)
            }
            (Document::Image(v), _) => v
                .paths
                .get(v.index)
                .and_then(|p| p.parent().map(Path::to_path_buf))
                .unwrap_or_else(gio::glib::home_dir),
        };
        let mut picker = Picker {
            mode,
            path: Editor::default(),
            exact_path: None,
            entries: vec![],
            offset: 0,
            selected: None,
        };
        picker.set_path(path);
        picker.path.select_all();
        picker.refresh();
        self.dialog = Some(Dialog::Picker(Box::new(picker)));
    }
    fn accept_picker(&mut self) {
        let Some(Dialog::Picker(mut picker)) = self.dialog.take() else {
            return;
        };
        let path = picker.resolve();
        if path.is_dir() {
            picker.set_path(path);
            picker.refresh();
            self.dialog = Some(Dialog::Picker(picker));
            return;
        }
        match picker.mode {
            PickerMode::Template => {
                if let Document::Notes(notes) = &mut self.document {
                    match notes.create_from_template(&path) {
                        Ok(()) => self.focus = Focus::Editor,
                        Err(error) => self.error(error),
                    }
                }
            }
            PickerMode::Attachment => {
                if let Document::Notes(notes) = &mut self.document {
                    match notes.attach_file(&path) {
                        Ok(()) => self.focus = Focus::Editor,
                        Err(error) => self.show_save_error(error),
                    }
                }
            }
            PickerMode::VideoCitation => {
                if let Document::Notes(notes) = &mut self.document {
                    match notes.capture_video_citation(path) {
                        Ok(()) => self.focus = Focus::Editor,
                        Err(error) => self.show_save_error(error),
                    }
                }
            }
            PickerMode::SyncPair | PickerMode::SyncOfferPair => {
                let scope = match &self.document {
                    Document::Notes(notes) => notes.sync_scope().cloned(),
                    Document::Image(_) | Document::Media(_) => None,
                };
                let Some(scope) = scope else {
                    self.error("请先打开明确指定的笔记本目录。".into());
                    return;
                };
                if !path.is_absolute()
                    || !path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
                {
                    self.error("请选择配对 JSON 文件。".into());
                    return;
                }
                self.sync_revision = self.sync_revision.wrapping_add(1);
                let start = if matches!(picker.mode, PickerMode::SyncOfferPair) {
                    sync_preview::SyncPreview::start_offers
                } else {
                    sync_preview::SyncPreview::start
                };
                match start(self.sync_revision, scope, gio::glib::home_dir(), path) {
                    Ok(view) => self.dialog = Some(Dialog::SyncPreview(Box::new(view))),
                    Err(error) => self.error(error),
                }
                self.hits.clear();
            }
            PickerMode::PictureCitation => {
                if let Document::Notes(notes) = &mut self.document {
                    match notes.capture_picture_citation(path) {
                        Ok(()) => self.focus = Focus::Editor,
                        Err(error) => self.show_save_error(error),
                    }
                }
            }
            PickerMode::Notes => self.open_notes_path(path),
            PickerMode::Images => {
                if let Document::Image(v) = &mut self.document {
                    v.open(vec![path]);
                }
            }
            PickerMode::CropExport => {
                if let Document::Image(v) = &mut self.document
                    && let Err(error) = v.export_crop(path)
                {
                    self.error(error);
                }
            }
            PickerMode::Save(close) => {
                let same = matches!(&self.document,Document::Notes(n) if n.document.as_ref().and_then(|d|d.file.path()).as_ref()==Some(&path));
                if path.exists() && !same {
                    self.dialog = Some(Dialog::Overwrite(path, close));
                } else {
                    self.effects.push(Effect::SaveAs(path, close));
                }
            }
        }
    }
    pub(crate) fn write_as(&mut self, path: &Path, close: bool, same_document: bool) -> bool {
        if self.sync_import_active() {
            return false;
        }
        let Document::Notes(n) = &mut self.document else {
            return false;
        };
        let result = if same_document {
            n.save()
        } else {
            n.save_as(path)
        };
        if let Err(error) = result {
            self.error(error);
            return false;
        }
        // A notebook export does not discard an unsaved source note.
        if close
            && n.managed
            && let Err(error) = n.save()
        {
            self.error(error);
            return false;
        }
        self.dialog = None;
        close
    }
    pub(crate) fn write_conflict_copy(&mut self, revision: u64, reserved: impl Fn(&Path) -> bool) {
        if self.sync_import_active()
            || revision != self.conflict_revision
            || !self.conflict_is_current()
        {
            return;
        }
        if let Document::Notes(n) = &mut self.document {
            match n.keep_conflict_copy(reserved) {
                Ok(_) => {
                    self.dialog = None;
                    self.focus = Focus::Editor;
                    self.dragging = false;
                }
                Err(error) => self.error(error),
            }
        }
    }

    fn follow_note_link(&mut self) -> Result<(), String> {
        let Document::Notes(notes) = &mut self.document else {
            return Ok(());
        };
        if let Some(id) = notes.excerpt_at_caret() {
            self.effects
                .push(Effect::OpenResearchExcerpt(id.to_owned()));
        } else if notes.open_attachment()? {
            if let Some(preview) = notes.attachment_ready.take() {
                self.show_attachment(preview);
            }
        } else if let Some(media) = notes.open_media_link()? {
            self.show_media(media);
        } else {
            notes.follow_knowledge_link()?;
            self.focus = Focus::Editor;
        }
        Ok(())
    }

    pub(crate) fn sync_import_active(&self) -> bool {
        self.sync_import.is_some()
    }

    fn sync_import_buttons(&self) -> Vec<(&'static str, Action)> {
        self.sync_import.as_ref().map_or_else(Vec::new, |job| {
            if job.pending() {
                vec![("请求取消", Action::SyncImportCancel(job.session))]
            } else {
                vec![("关闭", Action::SyncImportDismiss(job.session))]
            }
        })
    }

    #[cfg(feature = "accessibility")]
    fn sync_dialog_controls(&self) -> Vec<(String, Action)> {
        match &self.dialog {
            Some(Dialog::SyncPreview(view)) => sync_controls(view),
            Some(Dialog::SyncImport) => self
                .sync_import_buttons()
                .into_iter()
                .map(|(label, action)| (label.into(), action))
                .collect(),
            _ => vec![],
        }
    }

    fn confirm_sync_import(&mut self, session: u64, revision: usize) {
        if !self.effects.is_empty() || self.sync_import_active() {
            return;
        }
        if !matches!(&self.dialog, Some(Dialog::SyncPreview(view)) if view.session == session && view.revision() == revision && view.can_confirm())
        {
            return;
        }
        let Document::Notes(notes) = &self.document else {
            return;
        };
        if !notes.sync_import_ready() {
            self.error("请先保存当前草稿并等待其他笔记操作完成，再重新选择导入。".into());
            return;
        }
        let Some(Dialog::SyncPreview(view)) = &mut self.dialog else {
            return;
        };
        let selection = view.take_confirmed(revision);
        let result =
            selection.and_then(|selected| sync_import::SyncImport::start(session, notes, selected));
        match result {
            Ok(job) => {
                self.sync_import = Some(job);
                self.dialog = Some(Dialog::SyncImport);
                self.dragging = false;
                self.dialog_focus = None;
                self.hits.clear();
            }
            Err(error) => self.error(error),
        }
    }

    fn action(&mut self, action: Action) {
        if let Some(job) = &mut self.sync_import {
            let pending = job.pending();
            match action {
                Action::SyncImportCancel(session) if pending && session == job.session => {
                    job.cancel()
                }
                Action::Close if pending => job.cancel(),
                Action::SyncImportDismiss(session) if !pending && session == job.session => {
                    self.sync_import = None;
                    self.dialog = None;
                }
                Action::Close if !pending => {
                    self.sync_import = None;
                    self.dialog = None;
                }
                _ => return,
            }
            self.dialog_focus = None;
            self.hits.clear();
            return;
        }
        if matches!(&self.document, Document::Image(viewer) if viewer.picture_capture()) {
            if !matches!(
                action,
                Action::Minimize
                    | Action::Maximize
                    | Action::Fullscreen
                    | Action::Close
                    | Action::ZoomIn
                    | Action::ZoomOut
                    | Action::Fit
                    | Action::Actual
                    | Action::Crop
                    | Action::ExportCrop
                    | Action::Cancel
                    | Action::Accept
                    | Action::Discard
            ) {
                return;
            }
            if action == Action::ExportCrop {
                let Document::Image(viewer) = &mut self.document else {
                    unreachable!()
                };
                match viewer.send_picture_region() {
                    Ok(()) => self.effects.push(Effect::Close),
                    Err(error) => self.error(error),
                }
                return;
            }
        }
        if let Action::Note(path, generation) = &action
            && !matches!(&self.document, Document::Notes(n)
                if n.current_rows() == Some(*generation) && n.rows.iter().any(|(p, _)| p == path))
        {
            return;
        }
        self.dialog_focus = None;
        if matches!(self.dialog, Some(Dialog::CreateMenu))
            && matches!(
                action,
                Action::New | Action::Daily | Action::Template | Action::QuickCapture
            )
        {
            self.dialog = None;
        }
        match action {
            Action::Minimize => self.effects.push(Effect::Minimize),
            Action::Maximize => self.effects.push(Effect::Maximize),
            Action::Fullscreen => self.effects.push(Effect::Fullscreen),
            Action::Close => {
                if let Document::Notes(n) = &mut self.document
                    && n.dirty
                    && (!n.managed || n.save().is_err())
                {
                    self.dialog = Some(Dialog::Unsaved);
                    return;
                }
                self.effects.push(Effect::Close);
            }
            Action::Open => self.picker(if !matches!(self.document, Document::Image(_)) {
                PickerMode::Notes
            } else {
                PickerMode::Images
            }),
            Action::ExportCrop => {
                if matches!(&self.document, Document::Image(v) if v.can_export_crop() && !v.gallery.grid)
                {
                    self.picker(PickerMode::CropExport);
                }
            }
            Action::ImageMetadata => {
                if let Document::Image(v) = &self.document
                    && v.can_inspect_image()
                {
                    match v.image_metadata() {
                        Ok(view) => {
                            self.dragging = false;
                            self.dialog = Some(Dialog::ImageMetadata(Box::new(view)));
                        }
                        Err(error) => self.error(error),
                    }
                }
            }
            Action::SearchPhotos => {
                if let Document::Image(viewer) = &self.document
                    && viewer.can_search_photos()
                {
                    self.palette_revision = self
                        .palette_revision
                        .checked_add(1)
                        .expect("search sessions exhausted");
                    match viewer.photo_search(self.palette_revision) {
                        Ok(view) => {
                            self.dragging = false;
                            self.dialog = Some(Dialog::PhotoSearch(Box::new(view)));
                        }
                        Err(error) => self.error(error),
                    }
                }
            }
            Action::PhotoSearchField => (),
            Action::PhotoSearchHit(index, session, revision) => {
                if let (Some(Dialog::PhotoSearch(view)), Document::Image(viewer)) =
                    (&self.dialog, &mut self.document)
                    && view.session == session
                    && view.query.revision == revision
                    && viewer.open_photo_search_hit(view, index)
                {
                    self.dialog = None;
                    self.dragging = false;
                }
            }
            Action::Backlinks => {
                if let Document::Notes(notes) = &mut self.document {
                    match notes.show_backlinks() {
                        Ok(()) => {
                            self.focus = Focus::Results;
                            self.result_path = None;
                        }
                        Err(error) => self.error(error),
                    }
                }
            }
            Action::FollowLink => {
                if let Err(error) = self.follow_note_link() {
                    self.error(error);
                }
            }
            Action::Palette | Action::Outline | Action::GoToLine => {
                if matches!(self.dialog, Some(Dialog::Palette(_))) {
                    self.dialog = None;
                } else if self.dialog.is_none() {
                    let catalog = if matches!(action, Action::Outline | Action::GoToLine) {
                        let Document::Notes(notes) = &self.document else {
                            return;
                        };
                        if !notes.editor.preedit.is_empty()
                            || !notes.search.preedit.is_empty()
                            || !notes.find.query.preedit.is_empty()
                            || !notes.find.replacement.preedit.is_empty()
                        {
                            return;
                        }
                        if action == Action::GoToLine {
                            palette::Catalog::LineJump(palette::LineJump::new(&notes.editor.text))
                        } else {
                            match palette::Catalog::document_outline(
                                &notes.editor,
                                notes.preview.format,
                            ) {
                                Ok(catalog) => catalog,
                                Err(message) => return self.error(message),
                            }
                        }
                    } else {
                        palette::Catalog::Commands(palette::catalog(self))
                    };
                    self.palette_revision = self
                        .palette_revision
                        .checked_add(1)
                        .expect("palette sessions exhausted");
                    self.dragging = false;
                    self.hits.clear();
                    self.dialog = Some(Dialog::Palette(Box::new(palette::Palette::new(
                        self,
                        self.palette_revision,
                        catalog,
                    ))));
                }
            }
            Action::CopyBlockLink => {
                if let Document::Notes(notes) = &mut self.document
                    && let Err(error) = notes.copy_block_link()
                {
                    self.error(error);
                }
            }
            Action::PaletteField => (),
            Action::PaletteClear(..) => {
                if let Some(Dialog::Palette(view)) = &mut self.dialog
                    && view.clear_action().as_ref() == Some(&action)
                {
                    view.query.select_all();
                    view.query.insert("");
                    view.refresh();
                    self.caret = true;
                    self.dragging = false;
                }
            }
            Action::PaletteExecute(index, session, revision) => {
                let valid = matches!(&self.dialog,Some(Dialog::Palette(view))if view.session==session&&view.query.revision==revision&&view.query.preedit.is_empty()&&view.matches.contains(&index));
                if !valid {
                    return;
                }
                let Some(Dialog::Palette(view)) = self.dialog.take() else {
                    return;
                };
                if palette::Scope::current(self) != view.scope {
                    self.error("当前文档已改变，请重新打开面板。".into());
                    return;
                }
                match view.catalog {
                    palette::Catalog::Commands(commands) => {
                        let command = commands[index].id.clone();
                        if !palette::catalog(self)
                            .iter()
                            .any(|entry| entry.id == command)
                        {
                            self.error("该命令当前不可用。".into());
                            return;
                        }
                        self.action(command);
                    }
                    palette::Catalog::Outline {
                        source, sections, ..
                    } => self.jump_to_source(&source, sections[index].offset),
                    palette::Catalog::LineJump(jump) => {
                        if let Some(offset) = jump.target {
                            self.jump_to_source(&jump.source, offset);
                        }
                    }
                }
            }
            Action::CreateMenu => self.dialog = Some(Dialog::CreateMenu),
            Action::Daily => {
                if let Document::Notes(notes) = &mut self.document {
                    match notes.daily_note() {
                        Ok(()) => self.focus = Focus::Editor,
                        Err(error) => self.error(error),
                    }
                }
            }
            Action::Template => self.picker(PickerMode::Template),
            Action::EvidenceTemplate(template) => {
                if let Document::Notes(notes) = &mut self.document {
                    self.dialog = None;
                    match notes.create_evidence_note(template) {
                        Ok(()) => self.focus = Focus::Editor,
                        Err(error) => self.error(error),
                    }
                }
            }
            Action::QuickCapture => {
                if let Document::Notes(notes) = &mut self.document {
                    match notes.capture_view() {
                        Ok(view) => self.dialog = Some(Dialog::Capture(Box::new(view))),
                        Err(error) => self.error(error),
                    }
                }
            }
            Action::SaveCapture => {
                if let Some(Dialog::Capture(mut view)) = self.dialog.take()
                    && let Document::Notes(notes) = &mut self.document
                {
                    match notes.save_capture(&view) {
                        Ok(_) => self.focus = Focus::Editor,
                        Err(error) => {
                            view.error = Some(error);
                            self.dialog = Some(Dialog::Capture(view));
                        }
                    }
                }
            }
            Action::CaptureField => (),
            Action::ToggleReading => self.toggle_reading(),
            Action::ToggleFormatBar => {
                if self.markdown_source() && self.reading.is_none() && self.dialog.is_none() {
                    self.format_bar = !self.format_bar;
                    self.dragging = false;
                    self.hits.clear();
                }
            }
            Action::Format(format) => self.apply_format(format),
            Action::ReplaceMatch(all, target) => self.replace_match(all, &target),
            Action::Attach => self.picker(PickerMode::Attachment),
            Action::TogglePlayback
            | Action::MediaStop
            | Action::MediaSkip(_)
            | Action::MediaTimeline(_) => self.media_action(action),
            Action::ZoomIn | Action::ZoomOut | Action::Fit if self.active_media().is_some() => {
                self.media_action(action)
            }
            Action::InlineMedia(revision, offset) => {
                if let Err(error) = self.inline_media(revision, offset) {
                    self.error(error);
                }
            }
            Action::RecordVoice => self.record_voice(),
            Action::FinishRecording => {
                if let Some(Dialog::Recording(recording)) = &mut self.dialog {
                    recording.request_stop();
                    self.hits.clear();
                }
            }
            Action::CaptureVideo => self.picker(PickerMode::VideoCitation),
            Action::CapturePicture => self.picker(PickerMode::PictureCitation),
            Action::SyncPreview => {
                if matches!(&self.document, Document::Notes(notes) if notes.sync_scope().is_some())
                {
                    self.picker(PickerMode::SyncPair);
                }
            }
            Action::SyncOffers => {
                if matches!(&self.document, Document::Notes(notes) if notes.sync_scope().is_some())
                {
                    self.picker(PickerMode::SyncOfferPair);
                }
            }
            Action::History => {
                if let Document::Notes(notes) = &mut self.document {
                    match notes.history_view() {
                        Ok(view) => self.dialog = Some(Dialog::History(Box::new(view))),
                        Err(error) => self.show_save_error(error),
                    }
                }
            }
            Action::HistoryPick(index) => {
                if let Some(Dialog::History(view)) = &mut self.dialog
                    && let Err(error) = view.select(index)
                {
                    self.error(error);
                }
            }
            Action::HistoryRestore(index) => {
                if let Some(Dialog::History(view)) = self.dialog.take() {
                    if index != view.selected {
                        self.dialog = Some(Dialog::History(view));
                        return;
                    }
                    if let Document::Notes(notes) = &mut self.document {
                        match notes.restore_history(&view, index) {
                            Ok(()) => {
                                self.focus = Focus::Editor;
                                self.result_path = None;
                            }
                            Err(error) => self.show_save_error(error),
                        }
                    }
                }
            }
            Action::Save => {
                if let Document::Notes(n) = &mut self.document
                    && let Err(error) = n.save_with_refresh()
                {
                    self.show_save_error(error);
                }
            }
            Action::KeepConflictCopy => {
                if self.conflict_is_current() {
                    self.effects
                        .push(Effect::KeepConflictCopy(self.conflict_revision));
                }
            }
            Action::SaveAs(close) => self.picker(PickerMode::Save(close)),
            Action::SyncPage(session, expected, next) => {
                if let Some(Dialog::SyncPreview(view)) = &mut self.dialog
                    && view.session == session
                {
                    view.turn_page(expected, next);
                    self.dialog_focus = None;
                    self.hits.clear();
                }
            }
            Action::SyncSelect(session, revision, index) => {
                if let Some(Dialog::SyncPreview(view)) = &mut self.dialog
                    && view.session == session
                    && view.select(revision, index)
                {
                    self.dialog_focus = None;
                    self.hits.clear();
                }
            }
            Action::SyncBack(session, revision) => {
                if let Some(Dialog::SyncPreview(view)) = &mut self.dialog
                    && view.session == session
                    && view.back(revision)
                {
                    self.dialog_focus = None;
                    self.hits.clear();
                }
            }
            Action::SyncConfirm(session, revision) => self.confirm_sync_import(session, revision),
            Action::SyncImportCancel(_) | Action::SyncImportDismiss(_) => (),
            Action::SyncDismiss(session) => {
                if matches!(&self.dialog, Some(Dialog::SyncPreview(view)) if view.session == session)
                {
                    self.dialog = None;
                    self.dragging = false;
                }
            }
            Action::Cancel => {
                self.dialog = None;
                self.dragging = false;
            }
            Action::Accept => self.accept_picker(),
            Action::Discard => self.effects.push(Effect::Close),
            Action::SaveClose => {
                if let Document::Notes(n) = &mut self.document {
                    match n.save() {
                        Ok(()) => self.effects.push(Effect::Close),
                        Err(e) => self.error(e),
                    }
                }
            }
            Action::Trash => self.dialog = Some(Dialog::Trash),
            Action::Overwrite(path, close) => self.effects.push(Effect::SaveAs(path, close)),
            Action::Parent => {
                if let Some(Dialog::Picker(p)) = &mut self.dialog {
                    let path = p.resolve();
                    let directory = if path.is_dir() {
                        path
                    } else {
                        path.parent().unwrap_or(Path::new("/")).into()
                    };
                    p.set_path(directory.parent().unwrap_or(Path::new("/")).into());
                    p.refresh();
                }
            }
            Action::Entry(path) => {
                if let Some(Dialog::Picker(p)) = &mut self.dialog {
                    let is_dir = path.is_dir();
                    p.set_path(path);
                    if is_dir {
                        p.refresh();
                    }
                }
            }
            action => {
                let body = self.body();
                let result = match &mut self.document {
                    Document::Notes(n) => match action {
                        Action::New => {
                            if n.managed {
                                self.focus = Focus::Editor;
                                n.new_note()
                            } else {
                                self.effects.push(Effect::Notebook);
                                Ok(())
                            }
                        }
                        Action::ToggleCodeView if !n.managed => {
                            n.editor.toggle_monospace();
                            Ok(())
                        }
                        Action::TogglePreview => {
                            n.preview.enabled = !n.preview.enabled;
                            self.focus = Focus::Editor;
                            n.editor.preedit.clear();
                            n.search.preedit.clear();
                            n.find.query.preedit.clear();
                            n.find.replacement.preedit.clear();
                            self.dragging = false;
                            Ok(())
                        }
                        Action::Preview => {
                            self.focus = Focus::Preview;
                            n.editor.preedit.clear();
                            n.search.preedit.clear();
                            n.find.query.preedit.clear();
                            n.find.replacement.preedit.clear();
                            Ok(())
                        }
                        Action::ConfirmTrash => {
                            self.dialog = None;
                            n.trash().map(|()| {
                                self.focus = Focus::Editor;
                                self.dragging = false;
                            })
                        }
                        Action::FindReplace | Action::ToggleReplace => {
                            if !n.editor.preedit.is_empty()
                                || !n.find.query.preedit.is_empty()
                                || !n.find.replacement.preedit.is_empty()
                                || !n.search.preedit.is_empty()
                            {
                                return;
                            }
                            let seeded =
                                self.focus == Focus::Editor && n.find.use_selection(&n.editor);
                            n.find.replace_enabled =
                                action == Action::FindReplace || !n.find.replace_enabled;
                            n.find.enabled = true;
                            n.find.sync(&mut n.editor);
                            if n.find.replace_enabled
                                && (seeded || self.focus.in_find() && !n.find.query.text.is_empty())
                            {
                                self.focus = Focus::Replace;
                                n.find.replacement.select_all();
                            } else {
                                self.focus = Focus::Find;
                                n.find.query.select_all();
                            }
                            self.dragging = false;
                            self.hits.clear();
                            Ok(())
                        }
                        Action::ReplacementField if n.find.enabled && n.find.replace_enabled => {
                            self.focus = Focus::Replace;
                            Ok(())
                        }
                        Action::Find | Action::FindField => {
                            n.find.enabled = true;
                            self.focus = Focus::Find;
                            n.editor.preedit.clear();
                            n.find.sync(&mut n.editor);
                            if action == Action::Find {
                                n.find.query.select_all();
                            }
                            self.dragging = false;
                            Ok(())
                        }
                        Action::FindSelection => {
                            if !n.managed
                                && self.focus == Focus::Editor
                                && n.find.use_selection(&n.editor)
                            {
                                self.focus = Focus::Find;
                                n.editor.preedit.clear();
                                self.dragging = false;
                            }
                            Ok(())
                        }
                        Action::FindCase | Action::FindWord if n.find.enabled => {
                            if action == Action::FindCase {
                                n.find.toggle_case(&mut n.editor);
                            } else {
                                n.find.toggle_word(&mut n.editor);
                            }
                            if !self.focus.in_find() {
                                self.focus = Focus::Find;
                            }
                            self.dragging = false;
                            self.hits.clear();
                            Ok(())
                        }
                        Action::FindNext(backwards) => {
                            n.find.navigate(&mut n.editor, backwards);
                            Ok(())
                        }
                        Action::FindClose => {
                            n.find.enabled = false;
                            n.find.replace_enabled = false;
                            self.hits.clear();
                            n.find.query.preedit.clear();
                            n.find.replacement.preedit.clear();
                            self.focus = Focus::Editor;
                            self.dragging = false;
                            Ok(())
                        }
                        Action::Search => {
                            self.focus = Focus::Search;
                            Ok(())
                        }
                        Action::RefreshNotebook => {
                            n.refresh_notebook();
                            Ok(())
                        }
                        Action::ReloadExternal => n.reload_external().map(|changed| {
                            if changed {
                                self.focus = Focus::Editor;
                                self.dragging = false;
                            }
                        }),
                        Action::Edit => {
                            self.focus = Focus::Editor;
                            Ok(())
                        }
                        Action::Note(path, _) => {
                            if n.document.as_ref().and_then(|d| d.file.path()).as_ref()
                                == Some(&path)
                            {
                                if self.focus == Focus::Results {
                                    self.focus = Focus::Editor;
                                }
                                Ok(())
                            } else {
                                n.open_result(path).map(|()| {
                                    self.focus = Focus::Editor;
                                })
                            }
                        }
                        _ => Ok(()),
                    },
                    Document::Media(_) => Ok(()),
                    Document::Image(v) => {
                        let area = v.gallery.photo_area(body, v.paths.len());
                        match action {
                            Action::Previous if v.gallery.grid => {
                                v.gallery.move_cursor(GridMove::Left, body, v.paths.len())
                            }
                            Action::Next if v.gallery.grid => {
                                v.gallery.move_cursor(GridMove::Right, body, v.paths.len())
                            }
                            Action::Previous => v.navigate(-1),
                            Action::Next => v.navigate(1),
                            Action::First => v.jump_to_endpoint(false),
                            Action::Last => v.jump_to_endpoint(true),
                            Action::ZoomIn => v.zoom_at(1.25, area.w, area.h, (0., 0.)),
                            Action::ZoomOut => v.zoom_at(0.8, area.w, area.h, (0., 0.)),
                            Action::Actual => v.request_actual(),
                            Action::Fit => v.request_fit(),
                            Action::Rotate => v.rotate_clockwise(area.w, area.h),
                            Action::Crop => v.toggle_crop(),
                            Action::Mirror(horizontal) if !v.gallery.grid => {
                                v.mirror(horizontal, area.w, area.h)
                            }
                            Action::Gallery if !v.paths.is_empty() => {
                                v.cancel_overview();
                                v.gallery.toggle_grid(v.index, body, v.paths.len())
                            }
                            Action::Filmstrip if !v.paths.is_empty() && !v.gallery.grid => {
                                v.gallery.toggle_strip()
                            }
                            Action::ImageTile(index, path) => v.open_tile(index, &path),
                            _ => (),
                        }
                        Ok(())
                    }
                };
                if let Err(e) = result {
                    self.error(e);
                }
            }
        }
    }
    pub fn close(&mut self) {
        self.action(Action::Close);
    }
    fn divider_handle(&self) -> Option<Rect> {
        (self.reading.is_none()
            && self.dialog.is_none()
            && matches!(&self.document, Document::Notes(n) if n.preview.enabled))
        .then(|| self.split.handle(self.body(), self.sidebar()))
    }
    fn over_divider(&self) -> bool {
        self.divider_handle()
            .is_some_and(|rect| rect.contains(self.pointer.0, self.pointer.1))
    }

    pub(crate) fn cursor_icon(&self) -> winit::window::CursorIcon {
        use winit::window::CursorIcon;
        if self.split.dragging() || self.over_divider() {
            return CursorIcon::ColResize;
        }
        if self.media_drag.is_some() {
            return CursorIcon::Grabbing;
        }
        if self.over_zoomed_image() {
            return CursorIcon::Grab;
        }
        if self.hits.iter().any(|hit| {
            matches!(
                hit.action,
                Action::InlineMedia(..) | Action::MediaTimeline(_)
            ) && hit.rect.contains(self.pointer.0, self.pointer.1)
        }) {
            return CursorIcon::Pointer;
        }
        CursorIcon::Default
    }

    pub fn press(&mut self, mods: ModifiersState) -> bool {
        let (x, y) = self.pointer;
        if self.over_divider() {
            self.dragging = false;
            if mods.control_key() {
                self.split.step(0);
            } else {
                self.split.press(x, self.sidebar(), self.body().w);
            }
            return false;
        }
        if self.over_zoomed_image() {
            self.media_drag = Some(self.media_revision);
            self.dragging = false;
            return false;
        }
        if self.sync_import_active() {
            if let Some(action) = self
                .hits
                .iter()
                .rev()
                .find(|hit| hit.rect.contains(x, y))
                .map(|hit| hit.action.clone())
            {
                self.action(action);
            }
            return false;
        }
        if let Some(action) = self
            .hits
            .iter()
            .rev()
            .find(|h| h.rect.contains(x, y))
            .map(|h| h.action.clone())
        {
            if matches!(action, Action::PaletteField | Action::PhotoSearchField) {
                self.dialog_focus = None;
                self.editor_click(x, y, mods.shift_key());
                self.dragging = true;
                return false;
            }
            if action == Action::CaptureField {
                if let Some(Dialog::Capture(view)) = &mut self.dialog {
                    self.dialog_focus = None;
                    view.editor.click(x, y, mods.shift_key());
                    self.dragging = true;
                }
                return false;
            }
            if action == Action::PickerPath {
                if let Some(Dialog::Picker(picker)) = &mut self.dialog {
                    self.dialog_focus = None;
                    picker.path.click(x, y, mods.shift_key());
                }
                return false;
            }
            let edit = matches!(
                action,
                Action::Edit | Action::Search | Action::FindField | Action::ReplacementField
            );
            self.action(action);
            if edit {
                self.editor_click(x, y, mods.shift_key());
                self.dragging = true;
            }
            return false;
        }
        if self.dialog.is_some() {
            return false;
        }
        let body = self.body();
        if let Document::Image(v) = &mut self.document
            && !v.gallery.grid
        {
            let area = v.gallery.photo_area(body, v.paths.len());
            if area.contains(x, y) {
                self.dragging = true;
                if v.cropping() {
                    v.crop_begin(area, self.pointer);
                }
                return false;
            }
        }
        y < ui::header()
    }
    fn editor_click(&mut self, x: f64, y: f64, extend: bool) {
        if let Some(Dialog::Palette(view)) = &mut self.dialog {
            view.query.click(x, y, extend);
            return;
        }
        if let Some(Dialog::PhotoSearch(view)) = &mut self.dialog {
            view.query.click(x, y, extend);
            return;
        }
        if let Some(Dialog::Capture(view)) = &mut self.dialog {
            view.editor.click(x, y, extend);
            return;
        }
        if self.focus == Focus::Preview {
            return;
        }
        if let Document::Notes(n) = &mut self.document {
            if self.focus == Focus::Find {
                n.find.query.click(x, y, extend);
            } else if self.focus == Focus::Replace {
                n.find.replacement.click(x, y, extend);
            } else if self.focus == Focus::Search {
                n.search.click(x, y, extend);
            } else {
                n.editor.click(x, y, extend);
            }
        }
    }
    pub fn release(&mut self) {
        self.split.release();
        self.media_drag = None;
        self.dragging = false;
        if let Document::Image(v) = &mut self.document {
            v.crop_release();
        }
    }
    /// A jump out of the window need not cross the last hovered control.
    /// Keep drag coordinates intact until release or focus loss.
    pub fn pointer_left(&mut self) -> bool {
        if self.dragging || self.split.dragging() || self.media_drag.is_some() {
            return false;
        }
        self.motion(-1., -1.)
    }

    /// Update the pointer even when no visible hover or drag state changed.
    pub fn motion(&mut self, x: f64, y: f64) -> bool {
        let previous = self.pointer;
        self.pointer = (x, y);
        if self.split.dragging() {
            if self.dialog.is_none()
                && matches!(&self.document, Document::Notes(n) if n.preview.enabled)
            {
                self.split.drag(x, self.sidebar(), self.body().w);
            } else {
                self.split.release();
            }
            return true;
        }
        if let Some(session) = self.media_drag {
            if session == self.media_revision
                && let Some(view) = self.active_media_mut()
            {
                view.pan_by(x - previous.0, y - previous.1);
            } else {
                self.media_drag = None;
            }
            return true;
        }
        if !self.dragging && self.dialog.is_none() {
            // Hover and footer hints share the painted hits. Check every
            // overlapping region against this frame, never a saved row index.
            let crossed = |rect: Rect| rect.contains(previous.0, previous.1) != rect.contains(x, y);
            return self.hits.is_empty()
                || self.hits.iter().any(|hit| crossed(hit.rect))
                || self.divider_handle().is_some_and(crossed);
        }
        // A stationary pointer should not light up a second result while typing.
        if previous != self.pointer
            && let Some(Dialog::Palette(view)) = &mut self.dialog
        {
            view.pointer_active = !self.dragging;
        }
        if self.dragging {
            if matches!(
                self.dialog,
                Some(Dialog::Palette(_) | Dialog::PhotoSearch(_))
            ) {
                self.editor_click(x, y, true);
                return true;
            }
            let body = self.body();
            match &mut self.document {
                Document::Notes(_) => self.editor_click(x, y, true),
                Document::Media(_) => (),
                Document::Image(v) => {
                    if v.cropping() {
                        let area = v.gallery.photo_area(body, v.paths.len());
                        v.crop_drag(area, (x, y));
                    } else {
                        v.cancel_overview();
                        v.pan.0 += x - previous.0;
                        v.pan.1 += y - previous.1;
                    }
                }
            }
        }
        true
    }
    pub fn scroll(&mut self, (dx, dy): (f64, f64), mods: ModifiersState) {
        if self.sync_import_active() {
            return;
        }
        if self.media_scroll(dy) {
            return;
        }
        if matches!(self.dialog, Some(Dialog::Picker(_))) {
            let rows = self.picker_rows();
            let inside_list = self
                .picker_list_rect(rows)
                .contains(self.pointer.0, self.pointer.1);
            if rows > 0
                && inside_list
                && dy.is_finite()
                && dy != 0.
                && let Some(Dialog::Picker(p)) = &mut self.dialog
            {
                let max_offset = p.entries.len().saturating_sub(rows);
                p.offset = if dy > 0. {
                    p.offset.saturating_sub(3)
                } else {
                    p.offset.saturating_add(3)
                }
                .min(max_offset);
            }
            return;
        }
        if let Some(Dialog::Palette(view)) = &mut self.dialog {
            if dy.is_finite() && dy != 0. && view.query.preedit.is_empty() {
                view.move_selection(if dy > 0. { -3 } else { 3 });
            }
            return;
        }
        if let Some(Dialog::PhotoSearch(view)) = &mut self.dialog {
            if dy.is_finite() && dy != 0. {
                view.step(if dy > 0. { -3 } else { 3 });
            }
            return;
        }
        if let Some(Dialog::Capture(view)) = &mut self.dialog {
            if dy.is_finite() {
                view.editor.scroll = (view.editor.scroll - dy * 36.).max(0.);
            }
            return;
        }
        if self.dialog.is_some() {
            return;
        }
        let body = self.body();
        let sidebar = self.sidebar();
        match &mut self.document {
            Document::Notes(n) => {
                if !dy.is_finite() || dy == 0. || !body.contains(self.pointer.0, self.pointer.1) {
                    return;
                }
                if self.reading.is_some() {
                    n.preview.scroll_by(-dy * 36.);
                } else if self.pointer.0 < sidebar {
                    n.list_scroll = (n.list_scroll - dy * 36.)
                        .clamp(0., (n.rows.len() as f64 * 48. - body.h + 60.).max(0.));
                } else if n.preview.enabled && self.pointer.0 >= self.split.divider(sidebar, body.w)
                {
                    n.preview.scroll_by(-dy * 36.);
                } else {
                    n.editor.scroll = (n.editor.scroll - dy * 36.).max(0.);
                }
            }
            Document::Media(_) => (),
            Document::Image(v) => {
                let (x, y) = self.pointer;
                if v.gallery.grid {
                    if body.contains(x, y) && !mods.control_key() {
                        v.gallery.scroll(dy, body, v.paths.len());
                    }
                    return;
                }
                if let Some(strip) = v.gallery.strip_area(body, v.paths.len())
                    && strip.contains(x, y)
                {
                    let direction = if dx.abs() > dy.abs() { dx } else { dy };
                    if direction.is_finite() && direction != 0. && !mods.control_key() {
                        v.navigate(if direction > 0. { -1 } else { 1 });
                    }
                    return;
                }
                let body = v.gallery.photo_area(body, v.paths.len());
                if mods.control_key() {
                    if dy == 0. {
                        return;
                    }
                    let (x, y) = self.pointer;
                    let factor = if dy > 0. { 1.25 } else { 0.8 };
                    let anchor = if body.contains(x, y) {
                        (x - (body.x + body.w / 2.), y - (body.y + body.h / 2.))
                    } else {
                        (0., 0.)
                    };
                    v.zoom_at(factor, body.w, body.h, anchor);
                } else {
                    v.cancel_overview();
                    v.pan.0 += dx * 36.;
                    v.pan.1 += dy * 36.;
                }
            }
        }
    }
    fn result_index(&self) -> Option<usize> {
        let Document::Notes(notes) = &self.document else {
            return None;
        };
        self.result_lookup
            .index(&notes.rows, notes.current_rows(), self.result_path.as_ref())
    }

    fn reveal_result(&mut self, index: Option<usize>) {
        self.result_index = index;
        let height = (self.body().h - 60.).max(1.);
        if let Document::Notes(notes) = &mut self.document {
            if let Some(index) = index {
                let top = index as f64 * 48.;
                notes.list_scroll = notes
                    .list_scroll
                    .clamp((top + 44. - height).max(0.).min(top), top);
            } else {
                self.result_path = None;
            }
        }
    }

    fn refresh_key(&mut self, key: &Key, mods: ModifiersState, repeat: bool) -> bool {
        if *key != Key::Named(NamedKey::F5) || !mods.is_empty() || self.dialog.is_some() {
            return false;
        }
        let Document::Notes(notes) = &self.document else {
            return false;
        };
        if !repeat {
            self.action(if notes.managed {
                Action::RefreshNotebook
            } else {
                Action::ReloadExternal
            });
        }
        true
    }

    fn notebook_results_key(&mut self, key: &Key, mods: ModifiersState, repeat: bool) -> bool {
        // A held result Enter must not insert newlines into the opened document
        // or dismiss a modal save/load error on subsequent repeat events.
        if *key == Key::Named(NamedKey::Enter) {
            if repeat && self.result_enter {
                return true;
            }
            if !repeat {
                self.result_enter = false;
            }
        }
        if self.dialog.is_some()
            || !mods.is_empty()
            || !matches!(self.focus, Focus::Search | Focus::Results)
        {
            return false;
        }
        let Document::Notes(notes) = &self.document else {
            return false;
        };
        if !notes.managed {
            return false;
        }

        match key {
            Key::Named(NamedKey::ArrowDown | NamedKey::ArrowUp) => {
                if notes.current_rows().is_none()
                    || !notes.search.preedit.is_empty()
                    || notes.rows.is_empty()
                {
                    return true;
                }
                let last = notes.rows.len() - 1;
                let up = *key == Key::Named(NamedKey::ArrowUp);
                let current = if self.focus == Focus::Results {
                    self.result_index()
                } else {
                    None
                };
                let index = match (current, up) {
                    (Some(index), true) => index.saturating_sub(1),
                    (Some(index), false) => (index + 1).min(last),
                    (None, true) => last,
                    (None, false) => 0,
                };
                self.result_path = Some(notes.rows[index].0.clone());
                self.focus = Focus::Results;
                self.dragging = false;
                self.reveal_result(Some(index));
                true
            }
            Key::Named(NamedKey::Enter) if self.focus == Focus::Results => {
                if !repeat {
                    self.result_enter = true;
                    // A redraw need not have happened since the list was changed.
                    if let (Some(index), Some(generation)) =
                        (self.result_index(), notes.current_rows())
                    {
                        let top = index as f64 * 48. - notes.list_scroll;
                        if top + 44. > 0. && top < self.body().h - 60. {
                            self.action(Action::Note(notes.rows[index].0.clone(), generation));
                        } else {
                            // The user may have scrolled the highlight away.
                            // Reveal it without opening an invisible note.
                            self.reveal_result(Some(index));
                        }
                    } else {
                        self.reveal_result(None);
                    }
                }
                true
            }
            _ => false,
        }
    }

    fn jump_to_source(&mut self, source: &str, offset: usize) {
        let Document::Notes(notes) = &mut self.document else {
            return;
        };
        if source != notes.editor.text {
            return self.error("当前文档已改变，请重新打开面板。".into());
        }
        notes.editor.select(offset..offset);
        self.focus = Focus::Editor;
        self.dragging = false;
    }

    fn navigation_key(&mut self, key: &Key, mods: ModifiersState, repeat: bool) -> bool {
        if self.dialog.is_some() || !matches!(self.document, Document::Notes(_)) {
            return false;
        }
        if mods == ModifiersState::ALT
            && matches!(self.focus, Focus::Editor | Focus::Preview)
            && matches!(&self.document, Document::Notes(n) if n.preview.enabled && n.editor.preedit.is_empty())
        {
            let direction = match key {
                Key::Named(NamedKey::ArrowLeft) => -1,
                Key::Named(NamedKey::ArrowRight) => 1,
                Key::Character(k) if k == "0" => 0,
                _ => return false,
            };
            self.split.step(direction);
            return true;
        }
        let action = match key {
            Key::Character(key)
                if key.eq_ignore_ascii_case("o")
                    && mods == (ModifiersState::CONTROL | ModifiersState::SHIFT) =>
            {
                Action::Outline
            }
            Key::Character(key)
                if key.eq_ignore_ascii_case("h") && mods == ModifiersState::CONTROL =>
            {
                Action::FindReplace
            }
            Key::Character(key)
                if key.eq_ignore_ascii_case("g") && mods == ModifiersState::CONTROL =>
            {
                Action::GoToLine
            }
            _ => return false,
        };
        if !repeat {
            self.action(action);
        }
        true
    }

    fn find_selection_key(&mut self, key: &Key, mods: ModifiersState, repeat: bool) -> bool {
        if self.dialog.is_some()
            || self.focus != Focus::Editor
            || mods != ModifiersState::CONTROL
            || !matches!(key, Key::Character(key) if key.eq_ignore_ascii_case("e"))
            || !matches!(&self.document, Document::Notes(n) if !n.managed)
        {
            return false;
        }
        if !repeat {
            self.action(Action::FindSelection);
        }
        true
    }

    fn preview_focus_key(&mut self, key: &Key, mods: ModifiersState, repeat: bool) -> bool {
        if *key != Key::Named(NamedKey::F6)
            || !mods.is_empty()
            || self.dialog.is_some()
            || !matches!(self.focus, Focus::Editor | Focus::Preview)
            || !matches!(&self.document, Document::Notes(n) if n.preview.enabled)
        {
            return false;
        }
        if !repeat {
            self.dragging = false;
            self.action(if self.focus == Focus::Preview {
                Action::Edit
            } else {
                Action::Preview
            });
        }
        true
    }

    fn preview_scroll_key(&mut self, key: &Key, mods: ModifiersState) {
        if !mods.is_empty() || self.focus != Focus::Preview {
            return;
        }
        let Key::Named(key) = key else {
            return;
        };
        if let Document::Notes(n) = &mut self.document
            && n.preview.enabled
        {
            n.preview.scroll_key(*key);
        }
    }

    fn picker_list_focused(&self) -> bool {
        self.dialog_focus == Some(PICKER_LIST_FOCUS)
            && matches!(&self.dialog, Some(Dialog::Picker(p)) if !p.entries.is_empty())
    }

    fn focus_picker_list_row(&mut self) {
        let rows = self.picker_rows().max(1);
        if self.picker_list_focused()
            && let Some(Dialog::Picker(p)) = &mut self.dialog
        {
            p.reveal(p.selected.unwrap_or(p.offset), rows);
        }
    }

    fn picker_list_key(&mut self, key: &Key, repeat: bool) -> bool {
        if !self.picker_list_focused() {
            return false;
        }
        let visible_rows = self.picker_rows();
        let rows = visible_rows.max(1);
        let Some(Dialog::Picker(p)) = &mut self.dialog else {
            return false;
        };
        let current = p.selected.unwrap_or(p.offset);
        match key {
            Key::Named(NamedKey::ArrowUp) => p.reveal(current.saturating_sub(1), rows),
            Key::Named(NamedKey::ArrowDown) => p.reveal(current + 1, rows),
            Key::Named(NamedKey::Enter) if !repeat => {
                // Browsing must not let Enter activate a row the user cannot see.
                if visible_rows == 0 {
                    return true;
                }
                if current < p.offset || current >= p.offset.saturating_add(visible_rows) {
                    p.reveal(current, rows);
                    return true;
                }
                if let Some(path) = p.entries.get(current).cloned() {
                    p.set_path(path);
                    self.action(Action::Accept);
                    if matches!(&self.dialog, Some(Dialog::Picker(p)) if !p.entries.is_empty()) {
                        self.dialog_focus = Some(PICKER_LIST_FOCUS);
                        self.focus_picker_list_row();
                    }
                }
            }
            _ => (),
        }
        true
    }

    pub fn key(
        &mut self,
        event: &KeyEvent,
        mods: ModifiersState,
        clipboard: &mut Option<arboard::Clipboard>,
    ) {
        self.split.release();
        self.media_drag = None;
        self.caret = true;
        self.next_blink = Instant::now() + Duration::from_millis(500);
        if self.sync_import_active() {
            match event.logical_key {
                Key::Named(NamedKey::Escape) if !event.repeat => {
                    if let Some((_, action)) = self.sync_import_buttons().into_iter().next() {
                        self.action(action);
                    }
                }
                Key::Named(NamedKey::Tab) if !event.repeat => {
                    self.dialog_focus = if self.dialog_focus.is_some() {
                        None
                    } else {
                        Some(0)
                    };
                }
                Key::Named(NamedKey::Enter) if !event.repeat && self.dialog_focus == Some(0) => {
                    if let Some((_, action)) = self.sync_import_buttons().into_iter().next() {
                        self.action(action);
                    }
                }
                _ => (),
            }
            return;
        }
        if self.writing_key(&event.logical_key, mods, event.repeat) {
            return;
        }
        if matches!(&self.document, Document::Image(v) if v.picture_capture())
            && event.logical_key == Key::Named(NamedKey::Escape)
        {
            self.action(Action::Close);
            return;
        }
        if mods.control_key()
            && !mods.alt_key()
            && !mods.super_key()
            && matches!(&event.logical_key,Key::Character(key)if key.eq_ignore_ascii_case("k"))
        {
            if !event.repeat {
                self.action(Action::Palette);
            }
            return;
        }
        if self.media_key(&event.logical_key, mods, event.repeat) {
            return;
        }
        if self.photo_search_key(event, mods, clipboard) {
            return;
        }
        if let Some(Dialog::Palette(view)) = &mut self.dialog {
            if mods == ModifiersState::CONTROL
                && matches!(&event.logical_key, Key::Character(key) if key.eq_ignore_ascii_case("u"))
            {
                if !event.repeat
                    && let Some(action) = view.clear_action()
                {
                    self.action(action);
                }
                return;
            }
            if matches!(view.catalog, palette::Catalog::LineJump(_))
                && mods.control_key()
                && matches!(&event.logical_key, Key::Character(key) if key.eq_ignore_ascii_case("v"))
            {
                if view.query.preedit.is_empty() {
                    let Some(clipboard) = clipboard else {
                        return self.error("剪贴板不可用".into());
                    };
                    match clipboard.get_text() {
                        Ok(value) => view.paste_position(&value),
                        Err(error) => self.error(error.to_string()),
                    }
                }
                return;
            }
            match event.logical_key {
                Key::Named(NamedKey::Escape) => {
                    self.dialog = None;
                    return;
                }
                Key::Named(NamedKey::Home | NamedKey::End)
                    if mods.is_empty()
                        && view.query.text.is_empty()
                        && view.query.preedit.is_empty() =>
                {
                    view.move_selection(if event.logical_key == Key::Named(NamedKey::Home) {
                        isize::MIN
                    } else {
                        isize::MAX
                    });
                    return;
                }
                Key::Named(NamedKey::ArrowDown) if view.query.preedit.is_empty() => {
                    view.move_selection(1);
                    return;
                }
                Key::Named(NamedKey::ArrowUp) if view.query.preedit.is_empty() => {
                    view.move_selection(-1);
                    return;
                }
                Key::Named(NamedKey::PageUp | NamedKey::PageDown)
                    if mods.is_empty() && view.query.preedit.is_empty() =>
                {
                    let page = view.page_size as isize;
                    view.move_selection(if event.logical_key == Key::Named(NamedKey::PageUp) {
                        -page
                    } else {
                        page
                    });
                    return;
                }
                Key::Named(NamedKey::Enter) => {
                    if !event.repeat
                        && view.query.preedit.is_empty()
                        && let Some(action) = view.action()
                    {
                        self.result_enter = true;
                        self.action(action);
                    }
                    return;
                }
                _ => (),
            }
            let revision = view.query.revision;
            if let Err(error) = view.query.key(event, mods, clipboard, false) {
                self.error(error);
                return;
            }
            if view.query.revision != revision {
                view.refresh();
            }
            return;
        }
        if self.navigation_key(&event.logical_key, mods, event.repeat)
            || self.refresh_key(&event.logical_key, mods, event.repeat)
            || self.notebook_results_key(&event.logical_key, mods, event.repeat)
            || self.find_selection_key(&event.logical_key, mods, event.repeat)
            || self.preview_focus_key(&event.logical_key, mods, event.repeat)
        {
            return;
        }
        if let Some(Dialog::History(view)) = &self.dialog {
            let next = match event.logical_key {
                Key::Named(NamedKey::ArrowDown) => {
                    Some((view.selected + 1).min(view.versions.len().saturating_sub(1)))
                }
                Key::Named(NamedKey::ArrowUp) => Some(view.selected.saturating_sub(1)),
                Key::Named(NamedKey::Home) => Some(0),
                Key::Named(NamedKey::End) => Some(view.versions.len().saturating_sub(1)),
                _ => None,
            };
            if let Some(index) = next {
                self.action(Action::HistoryPick(index));
                return;
            }
            if event.logical_key == Key::Named(NamedKey::Enter) && self.dialog_focus.is_none() {
                if !event.repeat && !view.versions.is_empty() {
                    self.action(Action::HistoryRestore(view.selected));
                }
                return;
            }
        }
        if matches!(self.dialog, Some(Dialog::Capture(_)))
            && mods.control_key()
            && event.logical_key == Key::Named(NamedKey::Enter)
        {
            if !event.repeat {
                self.action(Action::SaveCapture);
            }
            return;
        }
        if self.dialog.is_some() {
            if event.logical_key == Key::Named(NamedKey::Tab) {
                let count = self.dialog_actions().len();
                self.dialog_focus = match self.dialog_focus {
                    None => Some(if mods.shift_key() { count - 1 } else { 0 }),
                    Some(i) if mods.shift_key() => i.checked_sub(1),
                    Some(i) => (i + 1 < count).then_some(i + 1),
                };
                self.focus_picker_list_row();
                return;
            }
            if event.logical_key == Key::Named(NamedKey::Escape) {
                self.dialog = None;
                return;
            }
            if self.picker_list_key(&event.logical_key, event.repeat) {
                return;
            }
            if event.logical_key == Key::Named(NamedKey::Enter)
                && (!matches!(self.dialog, Some(Dialog::Capture(_))) || self.dialog_focus.is_some())
            {
                if let Some(action) = self
                    .dialog_focus
                    .and_then(|i| self.dialog_actions().get(i).cloned())
                {
                    if !event.repeat
                        || !matches!(
                            action,
                            Action::SyncConfirm(..)
                                | Action::TogglePlayback
                                | Action::MediaSkip(_)
                                | Action::MediaStop
                                | Action::FinishRecording
                        )
                    {
                        self.action(action);
                    }
                    return;
                }
                match self.dialog {
                    Some(Dialog::Picker(_)) => self.action(Action::Accept),
                    Some(Dialog::Recording(_)) if !event.repeat => {
                        self.action(Action::FinishRecording)
                    }
                    Some(Dialog::Media(ref view)) if !event.repeat && view.is_playable() => {
                        self.action(Action::TogglePlayback)
                    }
                    Some(Dialog::Media(_)) if !event.repeat => self.action(Action::Cancel),
                    Some(Dialog::SyncPreview(ref view)) if !view.pending() => self.dialog = None,
                    Some(Dialog::Error(_) | Dialog::Attachment(_) | Dialog::ImageMetadata(_)) => {
                        self.dialog = None;
                    }
                    _ => (),
                }
                return;
            }
            if self.dialog_focus.is_some() {
                return;
            }
            if let Some(Dialog::Capture(view)) = &mut self.dialog {
                let revision = view.editor.revision;
                if let Err(error) = view.editor.key(event, mods, clipboard, true) {
                    view.error = Some(error);
                } else if view.editor.revision != revision {
                    view.error = None;
                }
                return;
            }
            if let Some(Dialog::Picker(p)) = &mut self.dialog {
                let result = p.path.key(event, mods, clipboard, false);
                if let Err(e) = result {
                    self.error(e);
                }
            }
            return;
        }
        // Only the source editor accepts images. Plain-text clipboard formats
        // keep using the editor's normal paste and undo behavior.
        if mods == ModifiersState::CONTROL
            && self.focus == Focus::Editor
            && matches!(&event.logical_key, Key::Character(key) if key.eq_ignore_ascii_case("v"))
            && let Document::Notes(notes) = &mut self.document
            && notes.is_markdown_document()
            && notes.editor.preedit.is_empty()
            && let Some(clipboard) = clipboard.as_mut()
            && let Ok(image) = clipboard.get_image()
        {
            if !event.repeat
                && let Err(error) = notes.paste_image(image)
            {
                self.show_save_error(error);
            }
            return;
        }
        if mods.control_key()
            && !mods.alt_key()
            && !mods.super_key()
            && let Document::Notes(notes) = &mut self.document
        {
            let key = match &event.logical_key {
                Key::Character(key) => key.to_lowercase(),
                _ => String::new(),
            };
            if mods.shift_key() && key == "r" && notes.managed {
                if !event.repeat {
                    self.action(Action::RecordVoice);
                }
                return;
            }
            let result = if mods.shift_key() && key == "l" {
                Some(if event.repeat {
                    Ok(())
                } else {
                    clipboard
                        .as_mut()
                        .ok_or_else(|| "剪贴板不可用。".to_owned())
                        .and_then(|clipboard| {
                            notes.copy_knowledge_link().and_then(|link| {
                                if link.is_empty() {
                                    Ok(())
                                } else {
                                    clipboard.set_text(link).map_err(|e| e.to_string())
                                }
                            })
                        })
                })
            } else if mods.shift_key() && key == "b" {
                self.focus = Focus::Results;
                Some(if event.repeat {
                    Ok(())
                } else {
                    notes.show_backlinks()
                })
            } else if !mods.shift_key()
                && event.logical_key == Key::Named(NamedKey::Enter)
                && self.focus == Focus::Editor
            {
                Some(if event.repeat {
                    Ok(())
                } else {
                    self.follow_note_link()
                })
            } else {
                None
            };
            if let Some(result) = result {
                if let Err(error) = result {
                    self.error(error);
                }
                return;
            }
        }
        let character = if let Key::Character(key) = &event.logical_key {
            key.to_lowercase()
        } else {
            String::new()
        };
        let action = if mods.control_key() {
            match character.as_str() {
                "d" if mods.shift_key()
                    && matches!(&self.document,Document::Notes(notes)if notes.managed) =>
                {
                    Some(Action::Daily)
                }
                "t" if mods.shift_key()
                    && matches!(&self.document,Document::Notes(notes)if notes.managed) =>
                {
                    Some(Action::Template)
                }
                "q" if mods.shift_key()
                    && matches!(&self.document,Document::Notes(notes)if notes.managed) =>
                {
                    Some(Action::QuickCapture)
                }
                "a" if mods.shift_key()
                    && matches!(&self.document,Document::Notes(notes) if notes.managed) =>
                {
                    Some(Action::Attach)
                }
                "h" if mods.shift_key()
                    && matches!(&self.document,Document::Notes(notes) if notes.managed) =>
                {
                    Some(Action::History)
                }
                "p" if mods.shift_key() && matches!(self.document, Document::Notes(_)) => {
                    Some(Action::TogglePreview)
                }
                "w" => Some(Action::Close),
                "o" => Some(Action::Open),
                "s" if mods.shift_key() && matches!(self.document, Document::Image(_)) => {
                    Some(Action::ExportCrop)
                }
                "n" if matches!(self.document, Document::Notes(_)) => Some(Action::New),
                "s" if matches!(self.document, Document::Notes(_)) => Some(if mods.shift_key() {
                    Action::SaveAs(false)
                } else {
                    Action::Save
                }),
                "f" if matches!(self.document, Document::Notes(_)) => Some(
                    if matches!(&self.document,Document::Notes(n) if n.managed) {
                        Action::Search
                    } else {
                        Action::Find
                    },
                ),
                "f" if !mods.shift_key()
                    && !mods.alt_key()
                    && !mods.super_key()
                    && matches!(self.document, Document::Image(_)) =>
                {
                    Some(Action::SearchPhotos)
                }
                _ => None,
            }
        } else {
            None
        };
        if let Some(action) = action {
            self.action(action);
            return;
        }
        if self.find_bar_key(&event.logical_key, mods, event.repeat) {
            return;
        }
        if let Document::Notes(n) = &mut self.document {
            if event.logical_key == Key::Named(NamedKey::Escape) {
                n.cancel_attachment();
                self.focus = Focus::Editor;
                return;
            }
            if self.focus == Focus::Preview {
                self.preview_scroll_key(&event.logical_key, mods);
                return;
            }
            if self.focus == Focus::Results {
                return;
            }
            let find = self.focus.in_find();
            let search = self.focus == Focus::Search;
            let editor = if self.focus == Focus::Replace {
                &mut n.find.replacement
            } else if find {
                &mut n.find.query
            } else if search {
                &mut n.search
            } else {
                &mut n.editor
            };
            let revision = editor.revision;
            let result = editor.key(event, mods, clipboard, !search && !find);
            if editor.revision != revision {
                if find {
                    n.find.sync(&mut n.editor);
                } else if search {
                    n.update_query();
                    n.list_scroll = 0.;
                } else {
                    n.edited();
                }
            }
            if let Err(e) = result {
                self.error(e);
            }
            return;
        }
        let body = self.body();
        if let Document::Image(v) = &mut self.document
            && v.gallery.grid
            && mods.is_empty()
        {
            let motion = match event.logical_key {
                Key::Named(NamedKey::ArrowLeft) => Some(GridMove::Left),
                Key::Named(NamedKey::ArrowRight) => Some(GridMove::Right),
                Key::Named(NamedKey::ArrowUp) => Some(GridMove::Up),
                Key::Named(NamedKey::ArrowDown) => Some(GridMove::Down),
                Key::Named(NamedKey::PageUp) => Some(GridMove::PageUp),
                Key::Named(NamedKey::PageDown) => Some(GridMove::PageDown),
                Key::Named(NamedKey::Home) => Some(GridMove::First),
                Key::Named(NamedKey::End) => Some(GridMove::Last),
                Key::Named(NamedKey::Enter | NamedKey::Space) => {
                    let index = v.gallery.cursor;
                    if let Some(path) = v.paths.get(index).cloned() {
                        v.open_tile(index, &path);
                    }
                    return;
                }
                Key::Named(NamedKey::Escape) => {
                    v.gallery.close_grid();
                    return;
                }
                _ => None,
            };
            if let Some(motion) = motion {
                v.gallery.move_cursor(motion, body, v.paths.len());
                return;
            }
            if !matches!(character.as_str(), "g") && event.logical_key != Key::Named(NamedKey::F11)
            {
                return;
            }
        }
        if let Document::Image(v) = &mut self.document
            && v.cropping()
            && !v.gallery.grid
        {
            let delta = match event.logical_key {
                Key::Named(NamedKey::ArrowLeft) => Some((-1, 0)),
                Key::Named(NamedKey::ArrowRight) => Some((1, 0)),
                Key::Named(NamedKey::ArrowUp) => Some((0, -1)),
                Key::Named(NamedKey::ArrowDown) => Some((0, 1)),
                Key::Named(NamedKey::Escape) => {
                    v.reset_crop();
                    return;
                }
                Key::Named(NamedKey::Enter) if !event.repeat => {
                    self.action(Action::ExportCrop);
                    return;
                }
                _ => None,
            };
            if let Some(delta) = delta {
                v.crop_nudge(delta, mods.shift_key());
                return;
            }
        }
        let action = match &event.logical_key {
            Key::Named(NamedKey::ArrowLeft | NamedKey::PageUp) => Some(Action::Previous),
            Key::Named(NamedKey::ArrowRight | NamedKey::PageDown | NamedKey::Space) => {
                Some(Action::Next)
            }
            Key::Named(NamedKey::Home) if mods.is_empty() => Some(Action::First),
            Key::Named(NamedKey::End) if mods.is_empty() => Some(Action::Last),
            Key::Named(NamedKey::F11) => Some(Action::Fullscreen),
            Key::Named(NamedKey::Escape) => {
                self.effects.push(Effect::LeaveFullscreen);
                None
            }
            _ => match character.as_str() {
                "+" | "=" => Some(Action::ZoomIn),
                "-" => Some(Action::ZoomOut),
                "1" => Some(Action::Actual),
                "f" | "0" => Some(Action::Fit),
                "r" => Some(Action::Rotate),
                "c" if mods.is_empty() && !event.repeat => Some(Action::Crop),
                "h" if mods.is_empty() && !event.repeat => Some(Action::Mirror(true)),
                "v" if mods.is_empty() && !event.repeat => Some(Action::Mirror(false)),
                "g" if mods.is_empty() && !event.repeat => Some(Action::Gallery),
                "t" if mods.is_empty() && !event.repeat => Some(Action::Filmstrip),
                "i" if mods.is_empty() && !event.repeat => Some(Action::ImageMetadata),
                _ => None,
            },
        };
        if let Some(action) = action {
            self.action(action);
        }
    }
    fn active_editor(&mut self) -> Option<&mut Editor> {
        if self.dialog.is_some() && self.dialog_focus.is_some() {
            return None;
        }
        match &mut self.dialog {
            Some(Dialog::Picker(p)) => return Some(&mut p.path),
            Some(Dialog::Capture(view)) => return Some(&mut view.editor),
            Some(Dialog::Palette(view)) => return Some(&mut view.query),
            Some(Dialog::PhotoSearch(view)) => return Some(&mut view.query),
            Some(_) => return None,
            None => (),
        }
        match &mut self.document {
            Document::Notes(_) if matches!(self.focus, Focus::Preview | Focus::Results) => None,
            Document::Notes(n) => Some(if self.focus == Focus::Replace {
                &mut n.find.replacement
            } else if self.focus == Focus::Find {
                &mut n.find.query
            } else if self.focus == Focus::Search {
                &mut n.search
            } else {
                &mut n.editor
            }),
            _ => None,
        }
    }
    pub fn ime(&mut self, text: String, commit: bool) {
        if self.sync_import_active() {
            return;
        }
        if commit
            && self.dialog_focus.is_none()
            && let Some(Dialog::Palette(view)) = &mut self.dialog
            && matches!(view.catalog, palette::Catalog::LineJump(_))
            && text.contains(palette::LINE_BREAKS)
        {
            view.query.preedit.clear();
            view.paste_position(&text);
            return;
        }
        let text = if (self.focus.in_find() && self.dialog.is_none())
            || matches!(self.dialog, Some(Dialog::PhotoSearch(_)))
        {
            text.replace(['\r', '\n'], "")
        } else {
            text
        };
        let changed = if let Some(editor) = self.active_editor() {
            let revision = editor.revision;
            if commit {
                editor.preedit.clear();
                editor.insert(&text);
            } else {
                editor.preedit = text;
            }
            editor.revision != revision
        } else {
            false
        };
        if commit
            && changed
            && let Some(Dialog::Capture(view)) = &mut self.dialog
        {
            view.error = None;
        }
        if commit
            && changed
            && let Some(Dialog::Palette(view)) = &mut self.dialog
        {
            view.refresh();
        }
        if commit
            && changed
            && let Some(Dialog::PhotoSearch(view)) = &mut self.dialog
        {
            view.refresh();
        }
        if commit
            && !matches!(self.focus, Focus::Preview | Focus::Results)
            && self.dialog.is_none()
            && let Document::Notes(n) = &mut self.document
        {
            if self.focus.in_find() {
                n.find.sync(&mut n.editor);
            } else if self.focus == Focus::Search {
                if changed {
                    n.update_query();
                    n.list_scroll = 0.;
                }
            } else {
                n.edited();
            }
        }
    }
    pub fn ime_position(&mut self) -> (f64, f64) {
        self.active_editor()
            .map(|e| e.caret_position())
            .unwrap_or((0., 0.))
    }
    pub fn ime_target(&self) -> u8 {
        if self.sync_import_active() {
            return 0;
        }
        if self.dialog_focus.is_some() && self.dialog.is_some() {
            return 0;
        }
        match &self.dialog {
            Some(Dialog::Picker(_)) => 3,
            Some(Dialog::Capture(_)) => 5,
            Some(Dialog::Palette(_)) => 6,
            Some(Dialog::PhotoSearch(_)) => 7,
            Some(_) => 0,
            None => match &self.document {
                Document::Notes(_) => {
                    if matches!(self.focus, Focus::Preview | Focus::Results) {
                        0
                    } else if self.focus == Focus::Replace {
                        8
                    } else if self.focus == Focus::Find {
                        4
                    } else if self.focus == Focus::Editor {
                        1
                    } else {
                        2
                    }
                }
                _ => 0,
            },
        }
    }
    pub fn clear_preedit(&mut self) {
        if let Document::Notes(n) = &mut self.document {
            n.editor.preedit.clear();
            n.search.preedit.clear();
            n.find.query.preedit.clear();
            n.find.replacement.preedit.clear();
        }
        if let Some(Dialog::Picker(p)) = &mut self.dialog {
            p.path.preedit.clear();
        }
        if let Some(Dialog::Palette(view)) = &mut self.dialog {
            view.query.preedit.clear();
        }
        if let Some(Dialog::PhotoSearch(view)) = &mut self.dialog {
            view.query.preedit.clear();
        }
    }
    pub fn dropped(&mut self, path: PathBuf) {
        if self.sync_import_active() || self.dialog.is_some() {
            return;
        }
        match &mut self.document {
            Document::Notes(_) | Document::Media(_) => self.open_notes_path(path),
            Document::Image(v) => v.open(vec![path]),
        }
    }
}
impl Picker {
    fn set_path(&mut self, path: PathBuf) {
        self.path = Editor::new(path.to_string_lossy().into_owned());
        self.exact_path = Some((path, self.path.revision));
    }

    fn resolve(&self) -> PathBuf {
        // A row selection already has a filesystem path. Do not reopen its
        // trimmed or lossy display label unless the user edits the field.
        if let Some((path, revision)) = &self.exact_path
            && self.path.revision == *revision
        {
            return path.clone();
        }
        let path = self.path.text.trim();
        if path == "~" {
            gio::glib::home_dir()
        } else if let Some(path) = path.strip_prefix("~/") {
            gio::glib::home_dir().join(path)
        } else {
            let path = PathBuf::from(path);
            if path.is_absolute() {
                path
            } else {
                std::env::current_dir()
                    .unwrap_or_else(|_| gio::glib::home_dir())
                    .join(path)
            }
        }
    }
    fn reveal(&mut self, index: usize, rows: usize) {
        let index = index.min(self.entries.len() - 1);
        self.selected = Some(index);
        if index < self.offset {
            self.offset = index;
        } else if index - self.offset >= rows {
            self.offset = index + 1 - rows;
        }
    }

    fn refresh(&mut self) {
        let path = self.resolve();
        let directory = if path.is_dir() {
            path
        } else {
            path.parent().unwrap_or(Path::new("/")).into()
        };
        let mut indexed: Vec<_> = std::fs::read_dir(directory)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let path = entry.path();
                let is_dir = match entry.file_type() {
                    Ok(kind) if !kind.is_symlink() => kind.is_dir(),
                    _ => path.is_dir(),
                };
                if !is_dir
                    && (matches!(self.mode, PickerMode::Images) && !crate::image_path(&path)
                        || matches!(self.mode, PickerMode::PictureCitation)
                            && !jwm_knowledge::image_workspace::supports_image(&path)
                        || matches!(self.mode, PickerMode::SyncPair | PickerMode::SyncOfferPair)
                            && !path
                                .extension()
                                .is_some_and(|ext| ext.eq_ignore_ascii_case("json")))
                {
                    return None;
                }
                let name = entry.file_name();
                // Match image collection browsing and read each entry's type
                // once, not on every comparison in a large directory.
                let lower_name = name.to_string_lossy().to_lowercase();
                let key = gio::glib::FilenameCollationKey::from(lower_name);
                Some((!is_dir, key, name, path))
            })
            .collect();
        indexed.sort_unstable();
        self.entries = indexed.into_iter().map(|(_, _, _, path)| path).collect();
        self.offset = 0;
        self.selected = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timer_redraws_live_text_and_recording_but_skips_static_dialogs() {
        let path = std::env::temp_dir().join(format!("jwm-caret-{}.md", std::process::id()));
        std::fs::write(&path, "一份草稿").unwrap();
        let mut app = App::new(true, vec![path.clone()]).unwrap();
        let tick = |app: &mut App| {
            app.next_blink = Instant::now();
            app.tick()
        };
        app.focused = true;
        assert!(tick(&mut app));
        app.action(Action::Find);
        assert!(tick(&mut app));
        app.action(Action::Palette);
        assert!(matches!(app.dialog, Some(Dialog::Palette(_))));
        assert!(tick(&mut app));
        app.action(Action::Cancel);
        app.action(Action::SaveAs(false));
        assert!(matches!(app.dialog, Some(Dialog::Picker(_))));
        assert!(tick(&mut app));
        app.dialog_focus = Some(PICKER_LIST_FOCUS);
        assert!(!tick(&mut app));
        app.action(Action::Cancel);
        app.show_error("fixture".into());
        assert!(!tick(&mut app));
        app.action(Action::Cancel);
        #[cfg(feature = "accessibility")]
        {
            app.dialog = Some(Dialog::Recording(Box::new(
                crate::notes_recording::Recording::fixture(),
            )));
            assert_eq!(app.ime_target(), 0);
            assert!(tick(&mut app));
            app.action(Action::Cancel);
        }
        assert!(tick(&mut app));
        app.focused = false;
        assert!(!tick(&mut app));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn scrolling_past_the_caret_skips_only_blink_repaints() {
        let path =
            std::env::temp_dir().join(format!("jwm-caret-scroll-{}.txt", std::process::id()));
        let text = "行 text\n".repeat(80);
        std::fs::write(&path, &text).unwrap();
        let mut app = App::new(true, vec![path.clone()]).unwrap();
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 800, 600).unwrap();
        surface.set_device_scale(1.25, 1.25);
        let cr = cairo::Context::new(&surface).unwrap();
        let draw = |app: &mut App| app.draw(&cr, 640., 480., false);
        let tick = |app: &mut App| {
            let before = app.caret;
            app.next_blink = Instant::now();
            let dirty = app.tick();
            assert_ne!(app.caret, before);
            dirty
        };
        app.focused = true;
        draw(&mut app);
        assert!(tick(&mut app));
        app.motion(300., 200.);
        app.scroll((0., -0.25), ModifiersState::empty());
        draw(&mut app);
        assert!(tick(&mut app)); // partially clipped
        app.scroll((0., -4.), ModifiersState::empty());
        draw(&mut app);
        assert!(!tick(&mut app));
        app.ime("拼".into(), false);
        assert!(tick(&mut app));
        app.clear_preedit();
        assert!(!tick(&mut app));
        app.action(Action::Find);
        assert!(tick(&mut app));
        app.action(Action::FindClose);
        assert_eq!(app.ime_target(), 1);

        let Document::Notes(notes) = &mut app.document else {
            panic!()
        };
        notes.editor.select(text.len()..text.len());
        assert!(tick(&mut app)); // pending reveal
        draw(&mut app);
        assert!(tick(&mut app));
        app.ime("末".into(), true);
        draw(&mut app);
        app.scroll((0., 0.25), ModifiersState::empty());
        draw(&mut app);
        assert!(tick(&mut app));
        app.scroll((0., 4.), ModifiersState::empty());
        draw(&mut app);
        assert!(!tick(&mut app));
        let Document::Notes(notes) = &mut app.document else {
            panic!()
        };
        notes.due = Some(Instant::now());
        assert!(tick(&mut app));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{text}末"));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn notes_result_lookup_retains_first_match_and_invalidates_on_publication() {
        let row = |name: &str| (PathBuf::from(name), name.to_string());
        let lookup = ResultLookup::default();
        let mut rows = vec![row("a"), row("b"), row("c"), row("b")];
        let b = PathBuf::from("b");
        let a = PathBuf::from("a");
        let c = PathBuf::from("c");
        assert_eq!(lookup.index(&rows, Some(1), Some(&b)), Some(1));
        assert_eq!(lookup.index(&rows, Some(1), Some(&b)), Some(1));
        // A newly published earlier duplicate requires the first match even
        // when the previous cached index still names the selected path.
        rows[0] = row("b");
        assert_eq!(lookup.index(&rows, Some(2), Some(&b)), Some(0));
        assert_eq!(lookup.index(&rows, None, Some(&b)), None);
        assert_eq!(lookup.index(&rows, Some(2), Some(&b)), Some(0));
        // Same-generation defensive path validation remains useful for a moved
        // or deleted row (tests also directly mutate result rows).
        rows[0] = row("a");
        assert_eq!(lookup.index(&rows, Some(2), Some(&b)), Some(1));
        assert_eq!(lookup.index(&rows, Some(2), Some(&c)), Some(2));
        rows.swap(0, 2);
        assert_eq!(lookup.index(&rows, Some(2), Some(&c)), Some(0));
        rows.retain(|(p, _)| p != &c);
        assert_eq!(lookup.index(&rows, Some(2), Some(&c)), None);
        assert_eq!(lookup.index(&rows, Some(2), None), None);
        assert_eq!(lookup.index(&rows, Some(2), Some(&a)), Some(1));
        rows.clear();
        assert_eq!(lookup.index(&rows, Some(3), Some(&a)), None);
    }

    #[test]
    fn notes_clipped_row_hits_match_painted_intersection() {
        let body = Rect::new(0., 108., 960., 512.);
        let top = body.y + 60.;
        for scroll in [0., 1., 20., 36., 43., 44., 48., 95.] {
            for row in 0..24 {
                let raw = Rect::new(8., top + row as f64 * 48. - scroll, 220., 44.);
                let hit = notes_visible_hit_rect(raw, body);
                for y in (0..1024).map(|i| body.y + i as f64 / 2.) {
                    let painted = y >= top && y < body.y + body.h && raw.contains(20., y);
                    assert_eq!(hit.is_some_and(|r| r.contains(20., y)), painted);
                }
            }
        }
        assert!(
            notes_visible_hit_rect(
                Rect::new(8., top, 220., 44.),
                Rect::new(0., 108., 960., 60.)
            )
            .is_none()
        );
        assert!(notes_visible_hit_rect(Rect::new(8., f64::NAN, 220., 44.), body).is_none());
    }

    #[test]
    fn passive_motion_redraws_only_when_painted_hover_or_hint_changes() {
        let mut app = App::new(false, Vec::new()).unwrap();
        let render = |app: &mut App| {
            let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 640, 480).unwrap();
            app.draw(&cairo::Context::new(&surface).unwrap(), 640., 480., false);
            surface.data().unwrap().to_vec()
        };
        assert!(app.motion(290., 211.)); // no hit map until the first paint
        let plain = render(&mut app);
        assert!(!app.motion(370., 230.));
        assert_eq!(app.pointer, (370., 230.));
        assert!(render(&mut app) == plain);
        let open = app
            .hits
            .iter()
            .find(|h| h.action == Action::Open)
            .unwrap()
            .rect;
        assert!(app.motion(open.x + 5., open.y + 5.));
        let hovered = render(&mut app);
        assert!(hovered != plain);
        assert!(!app.motion(open.x + 12., open.y + 7.));
        assert!(render(&mut app) == hovered);
        assert!(app.pointer_left());
        assert!(render(&mut app) == plain);
        assert!(app.motion(open.x + 6., open.y + 6.));
        assert!(render(&mut app) == hovered);
        assert!(app.motion(370., 230.));
        assert!(render(&mut app) == plain);

        // Keyboard navigation hides a palette hover. Moving by even one
        // pixel within the same row must restore pointer input.
        app.action(Action::Palette);
        render(&mut app);
        let row = app
            .hits
            .iter()
            .find(|hit| matches!(hit.action, Action::PaletteExecute(..)))
            .unwrap()
            .rect;
        let y = row.y + 8.;
        assert!(app.motion(row.x + 8., y));
        let Some(Dialog::Palette(view)) = &mut app.dialog else {
            panic!()
        };
        view.move_selection(1);
        assert!(!view.pointer_active);
        assert!(app.motion(row.x + 9., y));
        assert!(matches!(&app.dialog, Some(Dialog::Palette(view)) if view.pointer_active));
    }

    #[test]
    fn preview_handle_motion_and_drag_always_track_the_current_split() {
        let mut app = App::new(true, Vec::new()).unwrap();
        let Document::Notes(notes) = &mut app.document else {
            panic!()
        };
        notes.preview.enabled = true;
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 960, 680).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        app.draw(&cr, 960., 680., false);
        let handle = app.divider_handle().unwrap();
        let y = handle.y + 30.;
        app.motion(handle.x - 10., y);
        assert!(app.motion(handle.x + 1., y));
        assert!(app.over_divider());
        assert!(!app.motion(handle.x + 2., y));
        assert!(!app.press(ModifiersState::empty()));
        assert!(!app.pointer_left());
        assert_eq!(app.pointer, (handle.x + 2., y));
        assert!(app.motion(handle.x + 22., y));
        app.release();
        app.draw(&cr, 960., 680., false);
        assert!(app.over_divider());
        assert!(app.motion(handle.x + 2., y));
        assert!(!app.over_divider());
    }

    #[test]
    fn notes_scrolled_blank_gap_does_not_open_a_note() {
        let dir =
            std::env::temp_dir().join(format!("jwm-notes-clipped-hit-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        for i in 0..24 {
            std::fs::write(dir.join(format!("{i:02}.txt")), format!("Note {i:02}")).unwrap();
        }
        let mut app = App::new(true, vec![dir.join("00.txt")]).unwrap();
        let (first, second) = {
            let Document::Notes(n) = &mut app.document else {
                panic!("expected notes");
            };
            n.managed = true;
            n.directory = dir.clone();
            n.refresh();
            assert!(n.current_rows().is_some());
            (n.rows[0].0.clone(), n.rows[1].0.clone())
        };
        let original: Vec<_> = (0..24)
            .map(|i| std::fs::read(dir.join(format!("{i:02}.txt"))).unwrap())
            .collect();
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 960, 680).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        app.draw(&cr, 960., 680., false);
        let top = app.body().y + 60.;
        let click = |app: &mut App, y| {
            app.motion(20., y);
            assert!(!app.press(ModifiersState::empty()));
            app.release();
        };
        let assert_open = |app: &App, path: &Path| {
            let Document::Notes(n) = &app.document else {
                panic!("expected notes");
            };
            assert_eq!(
                n.document.as_ref().unwrap().file.path().as_deref(),
                Some(path)
            );
        };

        // The initial second row occupies [48, 92). One wheel notch moves
        // it to [12, 56), leaving only [0, 8) of the first row visible.
        click(&mut app, top + 60.);
        assert_open(&app, &second);
        app.draw(&cr, 960., 680., false);
        click(&mut app, top + 46.);
        assert_open(&app, &second);
        app.motion(20., top + 60.);
        app.scroll((0., -1.), ModifiersState::empty());
        assert!(matches!(&app.document, Document::Notes(n) if n.list_scroll == 36.));
        app.draw(&cr, 960., 680., false);
        let first_visible_pixel = |app: &mut App| {
            let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 960, 680).unwrap();
            app.draw(&cairo::Context::new(&surface).unwrap(), 960., 680., false);
            let offset = (top as usize + 4) * surface.stride() as usize + 177 * 4;
            surface.data().unwrap()[offset..offset + 4].to_vec()
        };
        let normal = first_visible_pixel(&mut app);
        app.motion(20., top - 11.);
        assert!(!app.motion(20., top - 2.));
        assert_eq!(first_visible_pixel(&mut app), normal);
        assert!(app.motion(20., top + 4.));
        assert_ne!(first_visible_pixel(&mut app), normal);
        click(&mut app, top + 10.);
        assert_open(&app, &second);
        click(&mut app, top + 4.);
        assert_open(&app, &first);
        app.draw(&cr, 960., 680., false);
        click(&mut app, top + 20.);
        assert_open(&app, &second);
        for (i, bytes) in original.iter().enumerate() {
            assert_eq!(
                &std::fs::read(dir.join(format!("{i:02}.txt"))).unwrap(),
                bytes
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn notes_visible_rows_match_existing_clip_predicate() {
        let cases = [
            (0, 0., 800., 0.),
            (100_000, 17., 800., 0.),
            (100_000, 17., 800., 44.),
            (100_000, 17., 800., 44.0000000001),
            (100_000, 17., 800., 43.9999999999),
            (100_000, 17., 800., 48.),
            (100_000, 17., 800., 48. * 99_999.),
            (100_000, 17., 800., -100.),
            (100_000, 17., 60., 1.),
            (100_000, 17., 20., 23.),
            (20, 0., 800., f64::NAN),
            (20, 0., 800., f64::INFINITY),
            (20, f64::INFINITY, 800., 0.),
            (20, 0., f64::NAN, 0.),
        ];
        let verify = |count, body_y, height, scroll| {
            let visible = |index: usize| {
                let y = body_y + 60. + index as f64 * 48. - scroll;
                !(y + 44. <= body_y + 60. || y >= body_y + height)
            };
            let expected: Vec<_> = (0..count).filter(|&index| visible(index)).collect();
            let actual: Vec<_> = notes_visible_row_range(count, body_y, height, scroll)
                .filter(|&index| visible(index))
                .collect();
            assert_eq!(actual, expected);
        };
        for (count, body_y, height, scroll) in cases {
            verify(count, body_y, height, scroll);
        }
        let mut seed = 0x57f2_a1b0_c348_0192_u64;
        let mut random = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            seed >> 32
        };
        for _ in 0..512 {
            let count = (random() % 10_000) as usize;
            let body_y = (random() % 2000) as f64 / 13. - 100.;
            let height = (random() % 16000) as f64 / 7.;
            let scroll = (random() % (count as u64 * 480 + 1)) as f64 / 10. - 50.;
            verify(count, body_y, height, scroll);
        }
    }

    #[test]
    fn research_citation_follow_uses_the_caret_and_keeps_the_note_open() {
        let id = "0123456789abcdef0123456789abcdef";
        let cited = jwm_markdown::references::excerpt_reference(id).unwrap();
        let text = format!("> 示例 {cited}\n\n笔记 😀 {cited}\n");
        let path =
            std::env::temp_dir().join(format!("jwm-follow-citation-{}.md", std::process::id()));
        std::fs::write(&path, &text).unwrap();
        let mut app = App::new(true, vec![path.clone()]).unwrap();
        let Document::Notes(notes) = &mut app.document else {
            panic!()
        };
        assert!(!notes.managed);
        notes.editor.cursor = text.find("来源").unwrap();
        notes.editor.anchor = notes.editor.cursor;
        assert!(!notes.has_followable_link());
        notes.editor.cursor = text.rfind("来源").unwrap();
        notes.editor.anchor = notes.editor.cursor;
        assert!(notes.has_followable_link());
        app.ime("文献".into(), true);
        app.action(Action::FollowLink);
        assert!(
            matches!(app.effects.pop(), Some(Effect::OpenResearchExcerpt(target)) if target == id)
        );

        app.action(Action::Palette);
        let Some(Dialog::Palette(palette)) = &app.dialog else {
            panic!()
        };
        let palette::Catalog::Commands(commands) = &palette.catalog else {
            panic!("expected command palette");
        };
        let index = commands
            .iter()
            .position(|entry| entry.id == Action::FollowLink)
            .unwrap();
        app.action(Action::PaletteExecute(
            index,
            palette.session,
            palette.query.revision,
        ));
        assert!(
            matches!(app.effects.pop(), Some(Effect::OpenResearchExcerpt(target)) if target == id)
        );

        let Document::Notes(notes) = &app.document else {
            panic!()
        };
        assert!(notes.dirty);
        assert!(notes.editor.text.contains("文献"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn line_jump_roundtrips_editor_columns_and_rejects_invalid_locations() {
        use unicode_segmentation::UnicodeSegmentation;
        let text = format!("{}中文e\u{301}👩‍🔧👨‍👨‍👧‍👦\t\r\n尾\r", "x\r\n\r\n\n".repeat(100));
        let mut editor = Editor::new(text.clone());
        let mut jump = palette::LineJump::new(&text);
        for offset in text
            .grapheme_indices(true)
            .map(|(i, _)| i)
            .chain([text.len()])
        {
            editor.select(offset..offset);
            let (line, col) = editor.position();
            jump.update(&format!("{line}:{col}"));
            assert_eq!(jump.target, Some(offset));
        }
        for invalid in [
            "0",
            ":",
            "1:0",
            "１：",
            "1:1:1",
            "3 1",
            "-1",
            "+1",
            "1:3",
            "5.5",
            "99999999999999999999999",
            "600",
        ] {
            jump.update(invalid);
            assert!(jump.target.is_none(), "{invalid}");
        }
        let mut empty = palette::LineJump::new("");
        empty.update("１");
        assert_eq!(empty.target, Some(0));
        empty.update("2");
        assert!(empty.target.is_none());
    }

    #[test]
    fn line_jump_rejects_multiline_paste_without_joining_positions_or_reusing_a_hit() {
        let mut app = App::new(true, Vec::new()).unwrap();
        let Document::Notes(n) = &mut app.document else {
            panic!()
        };
        n.editor = Editor::new("行\n".repeat(12));
        app.action(Action::GoToLine);
        app.ime("2".into(), true);
        let Some(Dialog::Palette(view)) = &mut app.dialog else {
            panic!()
        };
        let old = view.action().unwrap();
        view.query.select_all();
        for input in ["1\n2", "1\r\n2", "1\r2", "1:\n2", "1\u{2028}2"] {
            view.paste_position(input);
            assert_eq!(view.query.text, "2");
            assert_eq!(view.query.selection(), 0..1);
            assert!(view.action().is_none());
        }
        app.action(old);
        assert!(app.dialog.is_some());
        app.ime(" \r\n１２：２\n".into(), true);
        let Some(Dialog::Palette(view)) = &app.dialog else {
            panic!()
        };
        assert_eq!(view.query.text, "１２：２");
        let action = view.action().unwrap();
        app.action(action);
        let Document::Notes(n) = &app.document else {
            panic!()
        };
        assert_eq!(n.editor.cursor, n.editor.text.len() - 1);
    }

    #[test]
    fn line_jump_from_preview_preserves_unsaved_text_and_rejects_stale_hits() {
        let mut app = App::new(true, Vec::new()).unwrap();
        let Document::Notes(n) = &mut app.document else {
            panic!()
        };
        let text = "甲\r\ne\u{301}👩‍🔧列\r尾";
        n.editor = Editor::default();
        n.editor.insert(text);
        n.dirty = true;
        n.editor.select(0..3);
        let revision = n.editor.revision;
        app.action(Action::TogglePreview);
        app.action(Action::Preview);
        let key = Key::Character("G".into());
        let ctrl = ModifiersState::CONTROL;
        assert!(!app.navigation_key(&key, ctrl | ModifiersState::SHIFT, false));
        assert!(app.navigation_key(&key, ctrl, true));
        assert!(app.dialog.is_none());
        assert!(app.navigation_key(&key, ctrl, false));
        app.ime("2".into(), true);
        let Some(Dialog::Palette(view)) = &app.dialog else {
            panic!()
        };
        let stale = view.action().unwrap();
        app.ime("：".into(), false);
        app.action(stale.clone());
        assert!(app.dialog.is_some());
        app.ime("：３".into(), true);
        app.action(stale);
        let Some(Dialog::Palette(view)) = &app.dialog else {
            panic!()
        };
        let current = view.action().unwrap();
        app.action(current);
        assert!(app.dialog.is_none() && app.focus == Focus::Editor);
        let Document::Notes(n) = &app.document else {
            panic!()
        };
        let offset = text.find('列').unwrap();
        assert_eq!(n.editor.selection(), offset..offset);
        assert_eq!(n.editor.revision, revision);
        assert_eq!(n.editor.text, text);
        assert!(n.dirty && n.preview.enabled);
    }

    #[test]
    fn line_jump_from_palette_cancels_or_refuses_a_reloaded_document() {
        let mut app = App::new(true, Vec::new()).unwrap();
        let Document::Notes(n) = &mut app.document else {
            panic!()
        };
        n.editor = Editor::new("甲\n乙".into());
        n.editor.select(0..3);
        n.editor.preedit = "乙".into();
        app.action(Action::GoToLine);
        assert!(app.dialog.is_none());
        app.clear_preedit();
        app.action(Action::Palette);
        app.ime("行号".into(), true);
        let Some(Dialog::Palette(view)) = &app.dialog else {
            panic!()
        };
        let command = view.action().unwrap();
        app.action(command);
        app.ime("3".into(), true);
        let Some(Dialog::Palette(view)) = &app.dialog else {
            panic!()
        };
        assert_eq!(view.catalog.title(), "跳转到行");
        assert!(view.action().is_none());
        app.action(Action::Cancel);
        let Document::Notes(n) = &app.document else {
            panic!()
        };
        assert_eq!(n.editor.selection(), 0..3);
        app.action(Action::GoToLine);
        app.ime("2".into(), true);
        let Some(Dialog::Palette(view)) = &app.dialog else {
            panic!()
        };
        let stale = view.action().unwrap();
        let Document::Notes(n) = &mut app.document else {
            panic!()
        };
        n.editor = Editor::new("乙".into());
        app.action(stale);
        assert!(matches!(app.dialog, Some(Dialog::Error(_))));
        let Document::Notes(n) = &app.document else {
            panic!()
        };
        assert_eq!(n.editor.cursor, 0);
    }

    #[test]
    fn outline_jumps_from_preview_to_an_unsaved_heading_without_an_edit() {
        let source = concat!(
            "---\r\nmeta: abc\r\n---\r\n\r\n",
            "# 项目 🙂\r\n\r\n",
            "```md\r\n## 隐藏\r\n```\r\n\r\n",
            "## *进度* Review\r\n正文\r\n\r\n",
            "进度 Review\r\n---------\r\n",
        );
        let mut app = App::new(true, Vec::new()).unwrap();
        let Document::Notes(n) = &mut app.document else {
            panic!()
        };
        n.editor = Editor::default();
        n.editor.insert(source);
        n.dirty = true;
        let revision = n.editor.revision;
        let first = source.find("## *进度").unwrap();
        let second = source.rfind("进度").unwrap();
        n.editor.select(first..first + 3);
        app.action(Action::TogglePreview);
        app.action(Action::Preview);
        let ctrl = ModifiersState::CONTROL;
        let mods = ctrl | ModifiersState::SHIFT;
        let key = Key::Character("O".into());
        assert!(!app.navigation_key(&key, ctrl, false));
        assert!(app.navigation_key(&key, mods, true));
        assert!(app.dialog.is_none());
        assert!(app.navigation_key(&key, mods, false));
        let Some(Dialog::Palette(view)) = &app.dialog else {
            panic!()
        };
        assert_eq!(view.matches, [0, 1, 2]);
        assert_eq!(view.selected, 1);
        assert_eq!(view.catalog.depth(1), 1);
        assert_eq!(view.catalog.row(1), ("进度 Review", Some("H2 · 第 11 行")));
        let stale = view.action().unwrap();
        app.ime("进度".into(), false);
        app.action(stale.clone());
        assert!(app.dialog.is_some());
        app.ime("h2 REVIEW 进度".into(), true);
        app.action(stale);
        let Some(Dialog::Palette(view)) = &mut app.dialog else {
            panic!()
        };
        assert_eq!(view.matches, [1, 2]);
        view.move_selection(1);
        let selected = view.action().unwrap();
        app.action(selected);
        assert!(app.dialog.is_none() && app.focus == Focus::Editor);
        let Document::Notes(n) = &app.document else {
            panic!()
        };
        assert_eq!(n.editor.selection(), second..second);
        assert_eq!(n.editor.text, source);
        assert_eq!(n.editor.revision, revision);
        assert!(n.dirty && n.preview.enabled);
    }

    #[test]
    fn outline_palette_cancels_and_rejects_stale_document_with_reused_revision() {
        let mut app = App::new(true, Vec::new()).unwrap();
        let Document::Notes(n) = &mut app.document else {
            panic!()
        };
        n.editor = Editor::new("## Alpha\n\n## Beta\n".into());
        n.editor.select(3..8);
        n.editor.preedit = "词".into();
        app.action(Action::Outline);
        assert!(app.dialog.is_none());
        app.clear_preedit();
        app.action(Action::Palette);
        app.ime("大纲".into(), true);
        let Some(Dialog::Palette(view)) = &app.dialog else {
            panic!()
        };
        let command = view.action().unwrap();
        app.action(command);
        let Some(Dialog::Palette(view)) = &app.dialog else {
            panic!()
        };
        assert_eq!(view.catalog.title(), "文档大纲");
        app.ime("missing".into(), true);
        let Some(Dialog::Palette(view)) = &app.dialog else {
            panic!()
        };
        assert!(view.action().is_none());
        app.action(Action::Cancel);
        let Document::Notes(n) = &app.document else {
            panic!()
        };
        assert_eq!(n.editor.selection(), 3..8);
        app.action(Action::Outline);
        let Some(Dialog::Palette(view)) = &mut app.dialog else {
            panic!()
        };
        view.move_selection(1);
        let stale = view.action().unwrap();
        let Document::Notes(n) = &mut app.document else {
            panic!()
        };
        n.editor = Editor::new("短".into());
        app.action(stale);
        assert!(matches!(app.dialog, Some(Dialog::Error(_))));
        let Document::Notes(n) = &app.document else {
            panic!()
        };
        assert_eq!(n.editor.cursor, 0);
    }

    #[test]
    fn outline_pointer_selects_visible_filtered_row_and_respects_parser_limits() {
        use jwm_markdown::source_outline::MAX_HEADINGS;
        let mut app = App::new(true, Vec::new()).unwrap();
        let Document::Notes(n) = &mut app.document else {
            panic!()
        };
        n.editor = Editor::new("# Heading\n".repeat(MAX_HEADINGS + 1));
        app.action(Action::Outline);
        let Some(Dialog::Palette(view)) = &app.dialog else {
            panic!()
        };
        assert_eq!(view.matches.len(), MAX_HEADINGS);
        assert!(view.catalog.title().contains("仅显示"));
        app.ime("第 152 行".into(), true);
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 720, 480).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        app.draw(&cr, 720., 480., false);
        let rect = app
            .hits
            .iter()
            .find(|hit| hit.label.contains("第 152 行"))
            .unwrap()
            .rect;
        app.motion(rect.x + 5., rect.y + 5.);
        app.press(ModifiersState::empty());
        assert!(app.dialog.is_none());
        let Document::Notes(n) = &mut app.document else {
            panic!()
        };
        assert_eq!(n.editor.position(), (152, 1));
        n.editor = Editor::new("a".repeat(crate::preview::MAX_PREVIEW_BYTES + 1));
        app.action(Action::Outline);
        assert!(matches!(&app.dialog, Some(Dialog::Error(msg)) if msg.contains("256 KiB")));
    }

    #[test]
    fn palette_save_retains_external_conflict_guard() {
        let path = std::env::temp_dir().join(format!("jwm-palette-save-{}.md", std::process::id()));
        std::fs::write(&path, "original").unwrap();
        let mut app = App::new(true, vec![path.clone()]).unwrap();
        app.ime("draft ".into(), true);
        std::fs::write(&path, "replacement").unwrap();
        app.action(Action::Palette);
        let Some(Dialog::Palette(palette)) = &app.dialog else {
            panic!()
        };
        let palette::Catalog::Commands(commands) = &palette.catalog else {
            panic!("expected command palette");
        };
        let index = commands
            .iter()
            .position(|entry| entry.id == Action::Save)
            .unwrap();
        let action = Action::PaletteExecute(index, palette.session, palette.query.revision);
        app.action(action);
        assert!(app.dialog.is_some());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "replacement");
        let Document::Notes(notes) = &app.document else {
            panic!()
        };
        assert!(notes.dirty);
        assert_eq!(notes.editor.text, "draft original");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn palette_clear_respects_query_session_and_ime_then_refocuses_the_field() {
        let mut app = App::new(true, Vec::new()).unwrap();
        let clear = |app: &App| {
            let Some(Dialog::Palette(view)) = &app.dialog else {
                panic!()
            };
            view.clear_action().unwrap()
        };
        app.action(Action::Palette);
        app.ime("查".into(), true);
        let old = clear(&app);
        app.ime("找".into(), true);
        app.action(old);
        assert_eq!(app.active_editor().unwrap().text, "查找");
        let old = clear(&app);
        app.action(Action::Cancel);
        app.action(Action::Palette);
        app.ime("搜".into(), true);
        app.ime("索".into(), true);
        app.action(old);
        assert_eq!(app.active_editor().unwrap().text, "搜索");
        let current = clear(&app);
        app.ime("输入".into(), false);
        app.action(current);
        assert_eq!(app.active_editor().unwrap().preedit, "输入");
        assert_eq!(app.active_editor().unwrap().text, "搜索");
        app.clear_preedit();

        let cr = cairo::Context::new(
            cairo::ImageSurface::create(cairo::Format::ARgb32, 540, 360).unwrap(),
        )
        .unwrap();
        app.draw(&cr, 540., 360., false);
        let hit = app
            .hits
            .iter()
            .find(|hit| matches!(hit.action, Action::PaletteClear(..)))
            .unwrap()
            .rect;
        let field = app
            .hits
            .iter()
            .find(|hit| hit.action == Action::PaletteField)
            .unwrap()
            .rect;
        assert!(field.x + field.w <= hit.x);
        app.motion(hit.x + hit.w * 0.5, hit.y + hit.h * 0.5);
        app.press(ModifiersState::empty());
        let Some(Dialog::Palette(view)) = &app.dialog else {
            panic!()
        };
        assert!(view.query.text.is_empty() && !view.matches.is_empty());
        assert!(view.clear_action().is_none());
        assert_eq!(view.selected, 0);
        assert_eq!(app.ime_target(), 6);
    }

    #[test]
    fn outline_resizes_at_last_result_without_empty_rows_or_overlapping_controls() {
        let mut app = App::new(true, Vec::new()).unwrap();
        let Document::Notes(notes) = &mut app.document else {
            panic!()
        };
        notes.editor = Editor::new("###### 长标题\n## 第二级\n".repeat(30));
        app.action(Action::Outline);
        let cr = cairo::Context::new(
            cairo::ImageSurface::create(cairo::Format::ARgb32, 960, 680).unwrap(),
        )
        .unwrap();
        for (width, height) in [(540., 360.), (960., 680.)] {
            app.draw(&cr, width, height, false);
            let Some(Dialog::Palette(view)) = &mut app.dialog else {
                panic!()
            };
            view.move_selection(isize::MAX);
            assert_eq!(view.offset + view.page_size, view.matches.len());
            let page_size = view.page_size;
            app.draw(&cr, width, height, false);
            assert_eq!(app.hits.len(), page_size + 2);
            for pair in app.hits.windows(2) {
                assert!(pair[0].rect.y + pair[0].rect.h <= pair[1].rect.y);
            }
        }
    }

    #[test]
    fn palette_preserves_editor_and_rejects_stale_query_and_scope() {
        let mut app = App::new(true, Vec::new()).unwrap();
        let Document::Notes(notes) = &mut app.document else {
            panic!()
        };
        notes.editor = Editor::new("unchanged draft".into());
        notes.editor.cursor = 4;
        let revision = notes.editor.revision;
        app.action(Action::Palette);
        let Some(Dialog::Palette(palette)) = &mut app.dialog else {
            panic!()
        };
        let stale = palette.action().unwrap();
        palette.query.insert("preview");
        palette.refresh();
        app.action(stale);
        assert!(matches!(app.dialog, Some(Dialog::Palette(_))));
        app.action(Action::Palette);
        let Document::Notes(notes) = &app.document else {
            panic!()
        };
        assert_eq!(notes.editor.text, "unchanged draft");
        assert_eq!(notes.editor.cursor, 4);
        assert_eq!(notes.editor.revision, revision);
        app.action(Action::Palette);
        let Some(Dialog::Palette(palette)) = &mut app.dialog else {
            panic!()
        };
        palette.query.insert("preview");
        palette.refresh();
        let action = palette.action().unwrap();
        let Document::Notes(notes) = &mut app.document else {
            panic!()
        };
        notes.editor.insert("new revision");
        app.action(action);
        assert!(matches!(app.dialog, Some(Dialog::Error(_))));
    }

    #[test]
    fn picker_reveals_keyboard_row_in_both_directions() {
        let mut picker = Picker {
            mode: PickerMode::Notes,
            path: Editor::default(),
            exact_path: None,
            entries: vec![PathBuf::new(); 12],
            offset: 0,
            selected: None,
        };
        picker.reveal(11, 9);
        assert_eq!((picker.selected, picker.offset), (Some(11), 3));
        picker.reveal(9, 9);
        assert_eq!((picker.selected, picker.offset), (Some(9), 3));
        picker.reveal(1, 9);
        assert_eq!((picker.selected, picker.offset), (Some(1), 1));
        picker.reveal(12, 9);
        assert_eq!((picker.selected, picker.offset), (Some(11), 3));
    }

    #[test]
    fn picker_only_returns_keyboard_focus_on_a_path_field_click() {
        let mut app = App::new(false, Vec::new()).unwrap();
        app.action(Action::Open);
        app.dialog_focus = Some(1);
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 600).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        app.draw(&cr, 900., 600., false);
        assert_eq!(app.ime_target(), 0);

        app.motion(8., 8.);
        assert!(!app.press(ModifiersState::empty()));
        assert_eq!(app.dialog_focus, Some(1));
        assert_eq!(app.ime_target(), 0);

        let field = app
            .hits
            .iter()
            .find(|hit| hit.action == Action::PickerPath)
            .unwrap()
            .rect;
        app.motion(field.x + field.w / 2., field.y + field.h / 2.);
        assert!(!app.press(ModifiersState::empty()));
        assert_eq!(app.dialog_focus, None);
        assert_eq!(app.ime_target(), 3);
        assert!(app.effects.is_empty());
    }

    #[test]
    fn picker_wheel_browsing_keeps_the_keyboard_target() {
        let mut app = App::new(false, Vec::new()).unwrap();
        app.picker(PickerMode::Notes);
        let paths: Vec<PathBuf> = (0..20)
            .map(|i| format!("wheel-{i:02}.txt").into())
            .collect();
        let Some(Dialog::Picker(picker)) = &mut app.dialog else {
            panic!("expected picker");
        };
        picker.entries.clone_from(&paths);
        picker.reveal(1, 9);
        app.dialog_focus = Some(PICKER_LIST_FOCUS);
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 600).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        app.draw(&cr, 900., 600., false);

        let field = app
            .hits
            .iter()
            .find(|hit| hit.action == Action::PickerPath)
            .unwrap()
            .rect;
        app.motion(field.x + 1., field.y + 1.);
        app.scroll((0., -1.), ModifiersState::empty());
        assert!(matches!(
            &app.dialog,
            Some(Dialog::Picker(p)) if p.offset == 0 && p.selected == Some(1)
        ));

        let list = app.picker_list_rect(app.picker_rows());
        app.motion(list.x + 1., list.y + 1.);
        app.scroll((0., -1.), ModifiersState::empty());
        app.draw(&cr, 900., 600., false);
        assert!(matches!(
            &app.dialog,
            Some(Dialog::Picker(p)) if p.offset == 3 && p.selected == Some(1)
        ));
        let enter = Key::Named(NamedKey::Enter);
        assert!(app.picker_list_key(&enter, false));
        assert!(app.effects.is_empty());
        assert!(matches!(
            &app.dialog,
            Some(Dialog::Picker(p)) if p.offset == 1 && p.selected == Some(1)
        ));

        app.scroll((0., -1.), ModifiersState::empty());
        assert!(app.picker_list_key(&Key::Named(NamedKey::ArrowDown), false));
        assert!(matches!(
            &app.dialog,
            Some(Dialog::Picker(p)) if p.offset == 2 && p.selected == Some(2)
        ));
        assert!(app.picker_list_key(&enter, false));
        assert!(matches!(
            app.effects.as_slice(),
            [Effect::OpenNote(path)] if path == &paths[2]
        ));
    }

    #[test]
    fn picker_uses_exact_selected_path_until_the_field_is_edited() {
        let dir = std::env::temp_dir().join(format!("jwm-picker-exact-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let original = dir.join("note.txt ");
        let other = dir.join("note.txt");
        std::fs::write(&original, "selected").unwrap();
        std::fs::write(&other, "typed").unwrap();
        let mut app = App::new(true, vec![other.clone()]).unwrap();

        app.action(Action::Open);
        app.action(Action::Entry(original.clone()));
        app.action(Action::Accept);
        assert!(matches!(
            app.effects.pop(),
            Some(Effect::OpenNote(path)) if path == original
        ));

        app.action(Action::Open);
        app.action(Action::Entry(original));
        let Some(Dialog::Picker(picker)) = &mut app.dialog else {
            panic!("expected file picker");
        };
        picker.path.select_all();
        app.ime(other.to_string_lossy().into_owned(), true);
        app.action(Action::Accept);
        assert!(matches!(
            app.effects.pop(),
            Some(Effect::OpenNote(path)) if path == other
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn image_picker_lists_folders_first_and_sorts_numbered_names_naturally() {
        let dir = std::env::temp_dir().join(format!("jwm-picker-sort-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        for name in ["album10", "album2"] {
            std::fs::create_dir(dir.join(name)).unwrap();
        }
        for name in ["frame10.png", "Frame2.PNG", "notes.txt"] {
            std::fs::write(dir.join(name), "").unwrap();
        }
        let mut picker = Picker {
            mode: PickerMode::Images,
            path: Editor::new(dir.to_string_lossy().into_owned()),
            exact_path: None,
            entries: Vec::new(),
            offset: 10,
            selected: None,
        };
        picker.refresh();

        assert_eq!(
            picker.entries,
            ["album2", "album10", "Frame2.PNG", "frame10.png"]
                .map(|name| dir.join(name))
                .to_vec()
        );
        assert_eq!(picker.offset, 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn image_zoom_steps_preserve_the_center_detail_after_panning() {
        let mut app = App::new(false, Vec::new()).unwrap();
        let Document::Image(viewer) = &mut app.document else {
            unreachable!()
        };
        viewer.image = Some(cairo::ImageSurface::create(cairo::Format::ARgb32, 800, 600).unwrap());
        viewer.fit = false;
        viewer.zoom = 2.;
        viewer.pan = (120., -60.);

        app.action(Action::ZoomIn);
        let Document::Image(viewer) = &app.document else {
            unreachable!()
        };
        assert_eq!(viewer.zoom, 2.5);
        assert_eq!(viewer.pan, (150., -75.));

        app.action(Action::ZoomOut);
        let Document::Image(viewer) = &app.document else {
            unreachable!()
        };
        assert_eq!(viewer.zoom, 2.);
        assert_eq!(viewer.pan, (120., -60.));
    }

    #[test]
    fn image_pan_uses_both_axes_but_picker_and_zoom_ignore_horizontal_scroll() {
        let mut app = App::new(false, Vec::new()).unwrap();
        let Document::Image(viewer) = &mut app.document else {
            unreachable!()
        };
        viewer.image = Some(cairo::ImageSurface::create(cairo::Format::ARgb32, 800, 600).unwrap());
        viewer.fit = false;
        viewer.zoom = 2.;
        app.scroll((2., -1.), ModifiersState::empty());
        app.scroll((-1., 0.), ModifiersState::empty());
        app.scroll((3., 0.), ModifiersState::CONTROL);
        let Document::Image(viewer) = &app.document else {
            unreachable!()
        };
        assert_eq!(viewer.pan, (36., -36.));
        assert_eq!(viewer.zoom, 2.);

        app.dialog = Some(Dialog::Picker(Box::new(Picker {
            mode: PickerMode::Images,
            path: Editor::new(String::new()),
            exact_path: None,
            entries: vec![PathBuf::new(); 20],
            offset: 2,
            selected: None,
        })));
        let list = app.picker_list_rect(app.picker_rows());
        app.motion(list.x + 1., list.y + 1.);
        app.scroll((-3., 0.), ModifiersState::empty());
        assert!(matches!(&app.dialog, Some(Dialog::Picker(p)) if p.offset == 2));
        app.scroll((-3., -1.), ModifiersState::empty());
        assert!(matches!(&app.dialog, Some(Dialog::Picker(p)) if p.offset == 5));
    }

    #[test]
    fn notes_wheel_scroll_stays_inside_content_and_reverses_at_preview_edge() {
        let dir = std::env::temp_dir().join(format!("jwm-notes-wheel-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("preview.md");
        std::fs::write(&path, "# Heading\n\nA paragraph.\n\n".repeat(100)).unwrap();
        let mut app = App::new(true, vec![path]).unwrap();
        app.action(Action::TogglePreview);
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 410).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        app.draw(&cr, 900., 410., false);

        let offsets = |app: &App| match &app.document {
            Document::Notes(n) => (n.editor.scroll, n.preview.scroll),
            _ => unreachable!(),
        };
        let plain = ModifiersState::empty();
        app.pointer = (200., 2.);
        app.scroll((0., -2.), plain);
        app.pointer = (700., 2.);
        app.scroll((0., -2.), plain);
        assert_eq!(offsets(&app), (0., 0.), "chrome cannot scroll either pane");

        app.pointer = (700., 180.);
        app.scroll((0., -10000.), plain);
        let (editor, bottom) = offsets(&app);
        assert_eq!(editor, 0.);
        assert!(bottom > 36. && bottom < 360000.);
        app.scroll((0., 0.5), plain);
        assert_eq!(offsets(&app), (0., bottom - 18.));
        app.scroll((3., 0.), plain);
        assert_eq!(offsets(&app), (0., bottom - 18.));

        app.pointer = (200., 180.);
        app.scroll((0., -1.), plain);
        assert_eq!(offsets(&app), (36., bottom - 18.));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn preview_focus_shortcut_respects_visibility_modifiers_and_repeat() {
        let dir = std::env::temp_dir().join(format!("jwm-preview-focus-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("preview.md");
        std::fs::write(&path, "source text").unwrap();
        let mut app = App::new(true, vec![path]).unwrap();
        let f6 = Key::Named(NamedKey::F6);
        let plain = ModifiersState::empty();
        assert!(!app.preview_focus_key(&f6, plain, false));

        app.action(Action::TogglePreview);
        assert!(!app.preview_focus_key(&f6, ModifiersState::SHIFT, false));
        let Document::Notes(n) = &mut app.document else {
            unreachable!()
        };
        n.editor.select(0..6);
        app.ime("pending".into(), false);
        assert!(app.preview_focus_key(&f6, plain, false));
        assert_eq!(app.ime_target(), 0);
        assert!(app.preview_focus_key(&f6, plain, true));
        assert_eq!(app.ime_target(), 0);
        app.ime("ignored".into(), true);
        assert!(app.preview_focus_key(&f6, plain, false));
        assert_eq!(app.ime_target(), 1);
        let Document::Notes(n) = &app.document else {
            unreachable!()
        };
        assert_eq!(n.editor.text, "source text");
        assert!(n.editor.preedit.is_empty());

        app.ime("new".into(), true);
        let Document::Notes(n) = &app.document else {
            unreachable!()
        };
        assert_eq!(n.editor.text, "new text", "source selection was preserved");
        app.action(Action::Find);
        assert!(!app.preview_focus_key(&f6, plain, false));
        assert_eq!(app.ime_target(), 4);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn focused_markdown_preview_scrolls_by_key_without_editing_source() {
        let dir = std::env::temp_dir().join(format!("jwm-preview-keys-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("preview.md");
        let source = "# Heading\n\nThis is a Markdown paragraph.\n\n".repeat(100);
        std::fs::write(&path, &source).unwrap();

        let mut app = App::new(true, vec![path]).unwrap();
        app.action(Action::TogglePreview);
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 410).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        app.draw(&cr, 900., 410., false);
        let scroll = |app: &App| match &app.document {
            Document::Notes(n) => n.preview.scroll,
            _ => unreachable!(),
        };
        let key =
            |app: &mut App, k| app.preview_scroll_key(&Key::Named(k), ModifiersState::empty());
        key(&mut app, NamedKey::PageDown);
        assert_eq!(scroll(&app), 0., "editor focus must not scroll the preview");
        app.action(Action::Preview);
        assert_eq!(app.ime_target(), 0);
        key(&mut app, NamedKey::ArrowDown);
        assert_eq!(scroll(&app), 36.);
        key(&mut app, NamedKey::PageDown);
        let page = scroll(&app);
        assert!(page > 72.);
        key(&mut app, NamedKey::End);
        let end = scroll(&app);
        assert!(end > page);
        key(&mut app, NamedKey::PageDown);
        assert_eq!(scroll(&app), end, "scroll must clamp before the next paint");
        key(&mut app, NamedKey::PageUp);
        assert!(scroll(&app) < end);
        key(&mut app, NamedKey::Home);
        key(&mut app, NamedKey::ArrowUp);
        assert_eq!(scroll(&app), 0.);
        let Document::Notes(n) = &app.document else {
            unreachable!()
        };
        assert_eq!(n.editor.text, source);
        assert_eq!(n.editor.revision, 0);
        assert!(!n.dirty);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn external_reload_preserves_dirty_input_and_reuses_current_disk_format() {
        let dir = std::env::temp_dir().join(format!("jwm-external-reload-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("external.md");
        let replacement = dir.join("replacement");
        std::fs::write(&path, "# Old\none\n").unwrap();
        let mut app = App::new(true, vec![path.clone()]).unwrap();
        let f5 = Key::Named(NamedKey::F5);
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 540, 360).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        app.draw(&cr, 540., 360., false);
        let hit = app
            .hits
            .iter()
            .find(|hit| hit.action == Action::ReloadExternal)
            .unwrap();
        let click = (hit.rect.x + 8., hit.rect.y + 8.);
        assert!(!app.hits.iter().any(|h| h.action == Action::RefreshNotebook));
        #[cfg(feature = "accessibility")]
        {
            let mut semantics = accessibility::Semantics::default();
            let tree = semantics.update(&app, 1.);
            assert!(tree.nodes.iter().any(|(_, node)| {
                node.label() == Some("从磁盘重新载入 (F5)")
                    && node.supports_action(accesskit::Action::Click)
            }));
        }
        app.action(Action::ToggleCodeView);
        app.action(Action::TogglePreview);
        let Document::Notes(n) = &mut app.document else {
            unreachable!()
        };
        n.editor.select(2..5);
        app.action(Action::Find);
        let Document::Notes(n) = &mut app.document else {
            unreachable!()
        };
        n.find.query.text = "Old".into();
        n.find.query.preedit = "待提交".into();
        std::fs::write(&replacement, b"\xef\xbb\xbf# New\r\nupdated\r\n").unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert!(app.refresh_key(&f5, ModifiersState::empty(), false));
        let Document::Notes(n) = &mut app.document else {
            unreachable!()
        };
        assert_eq!(n.editor.text, "# Old\none\n");
        assert_eq!(n.find.query.preedit, "待提交");
        n.find.query.preedit.clear();
        assert!(app.refresh_key(&f5, ModifiersState::empty(), true));
        app.pointer = click;
        app.press(ModifiersState::empty());
        let Document::Notes(n) = &mut app.document else {
            unreachable!()
        };
        assert_eq!(n.editor.text, "# New\nupdated\n");
        assert!(n.editor.monospace && n.preview.enabled);
        assert!(!n.dirty && !n.find.enabled);
        assert_eq!(n.editor.selection(), 5..5);
        assert_eq!(n.editor.position(), (1, 6));
        assert!(app.focus == Focus::Editor);

        // Same decoded text with a new inode preserves the current selection,
        // yet refreshes the etag so the next edit can be saved safely.
        n.editor.select(2..5);
        std::fs::write(&replacement, b"\xef\xbb\xbf# New\r\nupdated\r\n").unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert!(app.refresh_key(&f5, ModifiersState::empty(), false));
        let Document::Notes(n) = &mut app.document else {
            unreachable!()
        };
        assert_eq!(n.editor.selection(), 2..5);
        n.editor.insert("Local");
        n.edited();
        assert!(app.refresh_key(&f5, ModifiersState::empty(), false));
        assert!(matches!(app.dialog, Some(Dialog::Error(_))));
        app.action(Action::Cancel);
        let Document::Notes(n) = &mut app.document else {
            unreachable!()
        };
        assert!(n.dirty);
        assert_eq!(n.editor.text, "# Local\nupdated\n");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"\xef\xbb\xbf# New\r\nupdated\r\n"
        );
        n.save().unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"\xef\xbb\xbf# Local\r\nupdated\r\n"
        );

        std::fs::write(&path, [0xff]).unwrap();
        assert!(app.refresh_key(&f5, ModifiersState::empty(), false));
        assert!(matches!(app.dialog, Some(Dialog::Error(_))));
        let Document::Notes(n) = &app.document else {
            unreachable!()
        };
        assert!(!n.dirty);
        assert_eq!(n.editor.text, "# Local\nupdated\n");
        assert_eq!(std::fs::read(&path).unwrap(), [0xff]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refresh_existing_notebook_filter_observes_external_writes_without_saving_editor() {
        let dir = std::env::temp_dir().join(format!("jwm-external-refresh-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let current = dir.join("current.txt");
        let rename = dir.join("old-result.txt");
        let inplace = dir.join("hidden.txt");
        let new = dir.join("new.txt");
        std::fs::write(&current, "Needle current").unwrap();
        std::fs::write(&rename, "Needle rename").unwrap();
        std::fs::write(&inplace, "previously hidden").unwrap();
        let mut app = App::new(true, vec![current.clone()]).unwrap();
        let (send, ready) = std::sync::mpsc::channel();
        let due = if let Document::Notes(notes) = &mut app.document {
            notes.managed = true;
            notes.directory = dir.clone();
            notes.search.text = "needle".into();
            notes.refresh();
            assert_eq!(notes.rows.len(), 2);
            notes.editor = Editor::new("unsaved private buffer".into());
            notes.edited();
            notes.due
        } else {
            panic!("expected native Notes");
        };
        app.set_search_wake(std::sync::Arc::new(move || {
            let _ = send.send(());
        }));
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 960, 680).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        app.draw(&cr, 960., 680., false);
        assert!(app.hits.iter().any(|h| h.action == Action::RefreshNotebook));
        #[cfg(feature = "accessibility")]
        let (semantics, refresh) = {
            let mut semantics = accessibility::Semantics::default();
            let tree = semantics.update(&app, 1.);
            let refresh = tree
                .nodes
                .iter()
                .find_map(|(id, node)| {
                    (node.label() == Some("刷新列表 F5")
                        && node.supports_action(accesskit::Action::Click))
                    .then_some(*id)
                })
                .unwrap();
            (semantics, refresh)
        };
        std::fs::write(&inplace, "Needle edited in place").unwrap();
        let temp = dir.join("vim-write.tmp");
        std::fs::write(&temp, "Needle atomically added").unwrap();
        std::fs::rename(&temp, &new).unwrap();
        let renamed = dir.join("renamed.txt");
        std::fs::rename(&rename, &renamed).unwrap();

        assert!(app.refresh_key(&Key::Named(NamedKey::F5), ModifiersState::empty(), false));
        assert!(app.refresh_key(&Key::Named(NamedKey::F5), ModifiersState::empty(), true));
        assert!(app.focus == Focus::Editor);
        ready.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(app.poll_search());
        let Document::Notes(notes) = &app.document else {
            panic!("expected notebook");
        };
        assert_eq!(notes.search.text, "needle");
        assert_eq!(notes.rows.len(), 4);
        assert!(
            notes
                .rows
                .iter()
                .any(|(p, title)| p == &new && title == "Needle atomically added")
        );
        assert!(
            notes
                .rows
                .iter()
                .any(|(p, title)| p == &inplace && title == "Needle edited in place")
        );
        assert!(
            notes
                .rows
                .iter()
                .any(|(p, title)| p == &renamed && title == "Needle rename")
        );
        assert!(!notes.rows.iter().any(|(p, _)| p == &rename));
        assert_eq!(notes.editor.text, "unsaved private buffer");
        assert!(notes.dirty);
        assert_eq!(notes.due, due);
        assert_eq!(std::fs::read_to_string(current).unwrap(), "Needle current");
        #[cfg(feature = "accessibility")]
        {
            assert!(semantics.action(
                &mut app,
                accesskit::ActionRequest {
                    action: accesskit::Action::Click,
                    target_tree: accesskit::TreeId::ROOT,
                    target_node: refresh,
                    data: None,
                }
            ));
            ready.recv_timeout(Duration::from_secs(3)).unwrap();
            assert!(app.poll_search());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_as_defaults_follow_markdown_source_and_notebook_mode() {
        let dir =
            std::env::temp_dir().join(format!("jwm-save-as-extension-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        for (source, managed, expected) in [
            ("legacy.txt", false, "txt"),
            ("legacy.txt", true, "md"),
            ("source.md", false, "md"),
            ("source.MARKDOWN", false, "MARKDOWN"),
        ] {
            let path = dir.join(source);
            std::fs::write(&path, "Title").unwrap();
            let mut app = App::new(true, vec![path]).unwrap();
            if let Document::Notes(notes) = &mut app.document {
                notes.managed = managed;
            }
            app.picker(PickerMode::Save(false));
            let Some(Dialog::Picker(picker)) = app.dialog else {
                panic!("Missing picker")
            };
            assert!(picker.path.text.ends_with(&format!("Title.{expected}")));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn autosave_tick_keeps_existing_sidebar_pixels_until_new_results_arrive() {
        let dir = std::env::temp_dir().join(format!("jwm-autosave-frame-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("current.txt");
        std::fs::write(&path, "Current title").unwrap();
        let mut app = App::new(true, vec![path.clone()]).unwrap();
        if let Document::Notes(notes) = &mut app.document {
            notes.managed = true;
            notes.directory = dir.clone();
            notes.refresh();
        }
        let (tx, rx) = std::sync::mpsc::channel();
        app.set_search_wake(std::sync::Arc::new(move || {
            let _ = tx.send(());
        }));
        let capture = |app: &mut App| {
            let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 960, 680).unwrap();
            {
                let cr = cairo::Context::new(&surface).unwrap();
                app.draw(&cr, 960., 680., false);
            }
            let stride = surface.stride() as usize;
            let data = surface.data().unwrap();
            // Exclude the title and search controls; examine the painted rows.
            (120..300)
                .flat_map(|y| data[y * stride..y * stride + 180 * 4].iter().copied())
                .collect::<Vec<_>>()
        };
        let before = capture(&mut app);
        assert!(
            app.hits
                .iter()
                .any(|hit| matches!(hit.action, Action::Note(..)))
        );
        if let Document::Notes(notes) = &mut app.document {
            notes.editor = crate::editor::Editor::new("Renamed title".into());
            notes.edited();
            notes.due = Some(Instant::now());
        }
        assert!(app.tick());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "Renamed title");
        assert_eq!(capture(&mut app), before);
        assert!(
            !app.hits
                .iter()
                .any(|hit| matches!(hit.action, Action::Note(..)))
        );
        rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(app.poll_search());
        assert_ne!(capture(&mut app), before);
        assert!(app.hits.iter().any(|hit| hit.label == "Renamed title"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn asynchronous_query_coalesces_and_rejects_old_hits_before_a_redraw() {
        let directory =
            std::env::temp_dir().join(format!("jwm-async-search-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let original = directory.join("current.txt");
        let result = directory.join("result.txt");
        std::fs::write(&original, "original").unwrap();
        std::fs::write(&result, "other note\n你好 ΑΘΉΝΑ").unwrap();
        let mut app = App::new(true, vec![original.clone()]).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        if let Document::Notes(notes) = &mut app.document {
            notes.managed = true;
            notes.directory = directory.clone();
            notes.refresh();
            notes.editor.insert("unsaved ");
            notes.edited();
        }
        app.set_search_wake(std::sync::Arc::new(move || {
            let _ = tx.send(());
        }));
        app.action(Action::Search);
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 960, 680).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        app.draw(&cr, 960., 680., false);
        let old_rect = app
            .hits
            .iter()
            .find_map(|h| {
                matches!(&h.action, Action::Note(path, _) if path == &result).then_some(h.rect)
            })
            .unwrap();
        #[cfg(feature = "accessibility")]
        let (mut semantics, old_button) = {
            use accesskit::{Action, Role};
            let mut semantics = accessibility::Semantics::default();
            let tree = semantics.update(&app, 1.);
            let old_button = tree
                .nodes
                .iter()
                .find_map(|(id, node)| {
                    (node.role() == Role::Button
                        && node.label() == Some("other note")
                        && node.supports_action(Action::Click))
                    .then_some(*id)
                })
                .unwrap();
            (semantics, old_button)
        };
        #[cfg(feature = "accessibility")]
        let click = |target_node| accesskit::ActionRequest {
            action: accesskit::Action::Click,
            target_tree: accesskit::TreeId::ROOT,
            target_node,
            data: None,
        };

        app.ime("你好".into(), false);
        assert!(matches!(&app.document, Document::Notes(n) if !n.search_pending()));
        app.ime("missing ".into(), true);
        if let Document::Notes(notes) = &mut app.document {
            // Both changes precede the next event-loop tick. Even if the first
            // worker has finished, it must not publish its now superseded rows.
            notes.search.select_all();
        }
        app.ime("αθήνα".into(), true);
        app.pointer = (old_rect.x + 5., old_rect.y + 5.);
        assert!(!app.press(ModifiersState::empty()));
        assert!(app.notebook_results_key(
            &Key::Named(NamedKey::ArrowDown),
            ModifiersState::empty(),
            false
        ));
        assert!(app.focus == Focus::Search);
        assert!(app.result_path.is_none());
        #[cfg(feature = "accessibility")]
        assert!(!semantics.action(&mut app, click(old_button)));
        assert_eq!(std::fs::read_to_string(&original).unwrap(), "original");

        let mut ready = false;
        for _ in 0..2 {
            rx.recv_timeout(Duration::from_secs(3)).unwrap();
            if app.poll_search() {
                ready = true;
                break;
            }
        }
        assert!(ready);
        assert!(
            matches!(&app.document, Document::Notes(n) if n.rows.len() == 1 && n.rows[0].0 == result)
        );
        // The old coordinate and old accessibility ID still must not save
        // anything or open a note, even though the same path matches again.
        assert!(!app.press(ModifiersState::empty()));
        #[cfg(feature = "accessibility")]
        assert!(!semantics.action(&mut app, click(old_button)));
        assert_eq!(std::fs::read_to_string(&original).unwrap(), "original");
        app.draw(&cr, 960., 680., false);
        #[cfg(feature = "accessibility")]
        {
            semantics.update(&app, 1.);
            assert!(!semantics.action(&mut app, click(old_button)));
        }
        assert!(app.notebook_results_key(
            &Key::Named(NamedKey::ArrowDown),
            ModifiersState::empty(),
            false
        ));
        assert!(app.notebook_results_key(
            &Key::Named(NamedKey::Enter),
            ModifiersState::empty(),
            false
        ));
        assert!(app.focus == Focus::Editor);
        assert!(
            matches!(&app.document, Document::Notes(n) if n.document.as_ref().unwrap().file.path() == Some(result))
        );
        assert_eq!(
            std::fs::read_to_string(&original).unwrap(),
            "unsaved original"
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn notebook_keyboard_open_preserves_identity_and_guards_save() {
        let directory =
            std::env::temp_dir().join(format!("jwm-result-keys-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let original = directory.join("current.txt");
        std::fs::write(&original, "original").unwrap();
        for i in 0..24 {
            std::fs::write(directory.join(format!("{i:02}.txt")), "same result title").unwrap();
        }
        let mut app = App::new(true, vec![original.clone()]).unwrap();
        let Document::Notes(n) = &mut app.document else {
            panic!("expected note")
        };
        n.managed = true;
        n.directory = directory.clone();
        n.refresh();
        app.action(Action::Search);
        app.ime("same result".to_owned(), true);
        app.ime("预编辑".to_owned(), false);
        let key = |app: &mut App, key, repeat| {
            app.notebook_results_key(&Key::Named(key), ModifiersState::empty(), repeat)
        };
        assert!(key(&mut app, NamedKey::ArrowDown, false));
        assert!(app.focus == Focus::Search);
        assert!(app.result_path.is_none());
        app.clear_preedit();
        assert!(key(&mut app, NamedKey::ArrowUp, false));
        assert!(app.focus == Focus::Results);
        assert_eq!(app.ime_target(), 0);
        app.ime("stale composition".to_owned(), true);
        let last = app.result_path.clone().unwrap();
        let Document::Notes(n) = &mut app.document else {
            panic!("expected note")
        };
        assert!(n.list_scroll > 0.);
        assert_eq!(n.editor.text, "original");
        assert_eq!(n.search.text, "same result");
        assert!(!n.dirty);
        assert_eq!(app.result_index(), app.result_index);
        let Document::Notes(n) = &mut app.document else {
            panic!("expected note");
        };
        n.rows.reverse();

        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 960, 680).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        app.draw(&cr, 960., 680., false);
        assert_eq!(app.result_path.as_ref(), Some(&last));
        assert!(
            app.hits
                .iter()
                .any(|hit| matches!(&hit.action, Action::Note(path, _) if path == &last))
        );
        #[cfg(feature = "accessibility")]
        {
            let mut semantics = accessibility::Semantics::default();
            let tree = semantics.update(&app, 1.);
            assert!(tree.nodes.iter().any(|(id, node)| {
                *id == tree.focus
                    && node.label() == Some("same result title")
                    && node.supports_action(accesskit::Action::Click)
            }));
        }
        // Manual scrolling may hide the selected row. Enter must reveal it
        // without opening (or writing) until a fresh Enter confirms it.
        app.pointer = (10., app.body().y + 80.);
        app.scroll((0., -100.), ModifiersState::empty());
        app.draw(&cr, 960., 680., false);
        assert!(
            !app.hits
                .iter()
                .any(|hit| matches!(&hit.action, Action::Note(path, _) if path == &last))
        );
        #[cfg(feature = "accessibility")]
        {
            let mut semantics = accessibility::Semantics::default();
            let tree = semantics.update(&app, 1.);
            assert!(
                tree.nodes.iter().any(|(id, node)| {
                    *id == tree.focus && node.role() == accesskit::Role::Window
                })
            );
        }
        assert!(key(&mut app, NamedKey::Enter, false));
        assert!(key(&mut app, NamedKey::Enter, true));
        assert!(app.focus == Focus::Results);
        let Document::Notes(n) = &app.document else {
            panic!("expected note")
        };
        assert_eq!(
            n.document.as_ref().unwrap().file.path().as_ref(),
            Some(&original)
        );
        assert_eq!(std::fs::read_to_string(&original).unwrap(), "original");
        app.draw(&cr, 960., 680., false);
        assert!(
            app.hits
                .iter()
                .any(|hit| matches!(&hit.action, Action::Note(path, _) if path == &last))
        );

        assert!(key(&mut app, NamedKey::ArrowDown, true));
        let target = app.result_path.clone().unwrap();
        assert_ne!(target, last);
        assert_eq!(app.result_index(), app.result_index);
        let Document::Notes(n) = &mut app.document else {
            panic!("expected note")
        };
        n.rows.retain(|(path, _)| path != &target);
        assert!(key(&mut app, NamedKey::Enter, false));
        assert!(app.result_path.is_none());
        assert!(app.focus == Focus::Results);
        assert!(key(&mut app, NamedKey::Enter, true));
        assert!(key(&mut app, NamedKey::ArrowDown, false));
        assert_eq!(app.result_path.as_ref(), Some(&last));

        let Document::Notes(n) = &mut app.document else {
            panic!("expected note")
        };
        n.editor.insert("pending ");
        n.edited();
        std::fs::write(&original, "external replacement with different length").unwrap();
        assert!(key(&mut app, NamedKey::Enter, false));
        assert!(matches!(app.dialog, Some(Dialog::Error(_))));
        assert!(key(&mut app, NamedKey::Enter, true));
        assert!(matches!(app.dialog, Some(Dialog::Error(_))));
        let Document::Notes(n) = &app.document else {
            panic!("expected note")
        };
        assert!(n.dirty);
        assert_eq!(n.editor.text, "pending original");
        assert_eq!(
            n.document.as_ref().unwrap().file.path().as_ref(),
            Some(&original)
        );

        app.action(Action::Cancel);
        let Document::Notes(n) = &mut app.document else {
            panic!("expected note")
        };
        n.load(original.clone()).unwrap();
        n.editor.insert("save me ");
        n.edited();
        assert!(key(&mut app, NamedKey::Enter, false));
        assert_eq!(app.ime_target(), 1);
        assert!(app.focus == Focus::Editor);
        assert!(key(&mut app, NamedKey::Enter, true));
        let Document::Notes(n) = &app.document else {
            panic!("expected note")
        };
        assert_eq!(n.editor.text, "same result title");
        assert_eq!(
            n.document.as_ref().unwrap().file.path().as_ref(),
            Some(&last)
        );
        assert_eq!(
            std::fs::read_to_string(original).unwrap(),
            "save me external replacement with different length"
        );
        assert!(!key(&mut app, NamedKey::Enter, false));
        assert!(app.effects.is_empty());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn ime_search_reveals_first_result_without_resetting_preedit_or_noop() {
        let directory = std::env::temp_dir().join(format!("jwm-ime-search-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let source = "正文保持不变";
        let current = directory.join("current.txt");
        std::fs::write(&current, source).unwrap();
        for i in 0..20 {
            std::fs::write(
                directory.join(format!("{i:02}.txt")),
                format!("项目 {i:02}"),
            )
            .unwrap();
        }
        let mut app = App::new(true, vec![current.clone()]).unwrap();
        if let Document::Notes(n) = &mut app.document {
            n.managed = true;
            n.directory = directory.clone();
            n.refresh();
            n.list_scroll = 480.;
        }
        app.action(Action::Search);
        app.ime("项".into(), false);
        if let Document::Notes(n) = &app.document {
            assert_eq!(n.list_scroll, 480.);
            assert_eq!(n.search.preedit, "项");
            assert_eq!(n.search.text, "");
        }
        app.ime("项目".into(), true);
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 960, 680).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        app.draw(&cr, 960., 680., false);
        let visible = app
            .hits
            .iter()
            .filter(|hit| matches!(hit.action, Action::Note(..)))
            .count();
        if let Document::Notes(n) = &app.document {
            let first = n.rows[0].0.clone();
            let first_visible = app
                .hits
                .iter()
                .any(|hit| matches!(&hit.action, Action::Note(path, _) if path == &first));
            eprintln!(
                "IME_SEARCH scroll={} rows={} visible={} first_visible={}",
                n.list_scroll,
                n.rows.len(),
                visible,
                first_visible
            );
            assert!(first_visible, "committed query must reveal first result");
            assert_eq!(n.list_scroll, 0.);
            assert_eq!(n.search.cursor, "项目".len());
            assert!(n.search.preedit.is_empty());
        }
        assert!(app.focus == Focus::Search);
        // Empty commit and an uninterrupted preedit must not jump a scrolled result list.
        if let Document::Notes(n) = &mut app.document {
            n.list_scroll = 240.;
        }
        app.ime(String::new(), true);
        app.ime("不存在".into(), false);
        if let Document::Notes(n) = &app.document {
            assert_eq!(n.list_scroll, 240.);
            assert_eq!(n.rows.len(), 20);
        }
        if let Document::Notes(n) = &mut app.document {
            n.search.select_all();
        }
        app.ime("不存在".into(), true);
        if let Document::Notes(n) = &app.document {
            assert!(n.rows.is_empty());
            assert_eq!(n.list_scroll, 0.);
        }
        // Committed empty replacement is a real edit, distinct from an empty no-op.
        if let Document::Notes(n) = &mut app.document {
            n.search.select_all();
        }
        app.ime(String::new(), true);
        if let Document::Notes(n) = &app.document {
            assert_eq!(n.rows.len(), 21);
            assert_eq!(n.list_scroll, 0.);
            assert_eq!(n.search.cursor, 0);
            assert_eq!(n.editor.text, source);
            assert_eq!(n.editor.revision, 0);
            assert!(!n.dirty);
        }
        assert!(app.focus == Focus::Search);
        assert!(app.effects.is_empty());
        assert_eq!(std::fs::read_to_string(&current).unwrap(), source);
        // Exercise the IME-to-keyboard transition through the result action.
        app.ime("项".into(), false);
        let result_key = |app: &mut App, key| {
            app.notebook_results_key(&Key::Named(key), ModifiersState::empty(), false)
        };
        assert!(result_key(&mut app, NamedKey::ArrowDown));
        assert!(app.focus == Focus::Search);
        app.ime("项目".into(), true);
        assert!(result_key(&mut app, NamedKey::ArrowDown));
        assert!(app.focus == Focus::Results);
        assert_eq!(app.ime_target(), 0);
        let target = app.result_path.clone().unwrap();
        let Document::Notes(n) = &mut app.document else {
            panic!("expected note")
        };
        assert_eq!(target, n.rows[0].0);
        n.editor.insert("待保存 ");
        n.edited();
        std::fs::write(&current, "externally replaced original contents").unwrap();
        assert!(result_key(&mut app, NamedKey::Enter));
        assert!(matches!(app.dialog, Some(Dialog::Error(_))));
        let Document::Notes(n) = &app.document else {
            panic!("expected note")
        };
        assert!(n.dirty);
        assert_eq!(n.editor.text, "待保存 正文保持不变");
        assert_eq!(
            n.document.as_ref().unwrap().file.path().as_ref(),
            Some(&current)
        );
        assert_eq!(
            std::fs::read_to_string(&current).unwrap(),
            "externally replaced original contents"
        );

        app.action(Action::Cancel);
        let Document::Notes(n) = &mut app.document else {
            panic!("expected note")
        };
        n.load(current.clone()).unwrap();
        n.editor.insert("已保存 ");
        n.edited();
        assert!(result_key(&mut app, NamedKey::Enter));
        assert!(app.focus == Focus::Editor);
        assert_eq!(app.ime_target(), 1);
        let Document::Notes(n) = &app.document else {
            panic!("expected note")
        };
        assert_eq!(n.document.as_ref().unwrap().file.path(), Some(target));
        assert_eq!(
            std::fs::read_to_string(&current).unwrap(),
            "已保存 externally replaced original contents"
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn code_view_status_preserves_external_file_bytes() {
        let path = std::env::temp_dir().join(format!("jwm-code-{}.tsx", std::process::id()));
        let source = "\u{feff}const value = <div>中</div>;\r\n";
        std::fs::write(&path, source).unwrap();
        let mut app = App::new(true, vec![path.clone()]).unwrap();
        if let Document::Notes(n) = &mut app.document {
            assert!(n.editor.monospace && n.preview.enabled);
            n.editor.cursor = n.editor.text.len();
            n.editor.anchor = n.editor.cursor;
            let status = n.editor_status();
            assert!(status.contains("行 2 · 字素列 1"));
            assert!(status.contains("UTF-8 BOM · CRLF"));
            assert!(!n.dirty);
            assert_eq!(n.editor.revision, 0);
            // Report the bytes the existing CRLF save mode would produce,
            // including unusual separators inserted by IME.
            let saved = n.editor.text.clone();
            for (text, expected) in [
                ("a\rb", "CR"),
                ("a\r\nb", "混合换行"),
                ("a\nb", "CRLF"),
                ("a", "无换行"),
            ] {
                n.editor.select_all();
                n.editor.insert(text);
                assert!(n.editor_status().contains(&format!("BOM · {expected} ·")));
            }
            n.editor.select_all();
            n.editor.insert(&saved);
        }
        app.action(Action::Save);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        app.action(Action::ToggleCodeView);
        if let Document::Notes(n) = &mut app.document {
            assert!(!n.editor.monospace);
            n.managed = true;
        }
        app.action(Action::ToggleCodeView);
        if let Document::Notes(n) = &mut app.document {
            assert!(!n.editor.monospace);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn document_find_selection_shortcut_keeps_the_source_clean() {
        let term = "编译🙂Error";
        let source = format!("{term}\n编译🙂error\n{term}");
        let filename = format!("jwm-find-selection-{}.txt", std::process::id());
        let path = std::env::temp_dir().join(filename);
        std::fs::write(&path, &source).unwrap();
        let mut app = App::new(true, vec![path.clone()]).unwrap();
        let start = source.rfind(term).unwrap();
        let Document::Notes(n) = &mut app.document else {
            unreachable!()
        };
        n.editor.anchor = source.len();
        n.editor.cursor = start;
        let key = Key::Character("e".into());
        let ctrl = ModifiersState::CONTROL;
        assert!(!app.find_selection_key(&key, ctrl | ModifiersState::SHIFT, false));
        assert!(app.find_selection_key(&key, ctrl, true));
        assert!(app.focus == Focus::Editor);
        assert!(app.find_selection_key(&key, ctrl, false));
        assert_eq!(app.ime_target(), 4);
        let Document::Notes(n) = &app.document else {
            unreachable!()
        };
        assert_eq!(n.find.query.text, term);
        assert_eq!(n.find.label(&n.editor), "2 / 2");
        assert_eq!((n.editor.cursor, n.editor.anchor), (start, source.len()));

        app.action(Action::FindNext(false));
        app.action(Action::FindClose);
        assert_eq!(app.ime_target(), 1);
        let Document::Notes(n) = &mut app.document else {
            unreachable!()
        };
        assert_eq!(n.editor.selection(), 0..term.len());
        assert_eq!(n.editor.revision, 0);
        assert!(!n.dirty);
        n.managed = true;
        assert!(!app.find_selection_key(&key, ctrl, false));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn document_find_keeps_source_clean_and_routes_ime_and_dialogs() {
        let path = std::env::temp_dir().join(format!("jwm-find-{}.txt", std::process::id()));
        std::fs::write(&path, "前猫 后猫").unwrap();
        let mut app = App::new(true, vec![path.clone()]).unwrap();
        app.action(Action::Find);
        assert!(app.focus == Focus::Find);
        assert_eq!(app.ime_target(), 4);
        app.ime("猫".into(), false);
        app.ime("猫\n".into(), true);
        if let Document::Notes(n) = &app.document {
            assert_eq!(n.find.total, 2);
            assert_eq!(n.find.query.text, "猫");
            assert_eq!(n.editor.selection(), 3..6);
            assert!(!n.dirty);
            assert_eq!(n.editor.revision, 0);
        }
        let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 960, 680).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        app.draw(&cr, 960., 680., false);
        drop(cr);
        assert!(app.hits.iter().any(|hit| hit.action == Action::FindField));
        if let Ok(output) = std::env::var("JWM_FIND_TEST_PNG") {
            let stride = surface.stride() as usize;
            let data = surface.data().unwrap();
            let mut image = image::RgbImage::new(960, 680);
            for (x, y, pixel) in image.enumerate_pixels_mut() {
                let i = y as usize * stride + x as usize * 4;
                let native = u32::from_ne_bytes(data[i..i + 4].try_into().unwrap());
                *pixel = image::Rgb([(native >> 16) as u8, (native >> 8) as u8, native as u8]);
            }
            image.save(output).unwrap();
        }
        app.action(Action::FindNext(false));
        app.action(Action::SaveAs(false));
        assert_eq!(app.ime_target(), 3);
        app.ime("/tmp/find-export".into(), true);
        app.action(Action::Cancel);
        assert_eq!(app.ime_target(), 4);
        app.action(Action::Save);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "前猫 后猫");
        app.action(Action::FindClose);
        assert_eq!(app.ime_target(), 1);
        app.ime("替换".into(), true);
        if let Document::Notes(n) = &app.document {
            assert_eq!(n.editor.text, "前猫 后替换");
            assert!(n.dirty);
            assert!(!n.find.enabled);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn trash_success_restores_editor_focus_when_preview_is_reset() {
        // Exercise both replacement paths without touching the user's trash.
        let dir = std::env::temp_dir().join(format!("jwm-preview-trash-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("note.txt");
        std::fs::write(&path, "next note").unwrap();
        let mut app = App::new(true, vec![path.clone()]).unwrap();
        if let Document::Notes(n) = &mut app.document {
            n.managed = true;
            n.directory = dir.clone();
            n.document = None;
        }
        for existing in [true, false] {
            if !existing {
                std::fs::remove_file(&path).unwrap();
                if let Document::Notes(n) = &mut app.document {
                    n.document = None;
                }
            }
            app.action(Action::TogglePreview);
            app.action(Action::Preview);
            app.action(Action::ConfirmTrash);
            assert!(app.dialog.is_none());
            assert!(app.focus == Focus::Editor);
            assert_eq!(app.ime_target(), 1);
            let Document::Notes(n) = &app.document else {
                panic!()
            };
            assert!(!n.preview.enabled);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn preview_is_read_only_and_preserves_source_save_and_focus() {
        let path = std::env::temp_dir().join(format!("jwm-preview-{}.md", std::process::id()));
        let source = "# JWM 文本编辑器\n\n**实时 Markdown** · 原生预览\n\n- [x] 独立滚动\n- [ ] TSX 沙箱\n\n```rust\nfn main() { println!(\"Hello\"); }\n```";
        std::fs::write(&path, source).unwrap();
        let mut app = App::new(true, vec![path.clone()]).unwrap();
        app.action(Action::TogglePreview);
        let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 960, 680).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        app.draw(&cr, 960., 680., false);
        drop(cr);
        if let Ok(output) = std::env::var("JWM_PREVIEW_TEST_PNG") {
            let stride = surface.stride() as usize;
            let data = surface.data().unwrap();
            let mut image = image::RgbImage::new(960, 680);
            for (x, y, pixel) in image.enumerate_pixels_mut() {
                let i = y as usize * stride + x as usize * 4;
                let native = u32::from_ne_bytes(data[i..i + 4].try_into().unwrap());
                *pixel = image::Rgb([(native >> 16) as u8, (native >> 8) as u8, native as u8]);
            }
            image.save(output).unwrap();
        }
        app.pointer = (750., 200.);
        app.press(ModifiersState::empty());
        assert!(app.focus == Focus::Preview);
        assert_eq!(app.ime_target(), 0);
        app.ime("must not insert".into(), true);
        let Document::Notes(n) = &app.document else {
            panic!()
        };
        assert_eq!(n.editor.text, source);
        assert!(!n.dirty);
        assert_eq!(n.editor.revision, 0);
        app.action(Action::SaveAs(false));
        assert_eq!(app.ime_target(), 3);
        app.ime("-path".into(), true);
        let Some(Dialog::Picker(picker)) = &app.dialog else {
            panic!()
        };
        assert!(picker.path.text.contains("-path"));
        app.action(Action::Cancel);
        assert_eq!(app.ime_target(), 0);
        let Document::Notes(n) = &app.document else {
            panic!()
        };
        assert_eq!(n.editor.text, source);
        assert!(!n.dirty);
        app.action(Action::TogglePreview);
        assert!(app.focus == Focus::Editor);
        assert_eq!(app.ime_target(), 1);
        app.ime("edited ".into(), true);
        app.action(Action::Save);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("edited {source}")
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn managed_autosave_conflict_defers_modal_and_recovers_only_current_dirty_buffer() {
        let dir =
            std::env::temp_dir().join(format!("jwm-autosave-conflict-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("source.txt");
        let occupied = dir.join("source (恢复副本).txt");
        std::fs::write(&path, "original").unwrap();
        std::fs::write(&occupied, "keep existing recovery").unwrap();
        let mut app = App::new(true, vec![path.clone()]).unwrap();
        if let Document::Notes(notes) = &mut app.document {
            notes.managed = true;
            notes.directory = dir.clone();
        }

        let make_due = |app: &mut App| {
            let Document::Notes(notes) = &mut app.document else {
                panic!("expected notes")
            };
            notes.due = Some(Instant::now());
        };
        app.ime("draft ".into(), true);
        let replacement = dir.join("external.tmp");
        std::fs::write(&replacement, "outside edit").unwrap();
        std::fs::rename(replacement, &path).unwrap();
        app.action(Action::Open);
        make_due(&mut app);
        app.tick();
        assert!(matches!(app.dialog, Some(Dialog::Picker(_))));
        assert_eq!(app.ime_target(), 3);
        let Document::Notes(notes) = &app.document else {
            panic!("expected notes")
        };
        assert!(notes.due.is_some());
        app.action(Action::Cancel);
        assert!(app.tick());
        assert!(app.conflict_is_current());
        assert_eq!(app.ime_target(), 0);
        let old_prompt = app.conflict_revision;
        let Document::Notes(notes) = &app.document else {
            panic!("expected notes")
        };
        assert!(notes.dirty && notes.due.is_none());
        assert_eq!(notes.editor.text, "draft original");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "outside edit");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);

        app.action(Action::KeepConflictCopy);
        assert!(
            matches!(app.effects.pop(), Some(Effect::KeepConflictCopy(id)) if id == old_prompt)
        );
        app.action(Action::Cancel);
        app.write_conflict_copy(old_prompt, |_| false);
        app.tick();
        assert!(app.dialog.is_none());
        assert_eq!(app.ime_target(), 1);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);

        app.ime("later ".into(), true);
        make_due(&mut app);
        app.tick();
        assert_ne!(app.conflict_revision, old_prompt);
        app.write_conflict_copy(old_prompt, |_| false);
        assert!(app.conflict_is_current());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);

        // Even a current dialog token cannot authorize a different revision.
        let Document::Notes(notes) = &mut app.document else {
            panic!("expected notes")
        };
        notes.editor.insert("new revision ");
        notes.edited();
        app.write_conflict_copy(app.conflict_revision, |_| false);
        assert!(!app.conflict_is_current());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        app.action(Action::Cancel);
        make_due(&mut app);
        app.tick();
        app.action(Action::KeepConflictCopy);
        let Some(Effect::KeepConflictCopy(current)) = app.effects.pop() else {
            panic!("missing recovery action")
        };
        app.write_conflict_copy(current, |_| false);
        assert!(app.dialog.is_none());
        assert!(app.focus == Focus::Editor);
        let Document::Notes(notes) = &app.document else {
            panic!("expected notes")
        };
        assert!(!notes.dirty && notes.due.is_none());
        let copy = notes.document.as_ref().unwrap().file.path().unwrap();
        assert_eq!(copy, dir.join("source (恢复副本 2).txt"));
        assert_eq!(
            std::fs::read_to_string(copy).unwrap(),
            "draft later new revision original"
        );
        assert_eq!(
            std::fs::read_to_string(occupied).unwrap(),
            "keep existing recovery"
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), "outside edit");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn managed_autosave_io_error_is_not_a_conflict() {
        let dir = std::env::temp_dir().join(format!("jwm-autosave-io-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("removed.txt");
        std::fs::write(&path, "original").unwrap();
        let mut app = App::new(true, vec![path.clone()]).unwrap();
        let Document::Notes(notes) = &mut app.document else {
            panic!("expected notes")
        };
        notes.managed = true;
        notes.editor.insert("draft ");
        notes.edited();
        notes.due = Some(Instant::now());
        std::fs::remove_file(path).unwrap();
        assert!(app.tick());
        assert!(matches!(app.dialog, Some(Dialog::Error(_))));
        assert!(!app.dialog_actions().contains(&Action::KeepConflictCopy));
        let Document::Notes(notes) = &app.document else {
            panic!("expected notes")
        };
        assert!(notes.dirty && notes.due.is_none());
        assert_eq!(notes.editor.text, "draft original");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn manual_save_persists_and_blocks_stale_rows_until_the_filter_settles() {
        use std::sync::{Arc, mpsc};
        let dir = std::env::temp_dir().join(format!("jwm-app-save-filter-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("source.txt");
        let other = dir.join("other.txt");
        std::fs::write(&path, "needle source").unwrap();
        std::fs::write(&other, "other needle").unwrap();
        let mut app = App::new(true, vec![path.clone()]).unwrap();
        let (send, ready) = mpsc::channel();
        let Document::Notes(notes) = &mut app.document else {
            panic!("expected notes");
        };
        notes.managed = true;
        notes.directory = dir.clone();
        notes.search.text = "needle".into();
        notes.refresh();
        assert_eq!(notes.rows.len(), 2);
        let generation = notes.current_rows().unwrap();
        notes.set_search_wake(Arc::new(move || {
            let _ = send.send(());
        }));
        notes.editor = Editor::new("no longer matches".into());
        notes.edited();

        app.action(Action::Save);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "no longer matches");
        let Document::Notes(notes) = &app.document else {
            panic!("expected notes");
        };
        assert!(notes.painted_refresh());
        assert_eq!(notes.rows.len(), 2);
        assert!(notes.current_rows().is_none());
        app.action(Action::Note(other.clone(), generation));
        let Document::Notes(notes) = &app.document else {
            panic!("expected notes");
        };
        assert_eq!(notes.editor.text, "no longer matches");
        ready.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(app.poll_search());
        let Document::Notes(notes) = &app.document else {
            panic!("expected notes");
        };
        assert_eq!(notes.rows, vec![(other, "other needle".into())]);
        assert!(notes.current_rows().is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn managed_dirty_close_requires_persistence_but_not_a_settled_filter() {
        use std::sync::{Arc, mpsc};
        let dir = std::env::temp_dir().join(format!("jwm-app-save-close-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("source.txt");
        for conflict in [false, true] {
            std::fs::write(&path, "original").unwrap();
            let mut app = App::new(true, vec![path.clone()]).unwrap();
            let (send, _ready) = mpsc::channel();
            let Document::Notes(notes) = &mut app.document else {
                panic!("expected notes");
            };
            notes.managed = true;
            notes.directory = dir.clone();
            notes.set_search_wake(Arc::new(move || {
                let _ = send.send(());
            }));
            notes.editor = Editor::new("local draft".into());
            notes.edited();
            if conflict {
                let replacement = dir.join("replacement");
                std::fs::write(&replacement, "outside edit").unwrap();
                std::fs::rename(&replacement, &path).unwrap();
            }

            app.close();
            let Document::Notes(notes) = &app.document else {
                panic!("expected notes");
            };
            if conflict {
                assert!(matches!(app.dialog, Some(Dialog::Unsaved)));
                assert!(app.effects.is_empty());
                assert!(notes.dirty);
                assert_eq!(notes.editor.text, "local draft");
                assert_eq!(std::fs::read_to_string(&path).unwrap(), "outside edit");
                assert!(!notes.search_pending());
            } else {
                assert!(matches!(app.effects.as_slice(), [Effect::Close]));
                assert!(app.dialog.is_none());
                assert!(!notes.dirty);
                assert_eq!(std::fs::read_to_string(&path).unwrap(), "local draft");
                assert!(notes.search_pending());
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn explicit_save_conflict_offers_a_copy_without_automatic_writes() {
        let directory =
            std::env::temp_dir().join(format!("jwm-app-recovery-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("source.md");
        std::fs::write(&path, "source").unwrap();
        let mut app = App::new(true, vec![path.clone()]).unwrap();
        app.ime("draft ".into(), true);
        let external = directory.join("external");
        std::fs::write(&external, "outside edit").unwrap();
        std::fs::rename(external, &path).unwrap();

        app.action(Action::Save);
        assert!(matches!(app.dialog, Some(Dialog::SaveConflict(_))));
        assert!(app.dialog_actions().contains(&Action::KeepConflictCopy));
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
        app.action(Action::Cancel);
        assert!(app.dialog.is_none());
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);

        app.action(Action::Save);
        app.action(Action::KeepConflictCopy);
        assert!(
            matches!(app.effects.as_slice(), [Effect::KeepConflictCopy(revision)] if *revision == app.conflict_revision)
        );
        app.write_conflict_copy(app.conflict_revision, |_| false);
        assert!(app.dialog.is_none());
        assert!(app.focus == Focus::Editor);
        let Document::Notes(notes) = &app.document else {
            panic!("expected notes editor");
        };
        let copy = notes.document.as_ref().unwrap().file.path().unwrap();
        assert_ne!(copy, path);
        assert_eq!(std::fs::read_to_string(copy).unwrap(), "draft source");
        assert_eq!(std::fs::read_to_string(path).unwrap(), "outside edit");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn composition_and_failed_save_keep_unsaved_text_in_the_window() {
        let path =
            std::env::temp_dir().join(format!("jwm-app-composition-{}.txt", std::process::id()));
        std::fs::write(&path, "original").unwrap();
        let mut app = App::new(true, vec![path.clone()]).unwrap();
        app.ime("备忘".into(), false);
        let Document::Notes(notes) = &app.document else {
            panic!()
        };
        assert_eq!(notes.editor.text, "original");
        assert!(!notes.dirty);
        app.ime("备忘".into(), true);
        app.close();
        assert!(matches!(app.dialog, Some(Dialog::Unsaved)));
        assert!(app.effects.is_empty());
        app.action(Action::Cancel);
        // A different inode guarantees an etag change even on coarse filesystems.
        let replacement = path.with_extension("replacement");
        std::fs::write(&replacement, "changed elsewhere").unwrap();
        std::fs::rename(replacement, &path).unwrap();
        app.action(Action::SaveClose);
        assert!(matches!(app.dialog, Some(Dialog::Error(_))));
        assert!(app.effects.is_empty());
        let Document::Notes(notes) = &app.document else {
            panic!()
        };
        assert_eq!(notes.editor.text, "备忘original");
        assert!(notes.dirty);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "changed elsewhere");
        std::fs::remove_file(path).unwrap();
    }
}
