//! 交互式截图功能 - 区域选择和保存

mod crop;

use super::capture_region::RegionDrag;
use crate::backend::api::Backend;
use crate::backend::common_define::{EventMaskBits, StdCursorKind};
use crate::backend::compositor_common::screenshot::screenshot_staging_path;
use crate::backend::compositor_common::screenshot_toolbar::{
    ScreenshotToolbar, ToolbarButton, ToolbarIcon,
};
use crate::core::types::Rect;
use crate::jwm::features::capture::CaptureTarget;
use crate::jwm::features::capture_plan::execute_fullscreen_capture;
use crate::jwm::features::connectivity;
use crate::jwm::features::deferred_grab::{DeferredGrab, DeferredGrabAction};
use crate::jwm::types::WMArgEnum;
use image::{Rgba, RgbaImage};
use log::{error, info, warn};
use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

const CLIPBOARD_HELPER_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CLIPBOARD_HELPER_STDERR_BYTES: usize = 64 * 1024;
const SCREENSHOT_FILE_TIMEOUT: Duration = Duration::from_secs(30);
const SCREENSHOT_FILE_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// Admit captures only while their completion watcher can be retained. Dropping
/// a live BackgroundJob handle does not stop its worker.
const MAX_SCREENSHOT_WATCHERS: usize = 4;

fn screenshot_watcher_capacity(pending: usize) -> Result<(), crate::backend::error::BackendError> {
    if pending >= MAX_SCREENSHOT_WATCHERS {
        Err(crate::backend::error::BackendError::Message(
            "screenshot busy: four completion watchers are already in flight".into(),
        ))
    } else {
        Ok(())
    }
}

/// A screenshot-specific owner. Ordinary BackgroundJob detachment does not
/// cancel its closure, so the private-output gate belongs to this main-loop
/// handle and is closed before shutdown can drop the backend or exec.
#[derive(Debug)]
pub struct ScreenshotCompletionJob {
    job: connectivity::BackgroundJob<ScreenshotCompletion>,
    cancellation: Option<crate::backend::compositor_common::screenshot::ScreenshotCancellation>,
}

impl ScreenshotCompletionJob {
    pub(crate) fn private(
        job: connectivity::BackgroundJob<ScreenshotCompletion>,
        cancellation: crate::backend::compositor_common::screenshot::ScreenshotCancellation,
    ) -> Self {
        Self {
            job,
            cancellation: Some(cancellation),
        }
    }
}

impl std::ops::Deref for ScreenshotCompletionJob {
    type Target = connectivity::BackgroundJob<ScreenshotCompletion>;
    fn deref(&self) -> &Self::Target {
        &self.job
    }
}

impl From<connectivity::BackgroundJob<ScreenshotCompletion>> for ScreenshotCompletionJob {
    fn from(job: connectivity::BackgroundJob<ScreenshotCompletion>) -> Self {
        Self {
            job,
            cancellation: None,
        }
    }
}

impl Drop for ScreenshotCompletionJob {
    fn drop(&mut self) {
        if let Some(cancellation) = &self.cancellation {
            cancellation.cancel();
        }
    }
}

/// What baking annotations into a published capture reports.
type BakeResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// What one queued capture eventually did, reported by its watcher job and
/// turned into a toast by the frame tick.
///
/// The compositor's readback/encode workers report through logs only, so
/// without this the user got no feedback at all for a finished screenshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreenshotCompletion {
    /// The PNG landed (file destination); carries the published path.
    Saved(String),
    /// The PNG landed (file destination), but the annotations could not be
    /// baked into it. The unannotated capture is intact at the carried path:
    /// the bake replaces the file atomically or not at all, so a failed
    /// re-encode (ENOSPC, EIO) loses the ink, never the screenshot.
    SavedWithoutAnnotations(String),
    /// Clipboard destination: PNG bytes are ready for the main loop.
    ///
    /// With an X11 `clipboard_image_sender`, the worker already offered
    /// (`offered = true`); the poll path still re-offers before recording,
    /// but a failed re-offer must not claim the screenshot failed — the
    /// clipboard already holds the PNG. Without a sender (Wayland),
    /// `offered = false` and the poll path owns the first native offer
    /// (`set_clipboard_png`, then `wl-copy`); that failure stays a Failed toast.
    CopiedToClipboard {
        png: Vec<u8>,
        /// True when the completion worker already landed the PNG on the
        /// clipboard (X11 image sender). False when the main-loop poll must
        /// make the first offer (Wayland / no sender).
        offered: bool,
        /// The annotations could not be baked in, so `png` is the capture
        /// without them. It is still a valid capture and is still offered,
        /// but the toast has to say the ink is gone, as
        /// [`Self::SavedWithoutAnnotations`] does for a file.
        annotations_lost: bool,
    },
    /// The capture never produced its file, or the clipboard publish failed.
    /// Carries what the toast body should say.
    Failed(String),
}

/// Whether the poll path should treat a clipboard-destination capture as a
/// success after attempting [`Jwm::offer_clipboard_png`].
///
/// A successful land always wins. A failed land still succeeds when the
/// worker already offered (X11 sender path) — the clipboard already has the
/// PNG, so a "Screenshot failed" toast would be a lie. When the worker never
/// offered (Wayland), a failed poll offer remains a real failure.
#[must_use]
pub(crate) fn screenshot_clipboard_poll_succeeded(
    offer_ok: bool,
    worker_already_offered: bool,
) -> bool {
    offer_ok || worker_already_offered
}

/// What a failed capture's toast body says. The file destination names the
/// PNG that never landed; the clipboard destination's staging path is a
/// private temp file — deleted by the time the failure is reported — so the
/// body says what failed instead of showing a meaningless path.
fn capture_failure_detail(to_clipboard: bool, save_path: &str) -> String {
    if to_clipboard {
        "the capture could not be copied to the clipboard".to_string()
    } else {
        save_path.to_string()
    }
}

/// The user-facing card for one capture outcome.
///
/// Successes are ordinary toasts held back by Do-Not-Disturb; a failure is
/// critical so it surfaces even then — silent data loss is the one thing a
/// quiet screen must not hide (see `notifications::system_toast_allowed`).
pub(crate) fn screenshot_completion_toast(
    completion: &ScreenshotCompletion,
) -> crate::backend::api::ToastNotification {
    match completion {
        ScreenshotCompletion::Saved(path) => crate::backend::api::ToastNotification {
            title: "\u{f030}  Screenshot saved".into(),
            body: path.clone(),
            urgency: 1,
            timeout_ms: 5000,
            ..Default::default()
        },
        // Critical like a failure: the user's ink is gone, and a quiet
        // "saved" card would hide that until they open the file.
        ScreenshotCompletion::SavedWithoutAnnotations(path) => {
            crate::backend::api::ToastNotification {
                title: "\u{f030}  Screenshot saved without annotations".into(),
                body: path.clone(),
                urgency: 2,
                timeout_ms: 8000,
                ..Default::default()
            }
        }
        // Critical for the same reason as `SavedWithoutAnnotations`: a quiet
        // "copied" card would hide the lost ink until the user pasted.
        ScreenshotCompletion::CopiedToClipboard {
            annotations_lost: true,
            ..
        } => crate::backend::api::ToastNotification {
            title: "\u{f030}  Screenshot copied without annotations".into(),
            urgency: 2,
            timeout_ms: 8000,
            ..Default::default()
        },
        ScreenshotCompletion::CopiedToClipboard { .. } => crate::backend::api::ToastNotification {
            title: "\u{f030}  Screenshot copied to clipboard".into(),
            urgency: 1,
            timeout_ms: 5000,
            ..Default::default()
        },
        ScreenshotCompletion::Failed(detail) => crate::backend::api::ToastNotification {
            title: "\u{f030}  Screenshot failed".into(),
            body: detail.clone(),
            urgency: 2,
            timeout_ms: 8000,
            ..Default::default()
        },
    }
}

fn clipboard_helper_output(
    program: &str,
    args: &[&str],
    input: std::fs::File,
    timeout: Duration,
    stderr_limit: usize,
) -> io::Result<Output> {
    super::external_command::selection_owner_output_with_input(
        program,
        args,
        Stdio::from(input),
        timeout,
        stderr_limit,
    )
}

/// Stroke width bounds. The floor keeps a stroke visible; the ceiling keeps a
/// held-down key from turning the whole selection into one blob.
pub const MIN_LINE_WIDTH: u32 = 1;
pub const MAX_LINE_WIDTH: u32 = 24;

/// The same ink at highlighter transparency.
#[must_use]
pub fn marker_ink(color: [u8; 4]) -> [u8; 4] {
    [color[0], color[1], color[2], MARKER_ALPHA]
}

/// What a drag (or a click) inside a committed selection draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenshotTool {
    /// Not drawing — the state the selection drag itself runs in.
    Select,
    Pencil,
    Line,
    Arrow,
    Rectangle,
    FilledRectangle,
    Ellipse,
    /// Translucent highlighter: a freehand stroke that lets the pixels under
    /// it show through, which is what makes it read as marker rather than
    /// paint.
    Marker,
    /// Click to place a typed label.
    Text,
    /// Click to place the next number in a sequence.
    Counter,
    /// Drag a region down to blocks — the tool for redacting a password field
    /// without leaving a black hole that says "something was here".
    Pixelate,
    /// Drag a region to invert its colors.
    Invert,
}

impl Default for ScreenshotTool {
    fn default() -> Self {
        Self::Select
    }
}

impl ScreenshotTool {
    /// Whether this tool is placed with a single click rather than a drag.
    /// Click-placed tools commit on press, so they never wait for a motion
    /// that a careful click will not produce.
    #[must_use]
    pub const fn is_click_placed(self) -> bool {
        matches!(self, Self::Text | Self::Counter)
    }

    /// The toolbar icon that stands for this tool.
    #[must_use]
    pub const fn icon(self) -> ToolbarIcon {
        match self {
            // `Select` is neutral and has no toolbar button. Its icon is only
            // a fallback; selecting Pencil explicitly starts drawing.
            Self::Select | Self::Pencil => ToolbarIcon::Pencil,
            Self::Line => ToolbarIcon::Line,
            Self::Arrow => ToolbarIcon::Arrow,
            Self::Rectangle => ToolbarIcon::RectOutline,
            Self::FilledRectangle => ToolbarIcon::RectFilled,
            Self::Ellipse => ToolbarIcon::Ellipse,
            Self::Marker => ToolbarIcon::Marker,
            Self::Text => ToolbarIcon::Text,
            Self::Counter => ToolbarIcon::Counter,
            Self::Pixelate => ToolbarIcon::Pixelate,
            Self::Invert => ToolbarIcon::Invert,
        }
    }

    /// The tools the toolbar offers, left to right. `Select` is absent by
    /// design — it is a mode, not something to draw with.
    pub const PALETTE: [Self; 11] = [
        Self::Pencil,
        Self::Line,
        Self::Arrow,
        Self::Rectangle,
        Self::FilledRectangle,
        Self::Ellipse,
        Self::Marker,
        Self::Text,
        Self::Counter,
        Self::Pixelate,
        Self::Invert,
    ];

    /// Cursor that advertises the active annotation tool under the grab.
    #[must_use]
    pub fn cursor(self) -> crate::backend::common_define::StdCursorKind {
        use crate::backend::common_define::StdCursorKind;
        match self {
            Self::Text => StdCursorKind::XTerm,
            Self::Select => StdCursorKind::LeftPtr,
            _ => StdCursorKind::Crosshair,
        }
    }
}

/// What clicking a toolbar button does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolbarCommand {
    SelectTool(ScreenshotTool),
    Thinner,
    Thicker,
    NextColor,
    Undo,
    Redo,
    Scroll,
    RecordGif,
    Copy,
    Save,
    Cancel,
}

impl ToolbarCommand {
    /// Names and shortcuts for the icon-only toolbar. Text-entry context is
    /// resolved before these hints, since it owns the printable keys.
    #[must_use]
    pub const fn hint(self) -> &'static str {
        match self {
            Self::SelectTool(tool) => match tool {
                ScreenshotTool::Select => {
                    "Crop · V · Drag to move or resize · Alt+arrows right/bottom · Ctrl+Alt+arrows left/top"
                }
                ScreenshotTool::Pencil => "Pencil · P / F · drag to draw",
                ScreenshotTool::Line => "Line · L · drag between endpoints",
                ScreenshotTool::Arrow => "Arrow · A · drag toward the tip",
                ScreenshotTool::Rectangle => "Rectangle · R · drag to outline",
                ScreenshotTool::FilledRectangle => "Filled rectangle · B · drag to fill",
                ScreenshotTool::Ellipse => "Ellipse · C / O · drag to outline",
                ScreenshotTool::Marker => "Highlighter · H · drag to mark",
                ScreenshotTool::Text => "Text · T · click to type a label",
                ScreenshotTool::Counter => "Number · N · click to place",
                ScreenshotTool::Pixelate => "Pixelate · X · drag over a region",
                ScreenshotTool::Invert => "Invert colors · I · drag over a region",
            },
            Self::Scroll => "Long screenshot · S · scroll a web page to stitch",
            Self::RecordGif => "Record GIF · Ctrl+G · reuse this region",
            Self::Thinner => "Thinner stroke · Minus / Ctrl+Down",
            Self::Thicker => "Thicker stroke · Plus / Ctrl+Up",
            Self::NextColor => "Next ink color · 1–8 choose a color",
            Self::Undo => "Undo · Ctrl+Z / Backspace / Delete",
            Self::Redo => "Redo · Ctrl+Y / Ctrl+Shift+Z",
            Self::Copy => "Copy screenshot · Ctrl+C",
            Self::Save => "Save screenshot · Enter / Space / Ctrl+S",
            Self::Cancel => "Cancel screenshot · Esc / right-click",
        }
    }
}

/// One toolbar cell: what it looks like, and what it does. Built together so
/// the index a click resolves to cannot drift from the index that was painted.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolbarEntry {
    pub button: ToolbarButton,
    /// Empty when no action is available for this cell.
    pub command: Option<ToolbarCommand>,
}

#[derive(Debug, Clone)]
pub enum ScreenshotAnnotation {
    Freehand {
        points: Vec<(f32, f32)>,
        color: [u8; 4],
        width: u32,
    },
    Line {
        from: (f32, f32),
        to: (f32, f32),
        color: [u8; 4],
        width: u32,
    },
    Arrow {
        from: (f32, f32),
        to: (f32, f32),
        color: [u8; 4],
        width: u32,
    },
    Rectangle {
        from: (f32, f32),
        to: (f32, f32),
        color: [u8; 4],
        width: u32,
    },
    Ellipse {
        from: (f32, f32),
        to: (f32, f32),
        color: [u8; 4],
        width: u32,
    },
    /// A solid rectangle — the redaction bar.
    FilledRectangle {
        from: (f32, f32),
        to: (f32, f32),
        color: [u8; 4],
    },
    /// A freehand stroke laid down translucently, so what is under it stays
    /// readable.
    Marker {
        points: Vec<(f32, f32)>,
        color: [u8; 4],
        width: u32,
    },
    /// A region reduced to blocks of `block` pixels a side.
    Pixelate {
        from: (f32, f32),
        to: (f32, f32),
        block: u32,
    },
    /// A region with its colors inverted.
    Invert { from: (f32, f32), to: (f32, f32) },
    /// A filled disc carrying the next number in the sequence.
    Counter {
        at: (f32, f32),
        number: u32,
        color: [u8; 4],
        radius: f32,
    },
    /// A typed label with its baseline-left corner at `at`.
    Text {
        at: (f32, f32),
        text: String,
        color: [u8; 4],
        size: f32,
    },
}

/// Marker ink is laid down at this alpha regardless of the palette, which is
/// what separates "highlight" from "paint over".
pub const MARKER_ALPHA: u8 = 96;
/// Marker strokes are this many times the nominal line width — a highlighter
/// that was as thin as a pen would just look like a faded pen.
pub const MARKER_WIDTH_FACTOR: u32 = 4;
/// Counter bubbles scale with the line width so they stay proportional to
/// whatever else is being drawn.
pub const COUNTER_RADIUS_FACTOR: f32 = 2.6;
pub const COUNTER_MIN_RADIUS: f32 = 9.0;
/// Text is sized off the line width for the same reason.
pub const TEXT_SIZE_FACTOR: f32 = 4.5;
pub const TEXT_MIN_SIZE: f32 = 11.0;
/// Mosaic block size, likewise derived from the line width so the thickness
/// control means "coarser" for the pixelate tool too.
pub const PIXELATE_BLOCK_FACTOR: u32 = 3;
pub const PIXELATE_MIN_BLOCK: u32 = 4;

impl ScreenshotAnnotation {
    fn translate(&mut self, dx: f32, dy: f32) {
        let translate_point = |point: &mut (f32, f32)| {
            point.0 += dx;
            point.1 += dy;
        };
        match self {
            Self::Freehand { points, .. } | Self::Marker { points, .. } => {
                for point in points {
                    translate_point(point);
                }
            }
            Self::Line { from, to, .. }
            | Self::Arrow { from, to, .. }
            | Self::Rectangle { from, to, .. }
            | Self::Ellipse { from, to, .. }
            | Self::FilledRectangle { from, to, .. }
            | Self::Pixelate { from, to, .. }
            | Self::Invert { from, to } => {
                translate_point(from);
                translate_point(to);
            }
            Self::Counter { at, .. } | Self::Text { at, .. } => translate_point(at),
        }
    }
}

/// The ink ring, reachable with `1`..`8` and by stepping with the toolbar's
/// swatch. Ordered warm-to-cool then neutral, so the two most-reached-for
/// colors (red, then yellow) are the first two keys.
pub const PALETTE: [[u8; 4]; 8] = [
    [255, 70, 70, 255],
    [255, 190, 60, 255],
    [85, 215, 110, 255],
    [80, 170, 255, 255],
    [180, 110, 255, 255],
    [255, 255, 255, 255],
    [30, 30, 30, 255],
    [255, 90, 180, 255],
];

/// 截图选择状态
#[derive(Debug, Default, Clone)]
pub struct ScreenshotState {
    /// 截图选择模式是否激活
    pub active: bool,
    /// 是否正在拖动选择区域
    pub dragging: bool,
    /// 选择已完成，等待保存操作
    pub committed: bool,
    /// Adjustment starts on the committed crop, separate from a new selection.
    crop_drag: RegionDrag,
    crop_moved: bool,
    /// The pointer belongs to the page while a scrolling capture is running.
    pub scrolling: bool,
    /// 选择起始点 (x, y)
    pub start: (f64, f64),
    /// 选择结束点 (x, y)
    pub end: (f64, f64),
    /// 保存路径
    pub output_path: Option<String>,
    /// 当前标注工具
    pub tool: ScreenshotTool,
    /// 当前标注颜色
    pub color: [u8; 4],
    /// 当前标注线宽
    pub line_width: u32,
    /// 已完成的标注
    pub annotations: Vec<ScreenshotAnnotation>,
    /// Annotations taken back by undo, newest last, waiting for a redo. Any
    /// fresh annotation clears them — the usual editor contract.
    pub undone: Vec<ScreenshotAnnotation>,
    /// 正在绘制标注
    pub drawing_annotation: bool,
    /// 当前标注起点
    pub annotation_start: (f32, f32),
    /// 当前标注终点
    pub annotation_end: (f32, f32),
    /// 当前自由绘制点集
    pub current_points: Vec<(f32, f32)>,
    /// Which palette entry `color` came from, so the toolbar's swatch can walk
    /// the ring rather than guessing from the RGBA.
    pub palette_index: usize,
    /// The number the next counter bubble will carry.
    pub counter_next: u32,
    /// The label being typed, if the text tool has an open draft.
    pub text_draft: Option<TextDraft>,
    /// The toolbar as last published to the compositor. Kept here because the
    /// hit test must run against exactly the rectangles that were painted.
    pub toolbar: Option<ScreenshotToolbar>,
    /// Which toolbar button the pointer is over, if any.
    pub hovered_button: Option<usize>,
}

/// A label under construction: where it goes and what has been typed so far.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TextDraft {
    pub at: (f32, f32),
    pub buffer: String,
}

impl ScreenshotState {
    pub fn new() -> Self {
        Self::default()
    }

    /// 开始截图选择模式
    pub fn start(&mut self) {
        self.active = true;
        self.dragging = false;
        self.committed = false;
        self.scrolling = false;
        self.start = (0.0, 0.0);
        self.end = (0.0, 0.0);
        self.tool = ScreenshotTool::Select;
        self.palette_index = 0;
        self.color = PALETTE[0];
        self.line_width = 4;
        self.clear_annotations();
    }

    pub fn reset_selection(&mut self) {
        self.dragging = false;
        self.committed = false;
        self.scrolling = false;
        self.start = (0.0, 0.0);
        self.end = (0.0, 0.0);
        self.tool = ScreenshotTool::Select;
        self.clear_annotations();
    }

    /// Drop every mark and everything that was mid-flight, including the
    /// toolbar: a selection that is being redrawn has nothing to annotate yet.
    fn clear_annotations(&mut self) {
        self.crop_drag = RegionDrag::None;
        self.crop_moved = false;
        self.annotations.clear();
        self.undone.clear();
        self.drawing_annotation = false;
        self.current_points.clear();
        self.counter_next = 1;
        self.text_draft = None;
        self.toolbar = None;
        self.hovered_button = None;
    }

    pub fn select_rect(&mut self, rect: Rect) {
        self.reset_selection();
        if rect.w <= 0 || rect.h <= 0 {
            return;
        }
        self.set_crop_rect(rect);
        self.committed = true;
        self.tool = ScreenshotTool::Select;
    }

    /// 开始拖动选择
    pub fn begin_drag(&mut self, x: f64, y: f64) {
        self.dragging = true;
        self.start = (x, y);
        self.end = (x, y);
    }

    /// 更新拖动位置
    pub fn update_drag(&mut self, x: f64, y: f64) {
        if self.dragging {
            self.end = (x, y);
        }
    }

    /// 完成选择
    pub fn commit(&mut self) {
        if self.dragging {
            self.dragging = false;
            self.committed = true;
        }
    }

    /// 取消截图
    pub fn cancel(&mut self) {
        *self = Self::default();
    }

    pub fn set_tool(&mut self, tool: ScreenshotTool) {
        self.tool = tool;
    }

    pub fn set_palette_color(&mut self, idx: usize) {
        if let Some(color) = PALETTE.get(idx) {
            self.color = *color;
            self.palette_index = idx;
        }
    }

    /// Step to the next ink. This is what the toolbar's swatch does, since a
    /// full color picker would be a second popup to dismiss.
    pub fn next_palette_color(&mut self) {
        self.set_palette_color((self.palette_index + 1) % PALETTE.len());
    }

    pub fn increase_line_width(&mut self) {
        self.line_width = (self.line_width + 1).min(MAX_LINE_WIDTH);
    }

    pub fn decrease_line_width(&mut self) {
        self.line_width = self.line_width.saturating_sub(1).max(MIN_LINE_WIDTH);
    }

    fn translate_selection(&mut self, dx: f64, dy: f64) {
        if !self.committed || (dx == 0.0 && dy == 0.0) {
            return;
        }
        self.start.0 += dx;
        self.start.1 += dy;
        self.end.0 += dx;
        self.end.1 += dy;

        let dx = dx as f32;
        let dy = dy as f32;
        // Redo marks belong to the crop too. Leaving them in desktop space
        // would resurrect them at the old position after a selection nudge.
        for annotation in self.annotations.iter_mut().chain(&mut self.undone) {
            annotation.translate(dx, dy);
        }
        if let Some(draft) = &mut self.text_draft {
            draft.at.0 += dx;
            draft.at.1 += dy;
        }
        if self.drawing_annotation {
            self.annotation_start.0 += dx;
            self.annotation_start.1 += dy;
            self.annotation_end.0 += dx;
            self.annotation_end.1 += dy;
        }
        for point in &mut self.current_points {
            point.0 += dx;
            point.1 += dy;
        }
    }

    pub fn move_selection(&mut self, dx: f64, dy: f64) {
        self.translate_selection(dx, dy);
    }

    pub fn move_selection_within(&mut self, dx: f64, dy: f64, bounds: Rect) {
        let Some(rect) = self.get_selection_rect() else {
            return;
        };
        if bounds.w <= 0 || bounds.h <= 0 {
            return;
        }

        let max_x = (bounds.x + bounds.w - rect.w).max(bounds.x);
        let max_y = (bounds.y + bounds.h - rect.h).max(bounds.y);
        let next_x = (f64::from(rect.x) + dx).clamp(f64::from(bounds.x), f64::from(max_x));
        let next_y = (f64::from(rect.y) + dy).clamp(f64::from(bounds.y), f64::from(max_y));
        self.translate_selection(next_x - f64::from(rect.x), next_y - f64::from(rect.y));
    }

    /// Freehand tools accumulate points; everything else works from the two
    /// endpoints, so only the freehand pair seeds the point list.
    fn is_freehand(tool: ScreenshotTool) -> bool {
        matches!(tool, ScreenshotTool::Pencil | ScreenshotTool::Marker)
    }

    pub fn begin_annotation(&mut self, x: f32, y: f32) {
        if self.tool == ScreenshotTool::Select {
            return;
        }
        // A click-placed tool has nothing to drag: it lands the mark now, so a
        // click that never moves still produces one.
        if self.tool.is_click_placed() {
            self.place_at(x, y);
            return;
        }
        self.drawing_annotation = true;
        self.annotation_start = (x, y);
        self.annotation_end = (x, y);
        self.current_points.clear();
        if Self::is_freehand(self.tool) {
            self.current_points.push((x, y));
        }
    }

    /// Land a click-placed mark: the next counter bubble, or an open text
    /// draft. An existing draft is committed first, so clicking elsewhere
    /// finishes the label you were typing instead of losing it.
    fn place_at(&mut self, x: f32, y: f32) {
        match self.tool {
            ScreenshotTool::Counter => {
                let annotation = ScreenshotAnnotation::Counter {
                    at: (x, y),
                    number: self.counter_next,
                    color: self.color,
                    radius: self.counter_radius(),
                };
                self.counter_next = self.counter_next.saturating_add(1);
                self.push_annotation(annotation);
            }
            ScreenshotTool::Text => {
                self.commit_text_draft();
                self.text_draft = Some(TextDraft {
                    at: (x, y),
                    buffer: String::new(),
                });
            }
            _ => {}
        }
    }

    /// Radius of the next counter bubble, and the point size of the next
    /// label: both track the line width so one control scales every tool.
    #[must_use]
    pub fn counter_radius(&self) -> f32 {
        (self.line_width as f32 * COUNTER_RADIUS_FACTOR).max(COUNTER_MIN_RADIUS)
    }

    #[must_use]
    pub fn text_size(&self) -> f32 {
        (self.line_width as f32 * TEXT_SIZE_FACTOR).max(TEXT_MIN_SIZE)
    }

    /// The width a stroke of the *current* tool is drawn at. Only the
    /// highlighter differs, and it differs a lot — a marker as thin as the pen
    /// would just look like faded ink.
    #[must_use]
    pub fn stroke_width(&self) -> u32 {
        if self.tool == ScreenshotTool::Marker {
            self.line_width * MARKER_WIDTH_FACTOR
        } else {
            self.line_width
        }
    }

    #[must_use]
    pub fn pixelate_block(&self) -> u32 {
        (self.line_width * PIXELATE_BLOCK_FACTOR).max(PIXELATE_MIN_BLOCK)
    }

    /// Add a finished mark. Doing this in one place is what guarantees a new
    /// mark always invalidates the redo stack.
    fn push_annotation(&mut self, annotation: ScreenshotAnnotation) {
        self.annotations.push(annotation);
        self.undone.clear();
    }

    /// Append one character to the open label.
    pub fn text_input(&mut self, ch: char) {
        if let Some(draft) = self.text_draft.as_mut() {
            draft.buffer.push(ch);
        }
    }

    /// Remove the last character of the open label. Pops a whole `char`, not a
    /// byte, so a CJK label does not end up half-deleted and invalid.
    pub fn text_backspace(&mut self) {
        if let Some(draft) = self.text_draft.as_mut() {
            draft.buffer.pop();
        }
    }

    /// Whether keystrokes are currently going into a label rather than into
    /// the tool shortcuts.
    #[must_use]
    pub fn is_typing(&self) -> bool {
        self.text_draft.is_some()
    }

    /// Finish the open label. An empty one is discarded rather than committed,
    /// so a stray click with the text tool leaves nothing behind.
    pub fn commit_text_draft(&mut self) {
        let Some(draft) = self.text_draft.take() else {
            return;
        };
        if draft.buffer.trim().is_empty() {
            return;
        }
        let annotation = ScreenshotAnnotation::Text {
            at: draft.at,
            text: draft.buffer,
            color: self.color,
            size: self.text_size(),
        };
        self.push_annotation(annotation);
    }

    /// Abandon the open label without committing it.
    pub fn cancel_text_draft(&mut self) -> bool {
        self.text_draft.take().is_some()
    }

    pub fn update_annotation(&mut self, x: f32, y: f32) {
        if !self.drawing_annotation {
            return;
        }
        self.annotation_end = (x, y);
        if Self::is_freehand(self.tool) {
            self.current_points.push((x, y));
        }
    }

    pub fn commit_annotation(&mut self) {
        if !self.drawing_annotation {
            return;
        }
        let annotation = self.current_annotation_preview();
        self.drawing_annotation = false;
        if let Some(annotation) = annotation {
            self.push_annotation(annotation);
        }
        self.current_points.clear();
    }

    pub fn current_annotation_preview(&self) -> Option<ScreenshotAnnotation> {
        if !self.drawing_annotation {
            return None;
        }
        let color = self.color;
        let width = self.line_width;
        let from = self.annotation_start;
        let to = self.annotation_end;
        match self.tool {
            ScreenshotTool::Pencil if self.current_points.len() > 1 => {
                Some(ScreenshotAnnotation::Freehand {
                    points: self.current_points.clone(),
                    color,
                    width,
                })
            }
            ScreenshotTool::Marker if self.current_points.len() > 1 => {
                Some(ScreenshotAnnotation::Marker {
                    points: self.current_points.clone(),
                    color: marker_ink(color),
                    width: width * MARKER_WIDTH_FACTOR,
                })
            }
            ScreenshotTool::Line => Some(ScreenshotAnnotation::Line {
                from,
                to,
                color,
                width,
            }),
            ScreenshotTool::Arrow => Some(ScreenshotAnnotation::Arrow {
                from,
                to,
                color,
                width,
            }),
            ScreenshotTool::Rectangle => Some(ScreenshotAnnotation::Rectangle {
                from,
                to,
                color,
                width,
            }),
            ScreenshotTool::FilledRectangle => {
                Some(ScreenshotAnnotation::FilledRectangle { from, to, color })
            }
            ScreenshotTool::Ellipse => Some(ScreenshotAnnotation::Ellipse {
                from,
                to,
                color,
                width,
            }),
            ScreenshotTool::Pixelate => Some(ScreenshotAnnotation::Pixelate {
                from,
                to,
                block: self.pixelate_block(),
            }),
            ScreenshotTool::Invert => Some(ScreenshotAnnotation::Invert { from, to }),
            _ => None,
        }
    }

    /// The label being typed, shown live so you can see what you are writing.
    #[must_use]
    pub fn text_draft_preview(&self) -> Option<ScreenshotAnnotation> {
        let draft = self.text_draft.as_ref()?;
        if draft.buffer.is_empty() {
            return None;
        }
        Some(ScreenshotAnnotation::Text {
            at: draft.at,
            text: draft.buffer.clone(),
            color: self.color,
            size: self.text_size(),
        })
    }

    /// Take back the last mark. An open label counts as the newest thing on
    /// the canvas, so undo cancels it first rather than reaching past it.
    pub fn undo_annotation(&mut self) {
        if self.cancel_text_draft() {
            return;
        }
        if let Some(annotation) = self.annotations.pop() {
            // A counter that was undone should hand its number back, or the
            // sequence gains a gap the user never sees a reason for.
            if let ScreenshotAnnotation::Counter { number, .. } = &annotation {
                self.counter_next = (*number).max(1);
            }
            self.undone.push(annotation);
        }
    }

    /// Put back the last undone mark.
    pub fn redo_annotation(&mut self) {
        if let Some(annotation) = self.undone.pop() {
            if let ScreenshotAnnotation::Counter { number, .. } = &annotation {
                self.counter_next = number.saturating_add(1);
            }
            self.annotations.push(annotation);
        }
    }

    #[must_use]
    pub fn can_undo(&self) -> bool {
        !self.annotations.is_empty() || self.is_typing()
    }

    #[must_use]
    pub fn can_redo(&self) -> bool {
        !self.undone.is_empty()
    }

    /// The toolbar's cells, left to right: the tool ring, the selection's
    /// size, the stroke and ink controls, then the four things that end the
    /// capture. Built in one pass so a cell's look and its action cannot drift
    /// apart.
    #[must_use]
    pub fn toolbar_entries(&self) -> Vec<ToolbarEntry> {
        let mut entries = Vec::with_capacity(ScreenshotTool::PALETTE.len() + 11);
        for tool in ScreenshotTool::PALETTE {
            entries.push(ToolbarEntry {
                button: ToolbarButton::icon(tool.icon()).selected(self.tool == tool),
                command: Some(ToolbarCommand::SelectTool(tool)),
            });
        }

        let selection = self.get_selection_rect();
        let size =
            selection.map_or_else(|| "—".to_owned(), |rect| format!("{}×{}", rect.w, rect.h));
        entries.push(ToolbarEntry {
            button: ToolbarButton::label(size)
                .available(selection.is_some())
                .selected(self.tool == ScreenshotTool::Select),
            command: selection.map(|_| ToolbarCommand::SelectTool(ScreenshotTool::Select)),
        });
        entries.push(ToolbarEntry {
            button: ToolbarButton::label("GIF").available(true),
            command: Some(ToolbarCommand::RecordGif),
        });

        // Stroke and ink together, then the four ways out. A control that
        // cannot do anything right now is present but disabled, so the row
        // never reflows under the pointer mid-edit.
        for (icon, command, enabled) in [
            (
                ToolbarIcon::Thinner,
                ToolbarCommand::Thinner,
                self.line_width > MIN_LINE_WIDTH,
            ),
            (
                ToolbarIcon::Thicker,
                ToolbarCommand::Thicker,
                self.line_width < MAX_LINE_WIDTH,
            ),
            (ToolbarIcon::Color, ToolbarCommand::NextColor, true),
            (ToolbarIcon::Undo, ToolbarCommand::Undo, self.can_undo()),
            (ToolbarIcon::Redo, ToolbarCommand::Redo, self.can_redo()),
            (ToolbarIcon::Scroll, ToolbarCommand::Scroll, true),
            (ToolbarIcon::Copy, ToolbarCommand::Copy, true),
            (ToolbarIcon::Save, ToolbarCommand::Save, true),
            (ToolbarIcon::Close, ToolbarCommand::Cancel, true),
        ] {
            let mut button = ToolbarButton::icon(icon).available(enabled);
            if icon == ToolbarIcon::Color {
                button = button.tinted(self.color);
            }
            entries.push(ToolbarEntry {
                button,
                command: Some(command),
            });
        }
        entries
    }

    /// What the button at `index` of the last published toolbar does.
    #[must_use]
    pub fn toolbar_command(&self, index: usize) -> Option<ToolbarCommand> {
        self.toolbar_entries().get(index)?.command
    }

    /// Keyboard ownership outranks hover. A stale/disabled/read-only toolbar
    /// cell must never advertise an action that cannot currently run.
    #[must_use]
    pub fn editor_hint_label(&self) -> &'static str {
        use crate::backend::compositor_common::capture_hint::screenshot_editor_hint_label;

        if self.is_typing() {
            return screenshot_editor_hint_label(true);
        }
        if self.crop_moved {
            return "Adjust crop · Release to set · Esc restore";
        }
        if let Some(index) = self.hovered_button {
            let entries = self.toolbar_entries();
            if let Some(entry) = entries.get(index)
                && entry.button.enabled
                && let Some(command) = entry.command
            {
                return command.hint();
            }
        }
        screenshot_editor_hint_label(false)
    }

    /// 获取选择区域矩形
    pub fn get_selection_rect(&self) -> Option<Rect> {
        if !self.committed && !self.dragging {
            return None;
        }

        let (x1, y1) = self.start;
        let (x2, y2) = self.end;

        if !x1.is_finite() || !y1.is_finite() || !x2.is_finite() || !y2.is_finite() {
            return None;
        }

        let left = x1.min(x2).floor();
        let top = y1.min(y2).floor();
        let right = x1.max(x2).ceil();
        let bottom = y1.max(y2).ceil();
        let x = left as i32;
        let y = top as i32;
        let w = (right - left) as i32;
        let h = (bottom - top) as i32;

        if w > 0 && h > 0 {
            Some(Rect { x, y, w, h })
        } else {
            None
        }
    }

    /// 设置输出路径
    pub fn set_output_path(&mut self, path: String) {
        self.output_path = Some(path);
    }

    /// 获取输出路径
    pub fn take_output_path(&mut self) -> Option<String> {
        self.output_path.take()
    }

    /// 是否需要渲染选择框
    pub fn should_render_selection(&self) -> bool {
        self.active && (self.dragging || self.committed)
    }

    /// 是否正在选择中
    pub fn is_selecting(&self) -> bool {
        self.active && !self.committed
    }
}

// =================================================================================
// 截图处理函数（Jwm 方法扩展）
// =================================================================================

use crate::jwm::Jwm;

fn screenshot_io_error(error: io::Error, operation: impl std::fmt::Display) -> io::Error {
    io::Error::new(error.kind(), format!("{operation}: {error}"))
}

/// Prepare one concrete destination and synchronously prove that the staging
/// file used by the asynchronous PNG writer can be created there.
fn prepare_screenshot_path_in_directory(output_dir: &Path, filename: &str) -> io::Result<PathBuf> {
    std::fs::create_dir_all(output_dir).map_err(|error| {
        screenshot_io_error(
            error,
            format_args!(
                "cannot create screenshot output directory '{}'",
                output_dir.display()
            ),
        )
    })?;

    let path = output_dir.join(filename);
    match std::fs::symlink_metadata(&path) {
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("screenshot output already exists: '{}'", path.display()),
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(screenshot_io_error(
                error,
                format_args!("cannot inspect screenshot output '{}'", path.display()),
            ));
        }
    }

    let staging_path = screenshot_staging_path(&path);
    let staging_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staging_path)
        .map_err(|error| {
            screenshot_io_error(
                error,
                format_args!(
                    "cannot create screenshot staging file '{}'",
                    staging_path.display()
                ),
            )
        })?;
    drop(staging_file);
    std::fs::remove_file(&staging_path).map_err(|error| {
        screenshot_io_error(
            error,
            format_args!(
                "cannot remove screenshot staging probe '{}'",
                staging_path.display()
            ),
        )
    })?;

    Ok(path)
}

fn prepare_screenshot_path_with_fallback(
    preferred_dir: &Path,
    fallback_dir: &Path,
    filename: &str,
) -> io::Result<PathBuf> {
    match prepare_screenshot_path_in_directory(preferred_dir, filename) {
        Ok(path) => Ok(path),
        Err(preferred_error) if preferred_dir == fallback_dir => Err(preferred_error),
        Err(preferred_error) => {
            warn!(
                "[take_screenshot] cannot prepare output in '{}': {}; falling back to '{}'",
                preferred_dir.display(),
                preferred_error,
                fallback_dir.display()
            );
            prepare_screenshot_path_in_directory(fallback_dir, filename).map_err(
                |fallback_error| {
                    io::Error::new(
                        fallback_error.kind(),
                        format!(
                            "cannot prepare screenshot output in '{}' ({preferred_error}); fallback '{}' also failed ({fallback_error})",
                            preferred_dir.display(),
                            fallback_dir.display()
                        ),
                    )
                },
            )
        }
    }
}

impl Jwm {
    /// 准备截图输出路径（交互式和全屏截图共用）
    fn prepare_screenshot_path() -> io::Result<PathBuf> {
        let timestamp = chrono::Local::now().format("%Y%m%d-%H%M%S-%6f");
        let pictures_dir = std::env::var_os("XDG_PICTURES_DIR")
            .filter(|path| !path.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(dirs::picture_dir)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|home| !home.is_empty())
                    .map(std::path::PathBuf::from)
                    .map(|home| home.join("Pictures"))
            })
            .unwrap_or_else(std::env::temp_dir);
        prepare_screenshot_path_with_fallback(
            &pictures_dir,
            &std::env::temp_dir(),
            &format!("screenshot-{timestamp}.png"),
        )
    }

    /// Alt+S: 进入交互式区域选择模式
    pub fn take_screenshot(
        &mut self,
        backend: &mut dyn Backend,
        _arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // If already in selection mode, cancel it first
        if self.features.screenshot.active {
            self.features.deferred_grab = None;
            self.cancel_screenshot_select(backend);
            return Ok(());
        }
        // The selector takes the keyboard and the pointer, and IPC reaches
        // this whatever is on screen. Stacked over a panel or another mode,
        // whichever exits first ungrabs input the other still needs. Refused
        // before a path is chosen or anything is created on disk; the key
        // binding closes a panel before it gets here.
        if let Some(mode) = self.grab_holding_mode_on_screen() {
            self.features.deferred_grab = None;
            return Err(format!("screenshot selection cannot start while {mode} is active").into());
        }

        let screenshot_path = Self::prepare_screenshot_path()?
            .to_string_lossy()
            .into_owned();

        if !backend.has_compositor() {
            return Err("interactive screenshots require an active compositor".into());
        }

        if self.begin_interactive_capture(backend, &screenshot_path)? {
            return Ok(());
        }

        // The pointer belongs to somebody else for the moment. The usual
        // somebody is the status bar whose screenshot pill was just clicked:
        // X11 gives a client an implicit pointer grab for as long as the
        // button it was pressed in stays down, and this request arrives over
        // the socket in well under the time a human holds a click. Refusing
        // here is what made the pill look broken — so wait for the button to
        // come up instead, from the event loop, without blocking a frame.
        self.features.deferred_grab = Some(DeferredGrab::new(
            DeferredGrabAction::Screenshot {
                output_path: screenshot_path,
            },
            std::time::Instant::now(),
        ));
        Ok(())
    }

    /// Take the grabs and enter selection mode. `Ok(false)` means the pointer
    /// was not available *yet* — a retryable condition, distinct from the
    /// hard errors, which still propagate.
    fn begin_interactive_capture(
        &mut self,
        backend: &mut dyn Backend,
        screenshot_path: &str,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        self.cancel_pointer_scroll(backend);
        self.cancel_touchpad_gesture(backend, false);
        self.cancel_wallpaper_drag(backend);
        // End the old pointer owner before this selector acquires its grabs.
        self.cancel_pointer_drag(backend);
        let keyboard_grabbed = if let Some(root) = backend.root_window() {
            backend.key_ops().grab_keyboard(root)?;
            true
        } else {
            false
        };

        let crosshair_handle = backend
            .cursor_provider()
            .get(StdCursorKind::Crosshair)
            .ok()
            .map(|h| h.0);
        let pointer_mask = (EventMaskBits::BUTTON_PRESS
            | EventMaskBits::BUTTON_RELEASE
            | EventMaskBits::POINTER_MOTION)
            .bits();
        match backend
            .input_ops()
            .grab_pointer(pointer_mask, crosshair_handle)
        {
            Ok(true) => {}
            Ok(false) => {
                // Do not sit on the keyboard while waiting for the pointer, or
                // every retry would swallow the user's typing.
                if keyboard_grabbed {
                    let _ = backend.key_ops().ungrab_keyboard();
                }
                return Ok(false);
            }
            Err(error) => {
                if keyboard_grabbed {
                    let _ = backend.key_ops().ungrab_keyboard();
                }
                return Err(error.into());
            }
        }

        // This request now owns both grabs. Retire any older parked surface
        // immediately: waiting for the next tick lets Cancel or completion
        // leave the screen empty and resurrect that stale request instead.
        self.features.deferred_grab = None;

        let freeze_enabled = crate::config::CONFIG
            .load()
            .behavior()
            .screenshot_freeze_enabled;
        self.features.screenshot.start();
        backend.compositor_set_screenshot_freeze(freeze_enabled);
        backend.compositor_set_capture_selection_active(true);
        self.features.capture.screenshot = CaptureTarget::Region;
        self.features
            .screenshot
            .set_output_path(screenshot_path.to_owned());
        // Soft-probe the window under the pointer immediately so hover/click
        // picking works without waiting for the first motion event.
        self.preview_screenshot_capture_target(
            backend,
            crate::backend::api::HitTarget::Background { output: None },
            self.last_mouse_root,
        );
        self.sync_capture_hint(backend);
        self.sync_screenshot_selection_cursor(backend, self.last_mouse_root);
        info!(
            "[take_screenshot] interactive capture → {} (scene={}, hover/click picks a window; G/W/M/D or Tab selects source)",
            screenshot_path,
            if freeze_enabled { "frozen" } else { "live" }
        );
        Ok(true)
    }

    /// Retry a request that was parked waiting for the pointer.
    ///
    /// Called every tick while one is parked. Both entry points here start
    /// from a status bar click, which is exactly when the pointer is held.
    pub(crate) fn tick_deferred_grab(
        &mut self,
        backend: &mut dyn Backend,
        now: std::time::Instant,
    ) {
        let Some(parked) = self.features.deferred_grab.as_ref() else {
            return;
        };
        // IPC can accept quit earlier in this same update. Do not acquire
        // fresh input grabs or open a deferred surface on the way out.
        if !self.running.load(std::sync::atomic::Ordering::SeqCst) {
            self.features.deferred_grab = None;
            return;
        }
        // Something else claimed the screen meanwhile; the request is stale.
        // A parked selector is refused over every grab-holding mode, as
        // `take_screenshot` refuses it, not just over a panel.
        let screen_claimed = match parked.action {
            DeferredGrabAction::Screenshot { .. } => self.grab_holding_mode_on_screen().is_some(),
            DeferredGrabAction::ShellHub { .. } => {
                self.features.screenshot.active || self.features.system_ui.is_active()
            }
        };
        if screen_claimed {
            self.features.deferred_grab = None;
            return;
        }
        if parked.is_expired(now) {
            warn!(
                "[deferred_grab] gave up waiting for the pointer to open {}; another client still holds it",
                parked.action.label()
            );
            self.features.deferred_grab = None;
            return;
        }

        let action = parked.action.clone();
        let outcome = match &action {
            DeferredGrabAction::Screenshot { output_path } => {
                self.begin_interactive_capture(backend, output_path)
            }
            DeferredGrabAction::ShellHub { route } => {
                self.begin_shell_from_status_bar(backend, *route)
            }
        };
        match outcome {
            Ok(true) => self.features.deferred_grab = None,
            // Still held — leave the request parked for the next tick.
            Ok(false) => {}
            Err(error) => {
                error!("[deferred_grab] could not open {}: {error}", action.label());
                self.features.deferred_grab = None;
            }
        }
    }

    /// Whether a request is still waiting for the pointer, so the event loop
    /// knows to keep ticking.
    #[must_use]
    pub(crate) fn has_deferred_grab(&self) -> bool {
        self.features.deferred_grab.is_some()
    }

    /// Adopt finished screenshot watchers and tell the user what became of
    /// each capture. Called from the frame tick; costs nothing while no
    /// watcher is in flight.
    pub(crate) fn poll_screenshot_completion_jobs(&mut self, backend: &mut dyn Backend) {
        if self.features.screenshot_completions.is_empty() {
            return;
        }
        let mut waiting = Vec::new();
        for job in std::mem::take(&mut self.features.screenshot_completions) {
            match job.take() {
                Some(ScreenshotCompletion::CopiedToClipboard {
                    png,
                    offered,
                    annotations_lost,
                }) => {
                    // Re-offer for reclaim/history gate even when the worker
                    // already landed (X11). Wayland's first offer is here.
                    // Offer before record so a *true* failed land (never
                    // offered) never enters history under a success toast.
                    let offer_ok = self.offer_clipboard_png(backend, &png);
                    if screenshot_clipboard_poll_succeeded(offer_ok, offered) {
                        if !offer_ok {
                            // Worker already served the PNG; soft-fail the
                            // redundant re-offer rather than lying to the user.
                            log::debug!(
                                "[take_screenshot] poll re-offer failed; worker already offered"
                            );
                        }
                        // X11 never re-captures self-owned PNG offers; a
                        // Wayland native offer or wl-copy fallback may also
                        // be seen by capture — byte dedup makes a double
                        // record a reorder/no-op.
                        self.record_clipboard_png(&png);
                        self.push_system_toast(
                            backend,
                            screenshot_completion_toast(&ScreenshotCompletion::CopiedToClipboard {
                                png,
                                offered,
                                annotations_lost,
                            }),
                        );
                    } else {
                        self.push_system_toast(
                            backend,
                            screenshot_completion_toast(&ScreenshotCompletion::Failed(
                                capture_failure_detail(true, ""),
                            )),
                        );
                    }
                }
                Some(completion) => {
                    match &completion {
                        ScreenshotCompletion::Saved(path)
                        | ScreenshotCompletion::SavedWithoutAnnotations(path) => {
                            self.eva_capture_completed(path, true)
                        }
                        ScreenshotCompletion::Failed(path) => {
                            self.eva_capture_completed(path, false)
                        }
                        _ => {}
                    }
                    self.push_system_toast(backend, screenshot_completion_toast(&completion));
                }
                // A job the OS refused a thread for never fills; drop it so
                // the watcher set recovers exactly like the connectivity
                // polls do.
                None if job.started() => waiting.push(job),
                None => {}
            }
        }
        self.features.screenshot_completions = waiting;
    }

    /// Alt+Shift+S: 立即截取全屏
    pub fn take_screenshot_fullscreen(
        &mut self,
        backend: &mut dyn Backend,
        _arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.submit_screenshot_fullscreen(backend).map(|_| ())
    }

    /// Submit a full-screen capture and return the destination selected for it.
    ///
    /// A successful return means the compositor accepted the request. The GL
    /// readback and PNG encoding remain asynchronous; a watcher job follows
    /// the publish and the frame tick reports the outcome as a toast.
    pub(crate) fn submit_screenshot_fullscreen(
        &mut self,
        backend: &mut dyn Backend,
    ) -> Result<PathBuf, Box<dyn std::error::Error>> {
        self.ensure_screenshot_completion_capacity(backend)?;
        let path = Self::prepare_screenshot_path()?;
        if let Err(error) = execute_fullscreen_capture(backend, &path) {
            error!("[take_screenshot_fullscreen] compositor screenshot failed: {error}");
            self.push_system_toast(
                backend,
                screenshot_completion_toast(&ScreenshotCompletion::Failed(
                    path.display().to_string(),
                )),
            );
            return Err(Box::new(error) as Box<dyn std::error::Error>);
        }
        info!(
            "[take_screenshot_fullscreen] compositor screenshot queued → {}",
            path.display()
        );
        self.track_screenshot_completion(
            backend,
            path.display().to_string(),
            Vec::new(),
            (0, 0),
            false,
            false,
        );
        Ok(path)
    }

    /// 取消交互式截图选择模式
    pub(crate) fn cancel_screenshot_select(&mut self, backend: &mut dyn Backend) {
        info!("[take_screenshot] cancelling region selection");
        self.features.scroll_capture = None;
        backend.compositor_set_scroll_capture_active(false);
        self.features.screenshot.cancel();
        self.features.capture.clear_confirm_double_click();
        backend.compositor_set_screenshot_freeze(false);
        backend.compositor_set_capture_selection_active(false);
        backend.compositor_set_annotation_mode(false);
        backend.compositor_set_screenshot_toolbar(None);
        backend.compositor_set_capture_hint(None);
        if backend.has_compositor() {
            backend.compositor_set_snap_preview(None);
        }
        let _ = backend.key_ops().ungrab_keyboard();
        let _ = backend.input_ops().ungrab_pointer();
        // Restore default cursor
        if let Some(root) = backend.root_window() {
            let _ = backend
                .cursor_provider()
                .apply(root, StdCursorKind::LeftPtr);
        }
    }

    /// 完成交互式截图选择：捕获选中的区域
    ///
    /// 如果 `to_clipboard` 为 true，图片会复制到系统剪贴板而不是保存到文件。
    /// "做什么"由 `capture_plan` 中的纯策略决定，这里负责状态清理并把
    /// 计划执行到平台能力上。
    pub(crate) fn finish_screenshot_select(
        &mut self,
        backend: &mut dyn Backend,
        to_clipboard: bool,
    ) {
        use crate::jwm::features::capture_plan::{
            CaptureCompletion, CaptureExecution, execute_capture_plan,
            execute_capture_plan_to_memory, plan_capture_completion,
        };

        if self.features.screenshot.scrolling {
            self.finish_scroll_screenshot(backend, to_clipboard);
            return;
        }

        // A label still being typed counts as part of the capture — finishing
        // with text half-entered should keep the text, not discard it.
        self.features.screenshot.commit_annotation();
        self.features.screenshot.commit_text_draft();
        let annotations = self.features.screenshot.annotations.clone();
        let completion = plan_capture_completion(
            self.features.screenshot.output_path.take(),
            self.features.screenshot.get_selection_rect(),
            annotations.len(),
            to_clipboard,
            || "clipboard memory capture".to_string(),
        );

        let plan = match completion {
            CaptureCompletion::Cancel => {
                self.cancel_screenshot_select(backend);
                return;
            }
            other => {
                // Clear state before capturing. The toolbar has to go with
                // it: the compositor captures the very next frame, and a strip
                // still on screen would be baked into the PNG.
                self.features.screenshot.cancel();
                self.features.capture.clear_confirm_double_click();
                backend.compositor_set_screenshot_freeze(false);
                backend.compositor_set_capture_selection_active(false);
                backend.compositor_set_annotation_mode(false);
                backend.compositor_set_screenshot_toolbar(None);
                backend.compositor_set_capture_hint(None);
                if backend.has_compositor() {
                    backend.compositor_clear_snap_preview_immediate();
                }
                let _ = backend.key_ops().ungrab_keyboard();
                let _ = backend.input_ops().ungrab_pointer();
                if let Some(root) = backend.root_window() {
                    let _ = backend
                        .cursor_provider()
                        .apply(root, StdCursorKind::LeftPtr);
                }

                match other {
                    CaptureCompletion::TooSmall { width, height } => {
                        info!("[take_screenshot] selection too small ({width}x{height}), ignoring");
                        return;
                    }
                    CaptureCompletion::Capture(plan) => plan,
                    CaptureCompletion::Cancel => unreachable!("cancel is handled above"),
                }
            }
        };

        // Admission is after the selector's ungrab/overlay cleanup, but before
        // asking the backend to allocate capture resources or spawning a watcher.
        if self.ensure_screenshot_completion_capacity(backend).is_err() {
            return;
        }
        let (x, y, width, height) = plan.region;
        use crate::backend::compositor_common::screenshot::{
            ScreenshotCancellation, ScreenshotMemoryReceiver, ScreenshotRgbaReceiver,
            screenshot_memory_channel, screenshot_rgba_channel,
        };
        enum Delivery {
            Clipboard(ScreenshotMemoryReceiver, ScreenshotCancellation),
            Annotated(ScreenshotRgbaReceiver),
            File,
        }

        let (execution, delivery) = if plan.to_clipboard {
            let (sender, receiver, cancellation) = screenshot_memory_channel();
            (
                execute_capture_plan_to_memory(backend, &plan, sender),
                Delivery::Clipboard(receiver, cancellation),
            )
        } else if plan.bake_annotations {
            // File watchers may immediately import the first decodable PNG.
            // Keep the unmarked readback in memory, even for large images
            // that would exceed the encoded clipboard budget.
            let (sender, receiver, _) = screenshot_rgba_channel();
            let execution = execute_capture_plan_to_memory(backend, &plan, sender);
            if matches!(execution, CaptureExecution::Unavailable) {
                // Preserve compatibility with file-only media implementations.
                // All bundled compositors support in-memory readback.
                (execute_capture_plan(backend, &plan), Delivery::File)
            } else {
                (execution, Delivery::Annotated(receiver))
            }
        } else {
            (execute_capture_plan(backend, &plan), Delivery::File)
        };
        let region_origin = execution.annotation_origin((x, y));
        match execution {
            CaptureExecution::CapturedRegion => {
                info!(
                    "[take_screenshot] region screenshot queued → {} ({width}x{height} at {x},{y})",
                    plan.save_path
                );
            }
            CaptureExecution::CapturedFullFallback => {
                info!(
                    "[take_screenshot] backend doesn't support region screenshots; full-screen fallback queued"
                );
            }
            CaptureExecution::Unavailable => {
                info!(
                    "[take_screenshot] backend supports neither region nor full-screen screenshots"
                );
            }
            CaptureExecution::Failed(e) => {
                error!("[take_screenshot] region screenshot failed: {e}");
            }
        }

        if let Some(region_origin) = region_origin {
            match delivery {
                Delivery::Clipboard(receiver, cancellation) => self
                    .track_memory_screenshot_completion(
                        backend,
                        receiver,
                        cancellation,
                        annotations,
                        region_origin,
                    ),
                Delivery::Annotated(receiver) => {
                    let path = plan.save_path.clone();
                    let job = connectivity::BackgroundJob::spawn(move || {
                        Self::complete_annotated_file(receiver, path, region_origin, &annotations)
                    });
                    if job.started() {
                        self.features
                            .screenshot_completions
                            .push(self.track_background_job(job).into());
                    } else {
                        // Dropping the receiver cancels the queued readback.
                        self.push_system_toast(
                            backend,
                            screenshot_completion_toast(&ScreenshotCompletion::Failed(
                                plan.save_path,
                            )),
                        );
                    }
                }
                Delivery::File => self.track_screenshot_completion(
                    backend,
                    plan.save_path,
                    annotations,
                    region_origin,
                    false,
                    plan.bake_annotations,
                ),
            }
        } else {
            // The capture was never even queued: report the failure now
            // rather than after the watcher's timeout.
            self.push_system_toast(
                backend,
                screenshot_completion_toast(&ScreenshotCompletion::Failed(plan.save_path)),
            );
        }
    }

    /// Called after shutdown preflight has committed, before backend teardown.
    pub(crate) fn cancel_private_screenshot_completions(&mut self) {
        self.features.scroll_capture = None;
        for completion in &self.features.screenshot_completions {
            if let Some(cancellation) = &completion.cancellation {
                cancellation.cancel();
            }
        }
        self.features.screenshot_completions.clear();
    }

    fn track_memory_screenshot_completion(
        &mut self,
        backend: &mut dyn Backend,
        receiver: crate::backend::compositor_common::screenshot::ScreenshotMemoryReceiver,
        cancellation: crate::backend::compositor_common::screenshot::ScreenshotCancellation,
        annotations: Vec<ScreenshotAnnotation>,
        region_origin: (i32, i32),
    ) {
        let image_sender = backend.clipboard_image_sender();
        let worker_cancellation = cancellation.clone();
        let job = connectivity::BackgroundJob::spawn(move || {
            Self::complete_memory_capture(
                receiver,
                &worker_cancellation,
                region_origin,
                &annotations,
                image_sender,
                SCREENSHOT_FILE_TIMEOUT,
            )
        });
        self.admit_memory_screenshot_completion_job(backend, job, cancellation);
    }

    fn admit_memory_screenshot_completion_job(
        &mut self,
        backend: &mut dyn Backend,
        job: connectivity::BackgroundJob<ScreenshotCompletion>,
        cancellation: crate::backend::compositor_common::screenshot::ScreenshotCancellation,
    ) {
        if !job.started() {
            cancellation.cancel();
            self.push_system_toast(
                backend,
                screenshot_completion_toast(&ScreenshotCompletion::Failed(capture_failure_detail(
                    true, "",
                ))),
            );
            return;
        }
        self.features
            .screenshot_completions
            .push(ScreenshotCompletionJob::private(
                self.track_background_job(job),
                cancellation,
            ));
    }

    /// One owner from readback to publication. The backend delivers its RGBA
    /// allocation, and the first file visible to a reader already has the ink.
    fn complete_annotated_file(
        receiver: crate::backend::compositor_common::screenshot::ScreenshotRgbaReceiver,
        path: String,
        region_origin: (i32, i32),
        annotations: &[ScreenshotAnnotation],
    ) -> ScreenshotCompletion {
        let mut image = match receiver.recv_timeout(SCREENSHOT_FILE_TIMEOUT) {
            Ok(image) => image,
            Err(error) => {
                error!("[take_screenshot] annotated readback failed: {error}");
                return ScreenshotCompletion::Failed(path);
            }
        };
        for annotation in annotations {
            Self::draw_annotation(&mut image, region_origin, annotation);
        }
        let (width, height) = image.dimensions();
        match crate::backend::compositor_common::screenshot::save_png_atomically(
            Path::new(&path),
            image.as_raw(),
            width,
            height,
        ) {
            Ok(()) => {
                info!("[take_screenshot] saved annotated screenshot to {path}");
                ScreenshotCompletion::Saved(path)
            }
            Err(error) => {
                error!("[take_screenshot] could not save annotated screenshot: {error}");
                ScreenshotCompletion::Failed(path)
            }
        }
    }

    fn complete_memory_capture(
        receiver: crate::backend::compositor_common::screenshot::ScreenshotMemoryReceiver,
        cancellation: &crate::backend::compositor_common::screenshot::ScreenshotCancellation,
        region_origin: (i32, i32),
        annotations: &[ScreenshotAnnotation],
        image_sender: Option<crate::backend::clipboard_offer::ClipboardImageSender>,
        timeout: Duration,
    ) -> ScreenshotCompletion {
        let failed = || ScreenshotCompletion::Failed(capture_failure_detail(true, ""));
        let png = match receiver.recv_timeout(timeout) {
            Ok(png) => png,
            Err(error) => {
                log::warn!("[take_screenshot] private capture failed: {error}");
                return failed();
            }
        };
        if cancellation.is_cancelled() {
            return failed();
        }
        let (png, annotations_lost) = Self::annotate_memory_png(png, region_origin, annotations);
        if cancellation.is_cancelled() {
            return failed();
        }
        // Allocate the bounded clipboard copy outside the cancellation gate.
        let native_offer = image_sender.map(|sender| (sender, png.clone()));
        // Serialize only the native-offer enqueue with shutdown cancellation.
        // Encoding, image decode and allocation never hold this gate.
        cancellation
            .with_active(|| {
                let offered = if let Some((sender, offer)) = native_offer {
                    if !sender.send_png(offer) {
                        return failed();
                    }
                    true
                } else {
                    false
                };
                ScreenshotCompletion::CopiedToClipboard {
                    png,
                    offered,
                    annotations_lost,
                }
            })
            .unwrap_or_else(failed)
    }

    fn annotate_memory_png(
        png: Vec<u8>,
        region_origin: (i32, i32),
        annotations: &[ScreenshotAnnotation],
    ) -> (Vec<u8>, bool) {
        if annotations.is_empty() {
            return (png, false);
        }
        match Self::bake_annotations_into_memory(&png, region_origin, annotations) {
            Ok(annotated) => (annotated, false),
            Err(error) => {
                log::warn!("[take_screenshot] memory annotations failed: {error}");
                (png, true)
            }
        }
    }

    fn bake_annotations_into_memory(
        png: &[u8],
        region_origin: (i32, i32),
        annotations: &[ScreenshotAnnotation],
    ) -> BakeResult<Vec<u8>> {
        let mut reader =
            image::ImageReader::with_format(io::Cursor::new(png), image::ImageFormat::Png);
        let mut limits = image::Limits::default();
        limits.max_alloc =
            Some(crate::backend::compositor_common::capture::MAX_RGBA_CAPTURE_BYTES as u64);
        reader.limits(limits);
        use image::ImageDecoder as _;
        let decoder = reader.into_decoder()?;
        let (width, height) = decoder.dimensions();
        crate::backend::compositor_common::capture::rgba_capture_len(width, height)?;
        let mut image = image::DynamicImage::from_decoder(decoder)?.into_rgba8();
        for annotation in annotations {
            Self::draw_annotation(&mut image, region_origin, annotation);
        }
        Ok(
            crate::backend::compositor_common::screenshot::encode_png_bounded(
                image.as_raw(),
                image.width(),
                image.height(),
            )?,
        )
    }

    pub(super) fn ensure_screenshot_completion_capacity(
        &mut self,
        backend: &mut dyn Backend,
    ) -> Result<(), crate::backend::error::BackendError> {
        screenshot_watcher_capacity(self.features.screenshot_completions.len()).inspect_err(
            |error| {
                self.push_system_toast(
                    backend,
                    screenshot_completion_toast(&ScreenshotCompletion::Failed(error.to_string())),
                );
            },
        )
    }

    /// Arm the completion watcher for a capture the compositor just accepted.
    ///
    /// The GL readback and PNG encode run on compositor workers that report
    /// through logs only, so without this a finished screenshot was invisible
    /// to the user. The watcher waits for the published PNG (the same poll
    /// the clipboard copy already ran), runs the post-capture steps — the
    /// annotation bake and the clipboard publish — and reports an outcome the
    /// frame tick turns into a toast.
    fn track_screenshot_completion(
        &mut self,
        backend: &dyn Backend,
        save_path: String,
        annotations: Vec<ScreenshotAnnotation>,
        region_origin: (i32, i32),
        to_clipboard: bool,
        bake_annotations: bool,
    ) {
        // Both submitters checked on this same event thread. Keep a defensive
        // refusal here too: never detach an old worker to start a fifth one.
        if let Err(error) = screenshot_watcher_capacity(self.features.screenshot_completions.len())
        {
            error!("[take_screenshot] completion watcher was not admitted: {error}");
            return;
        }
        let annotations = if bake_annotations {
            annotations
        } else {
            Vec::new()
        };
        let image_sender = if to_clipboard {
            backend.clipboard_image_sender()
        } else {
            None
        };
        // The path needs pre-cleanup only when the OS refuses the watcher
        // thread *and* it names a clipboard staging file: a saved screenshot
        // belongs to the user either way, but the staging file holds private
        // screen contents nothing else will read. The capture itself is only
        // *queued* at this point, so the unlink usually finds nothing yet.
        let staging_path = to_clipboard.then(|| save_path.clone());
        let job = connectivity::BackgroundJob::spawn(move || {
            Self::complete_capture(
                save_path,
                region_origin,
                annotations,
                to_clipboard,
                image_sender,
            )
        });
        if !job.started() {
            if let Some(path) = staging_path {
                let _ = std::fs::remove_file(path);
            }
            return;
        }
        self.features
            .screenshot_completions
            .push(self.track_background_job(job).into());
    }

    /// The watcher's worker half: wait for the compositor to publish the PNG,
    /// bake any annotations into it, then hand it to the clipboard when that
    /// was the destination. Returns what the user should be told.
    fn complete_capture(
        save_path: String,
        region_origin: (i32, i32),
        annotations: Vec<ScreenshotAnnotation>,
        to_clipboard: bool,
        image_sender: Option<crate::backend::clipboard_offer::ClipboardImageSender>,
    ) -> ScreenshotCompletion {
        if !Self::wait_for_screenshot_file(&save_path) {
            error!(
                "[take_screenshot] screenshot file did not appear: {}",
                save_path
            );
            if to_clipboard {
                let _ = std::fs::remove_file(&save_path);
            }
            return ScreenshotCompletion::Failed(capture_failure_detail(to_clipboard, &save_path));
        }

        let mut annotations_lost = false;
        if !annotations.is_empty() {
            // The capture is on disk either way: the bake replaces the file
            // atomically, so a bake failure loses the ink, not the screenshot.
            match Self::bake_annotations_into_png(&save_path, region_origin, &annotations) {
                Ok(()) => info!("[take_screenshot] annotations baked into {}", save_path),
                Err(e) => {
                    error!("[take_screenshot] failed to bake annotations: {e}");
                    annotations_lost = true;
                }
            }
        }

        if !to_clipboard {
            return if annotations_lost {
                ScreenshotCompletion::SavedWithoutAnnotations(save_path)
            } else {
                ScreenshotCompletion::Saved(save_path)
            };
        }
        if let Some((png, offered)) =
            Self::publish_image_path_to_clipboard(&save_path, image_sender)
        {
            ScreenshotCompletion::CopiedToClipboard {
                png,
                offered,
                annotations_lost,
            }
        } else {
            ScreenshotCompletion::Failed(capture_failure_detail(true, &save_path))
        }
    }

    /// Draw the annotations into the published PNG.
    ///
    /// Never rewrites the capture in place: `image.save(path)` truncates the
    /// published file before re-encoding, so a failed write (ENOSPC, EIO)
    /// would leave a truncated PNG behind a "saved" toast. The annotated
    /// image goes to a sibling first and replaces the original only once it
    /// is complete; see [`Self::replace_file_atomically`].
    fn bake_annotations_into_png(
        png_path: &str,
        region_origin: (i32, i32),
        annotations: &[ScreenshotAnnotation],
    ) -> BakeResult {
        let mut image = image::open(png_path)?.to_rgba8();
        for annotation in annotations {
            Self::draw_annotation(&mut image, region_origin, annotation);
        }
        Self::replace_file_atomically(Path::new(png_path), |file| {
            use std::io::Write as _;
            let mut writer = io::BufWriter::new(file);
            image.write_to(&mut writer, image::ImageFormat::Png)?;
            writer.flush()?;
            Ok(())
        })
    }

    /// The sibling an annotated re-encode is written to before it replaces
    /// the published capture. Deliberately not the compositor's
    /// `screenshot_staging_path`: that one may still be being unlinked by the
    /// compositor when the watcher already sees the published file.
    fn annotated_staging_path(path: &Path) -> io::Result<PathBuf> {
        let Some(name) = path.file_name() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("screenshot path has no file name: {}", path.display()),
            ));
        };
        let mut staging = name.to_os_string();
        staging.push(".annotated.tmp");
        Ok(path.with_file_name(staging))
    }

    /// Replace `path` with what `encode` writes, all or nothing: encode into
    /// a fresh 0600 sibling (`create_new`, so a planted file or symlink is
    /// refused rather than followed), fsync it, and rename it over the
    /// original. Any failure removes the sibling and leaves the original
    /// untouched. The rename installs a new inode, so the sibling carries
    /// the same private mode the compositor gave the capture.
    fn replace_file_atomically(
        path: &Path,
        encode: impl FnOnce(&mut std::fs::File) -> BakeResult,
    ) -> BakeResult {
        let staging = Self::annotated_staging_path(path)?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            // Screenshots can hold credentials and private conversations.
            options.mode(0o600);
        }
        let mut file = options.open(&staging)?;
        let written = encode(&mut file).and_then(|()| file.sync_all().map_err(Into::into));
        drop(file);
        let published = written.and_then(|()| std::fs::rename(&staging, path).map_err(Into::into));
        if published.is_err()
            && let Err(error) = std::fs::remove_file(&staging)
            && error.kind() != io::ErrorKind::NotFound
        {
            warn!(
                "[take_screenshot] could not remove annotation staging file {}: {error}",
                staging.display()
            );
        }
        published
    }

    pub(super) fn draw_annotation(
        image: &mut RgbaImage,
        region_origin: (i32, i32),
        annotation: &ScreenshotAnnotation,
    ) {
        match annotation {
            ScreenshotAnnotation::Freehand {
                points,
                color,
                width,
            } => {
                for pair in points.windows(2) {
                    Self::draw_line(image, region_origin, pair[0], pair[1], *color, *width);
                }
            }
            ScreenshotAnnotation::Line {
                from,
                to,
                color,
                width,
            } => Self::draw_line(image, region_origin, *from, *to, *color, *width),
            ScreenshotAnnotation::Arrow {
                from,
                to,
                color,
                width,
            } => Self::draw_arrow(image, region_origin, *from, *to, *color, *width),
            ScreenshotAnnotation::Rectangle {
                from,
                to,
                color,
                width,
            } => Self::draw_rect(image, region_origin, *from, *to, *color, *width),
            ScreenshotAnnotation::Ellipse {
                from,
                to,
                color,
                width,
            } => Self::draw_ellipse(image, region_origin, *from, *to, *color, *width),
            ScreenshotAnnotation::FilledRectangle { from, to, color } => {
                Self::fill_region(image, region_origin, *from, *to, |pixel| {
                    *pixel = Rgba(*color);
                });
            }
            ScreenshotAnnotation::Marker {
                points,
                color,
                width,
            } => {
                // A highlighter that overlapped itself would darken at every
                // crossing, so the stroke is masked first and composited once.
                Self::draw_translucent_polyline(image, region_origin, points, *color, *width);
            }
            ScreenshotAnnotation::Pixelate { from, to, block } => {
                Self::pixelate_region(image, region_origin, *from, *to, *block);
            }
            ScreenshotAnnotation::Invert { from, to } => {
                Self::fill_region(image, region_origin, *from, *to, |pixel| {
                    pixel[0] = 255 - pixel[0];
                    pixel[1] = 255 - pixel[1];
                    pixel[2] = 255 - pixel[2];
                });
            }
            ScreenshotAnnotation::Counter {
                at,
                number,
                color,
                radius,
            } => Self::draw_counter(image, region_origin, *at, *number, *color, *radius),
            ScreenshotAnnotation::Text {
                at,
                text,
                color,
                size,
            } => Self::draw_text(image, region_origin, *at, text, *color, *size),
        }
    }

    /// Clip a global-coordinate rectangle to the captured image and apply
    /// `f` to every pixel inside it. The clip is what keeps a drag that ran
    /// off the selection from panicking on an out-of-bounds put.
    fn fill_region(
        image: &mut RgbaImage,
        region_origin: (i32, i32),
        from: (f32, f32),
        to: (f32, f32),
        mut f: impl FnMut(&mut Rgba<u8>),
    ) {
        let Some((x0, y0, x1, y1)) = Self::clipped_region(image, region_origin, from, to) else {
            return;
        };
        for y in y0..y1 {
            for x in x0..x1 {
                f(image.get_pixel_mut(x, y));
            }
        }
    }

    /// The half-open pixel range a global rectangle covers in the captured
    /// image, or `None` when it misses the image entirely.
    fn clipped_region(
        image: &RgbaImage,
        region_origin: (i32, i32),
        from: (f32, f32),
        to: (f32, f32),
    ) -> Option<(u32, u32, u32, u32)> {
        let (ax, ay) = Self::local_point(region_origin, from);
        let (bx, by) = Self::local_point(region_origin, to);
        let x0 = ax.min(bx).max(0);
        let y0 = ay.min(by).max(0);
        let x1 = ax.max(bx).min(image.width() as i32);
        let y1 = ay.max(by).min(image.height() as i32);
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        Some((x0 as u32, y0 as u32, x1 as u32, y1 as u32))
    }

    /// Average each `block`×`block` tile and paint the tile that color.
    fn pixelate_region(
        image: &mut RgbaImage,
        region_origin: (i32, i32),
        from: (f32, f32),
        to: (f32, f32),
        block: u32,
    ) {
        let Some((x0, y0, x1, y1)) = Self::clipped_region(image, region_origin, from, to) else {
            return;
        };
        let block = block.max(1);
        let mut ty = y0;
        while ty < y1 {
            let mut tx = x0;
            let bottom = (ty + block).min(y1);
            while tx < x1 {
                let right = (tx + block).min(x1);
                let mut sum = [0u64; 3];
                let mut count = 0u64;
                for y in ty..bottom {
                    for x in tx..right {
                        let pixel = image.get_pixel(x, y);
                        sum[0] += u64::from(pixel[0]);
                        sum[1] += u64::from(pixel[1]);
                        sum[2] += u64::from(pixel[2]);
                        count += 1;
                    }
                }
                if count > 0 {
                    let average = [
                        (sum[0] / count) as u8,
                        (sum[1] / count) as u8,
                        (sum[2] / count) as u8,
                    ];
                    for y in ty..bottom {
                        for x in tx..right {
                            let pixel = image.get_pixel_mut(x, y);
                            pixel[0] = average[0];
                            pixel[1] = average[1];
                            pixel[2] = average[2];
                        }
                    }
                }
                tx = right;
            }
            ty = bottom;
        }
    }

    /// Conservative half-open bounds of the brushed polyline, clipped to
    /// the image. Bresenham centers stay inside each endpoint pair's bounds;
    /// the round brush never visits outside its integer radius.
    fn marker_mask_bounds(
        image_size: (u32, u32),
        region_origin: (i32, i32),
        points: &[(f32, f32)],
        width: u32,
    ) -> Option<(u32, u32, u32, u32)> {
        let radius = i64::from((width as i32).max(1) / 2);
        let mut left = i64::MAX;
        let mut top = i64::MAX;
        let mut right = i64::MIN;
        let mut bottom = i64::MIN;
        for &(x, y) in points {
            // Match local_point's rounding, while keeping bound arithmetic
            // wide even for an off-image point or a negative crop origin.
            let x = i64::from(x.round() as i32) - i64::from(region_origin.0);
            let y = i64::from(y.round() as i32) - i64::from(region_origin.1);
            left = left.min(x - radius);
            top = top.min(y - radius);
            right = right.max(x + radius + 1);
            bottom = bottom.max(y + radius + 1);
        }
        let left = left.max(0);
        let top = top.max(0);
        let right = right.min(i64::from(image_size.0));
        let bottom = bottom.min(i64::from(image_size.1));
        if left >= right || top >= bottom {
            return None;
        }
        Some((left as u32, top as u32, right as u32, bottom as u32))
    }

    /// Lay a translucent stroke down exactly once per pixel.
    ///
    /// Compositing segment by segment would darken every place the stroke
    /// crosses itself — and a freehand stroke crosses itself constantly — so
    /// coverage is collected into a mask first and blended in one pass.
    fn draw_translucent_polyline(
        image: &mut RgbaImage,
        region_origin: (i32, i32),
        points: &[(f32, f32)],
        color: [u8; 4],
        width: u32,
    ) {
        if points.len() < 2 {
            return;
        }
        let Some((x0, y0, x1, y1)) = Self::marker_mask_bounds(
            (image.width(), image.height()),
            region_origin,
            points,
            width,
        ) else {
            return;
        };
        let (Ok(mask_width), Ok(mask_height)) =
            (usize::try_from(x1 - x0), usize::try_from(y1 - y0))
        else {
            return;
        };
        let Some(mask_len) = mask_width.checked_mul(mask_height) else {
            return;
        };
        // This rectangle is a subset of the already allocated RGBA image.
        // One mask covers the entire stroke, so self-intersections still
        // blend once rather than once per segment or brush hit.
        let mut mask = vec![false; mask_len];
        for pair in points.windows(2) {
            Self::trace_line(region_origin, pair[0], pair[1], width, |x, y| {
                if x >= 0 && y >= 0 {
                    let (x, y) = (x as u32, y as u32);
                    if x >= x0 && x < x1 && y >= y0 && y < y1 {
                        mask[(y - y0) as usize * mask_width + (x - x0) as usize] = true;
                    }
                }
            });
        }
        let alpha = f32::from(color[3]) / 255.0;
        for y in y0..y1 {
            for x in x0..x1 {
                if !mask[(y - y0) as usize * mask_width + (x - x0) as usize] {
                    continue;
                }
                let pixel = image.get_pixel_mut(x, y);
                for c in 0..3 {
                    pixel[c] = (f32::from(pixel[c]) * (1.0 - alpha) + f32::from(color[c]) * alpha)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                }
            }
        }
    }

    /// A numbered bubble: a filled disc with the number centred in it.
    fn draw_counter(
        image: &mut RgbaImage,
        region_origin: (i32, i32),
        at: (f32, f32),
        number: u32,
        color: [u8; 4],
        radius: f32,
    ) {
        let (cx, cy) = Self::local_point(region_origin, at);
        let radius = radius.max(1.0);
        let r = radius.ceil() as i32;
        let rgba = Rgba(color);
        for y in cy - r..=cy + r {
            for x in cx - r..=cx + r {
                let dx = (x - cx) as f32;
                let dy = (y - cy) as f32;
                if dx * dx + dy * dy > radius * radius {
                    continue;
                }
                if x >= 0 && y >= 0 && (x as u32) < image.width() && (y as u32) < image.height() {
                    image.put_pixel(x as u32, y as u32, rgba);
                }
            }
        }
        // The numeral goes on in the ink that reads against the bubble.
        let ink = if Self::is_light(color) {
            [20, 20, 20, 255]
        } else {
            [255, 255, 255, 255]
        };
        let label = number.to_string();
        let scale = ((radius * 1.1) as u32 / crate::backend::compositor_font::GLYPH_H).max(1);
        let (pixels, tw, th) =
            crate::backend::compositor_font::render_text_to_rgba(&label, scale, ink);
        Self::blend_rgba(
            image,
            pixels.as_slice(),
            tw,
            th,
            cx - tw as i32 / 2,
            cy - th as i32 / 2,
        );
    }

    /// A typed label, rasterised with the same UI font the compositor draws it
    /// in so the baked PNG matches the live preview.
    fn draw_text(
        image: &mut RgbaImage,
        region_origin: (i32, i32),
        at: (f32, f32),
        text: &str,
        color: [u8; 4],
        size: f32,
    ) {
        if text.is_empty() {
            return;
        }
        let (x, y) = Self::local_point(region_origin, at);
        let config = crate::config::CONFIG.load();
        let (pixels, w, h) = crate::backend::compositor_font::render_ui_text_to_rgba(
            text,
            config.system_ui_font(),
            size,
            color,
        );
        Self::blend_rgba(image, pixels.as_slice(), w, h, x, y);
    }

    /// Visible half-open source coordinates for an RGBA image placed at a
    /// signed destination origin. Wide arithmetic also handles origins far
    /// outside the target without overflowing before clipping.
    fn rgba_blend_bounds(
        target: (u32, u32),
        source: (u32, u32),
        origin: (i32, i32),
    ) -> Option<(u32, u32, u32, u32)> {
        let (w, h) = (i64::from(source.0), i64::from(source.1));
        let (ox, oy) = (i64::from(origin.0), i64::from(origin.1));
        let x0 = (-ox).clamp(0, w);
        let y0 = (-oy).clamp(0, h);
        let x1 = (i64::from(target.0) - ox).clamp(0, w);
        let y1 = (i64::from(target.1) - oy).clamp(0, h);
        (x0 < x1 && y0 < y1).then_some((x0 as u32, y0 as u32, x1 as u32, y1 as u32))
    }

    /// Source-over composite of a straight-alpha RGBA buffer at `(ox, oy)`,
    /// clipped to the image.
    fn blend_rgba(image: &mut RgbaImage, pixels: &[u8], w: u32, h: u32, ox: i32, oy: i32) {
        let Some(stride) = usize::try_from(w).ok().and_then(|w| w.checked_mul(4)) else {
            return;
        };
        let Some(required) = usize::try_from(h).ok().and_then(|h| stride.checked_mul(h)) else {
            return;
        };
        if pixels.len() < required {
            return;
        }
        let Some((x0, y0, x1, y1)) =
            Self::rgba_blend_bounds((image.width(), image.height()), (w, h), (ox, oy))
        else {
            return;
        };
        for y in y0..y1 {
            let ty = (i64::from(oy) + i64::from(y)) as u32;
            for x in x0..x1 {
                let tx = (i64::from(ox) + i64::from(x)) as u32;
                let offset = y as usize * stride + x as usize * 4;
                let alpha = f32::from(pixels[offset + 3]) / 255.0;
                if alpha <= 0.0 {
                    continue;
                }
                let pixel = image.get_pixel_mut(tx, ty);
                for c in 0..3 {
                    pixel[c] = (f32::from(pixel[c]) * (1.0 - alpha)
                        + f32::from(pixels[offset + c]) * alpha)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                }
            }
        }
    }

    /// Rec. 601 luma, used only to pick black or white ink for a bubble.
    fn is_light(color: [u8; 4]) -> bool {
        let luma =
            0.299 * f32::from(color[0]) + 0.587 * f32::from(color[1]) + 0.114 * f32::from(color[2]);
        luma > 140.0
    }

    fn local_point(region_origin: (i32, i32), p: (f32, f32)) -> (i32, i32) {
        (
            (p.0.round() as i32) - region_origin.0,
            (p.1.round() as i32) - region_origin.1,
        )
    }

    /// Visit every pixel a round brush of `width` covers, centred on `(x, y)`.
    fn visit_brush(x: i32, y: i32, width: u32, visit: &mut impl FnMut(i32, i32)) {
        let radius = (width as i32).max(1) / 2;
        for yy in y - radius..=y + radius {
            for xx in x - radius..=x + radius {
                let dx = xx - x;
                let dy = yy - y;
                if dx * dx + dy * dy > radius * radius + radius {
                    continue;
                }
                visit(xx, yy);
            }
        }
    }

    /// Walk the brushed pixels of a line without deciding what to do with
    /// them. Opaque strokes paint as they go; the highlighter instead collects
    /// coverage into a mask so overlaps do not stack.
    fn trace_line(
        region_origin: (i32, i32),
        from: (f32, f32),
        to: (f32, f32),
        width: u32,
        mut visit: impl FnMut(i32, i32),
    ) {
        let (x0, y0) = Self::local_point(region_origin, from);
        let (x1, y1) = Self::local_point(region_origin, to);
        let dx = (x1 - x0).abs();
        let dy = -(y1 - y0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        let (mut x, mut y) = (x0, y0);
        loop {
            Self::visit_brush(x, y, width, &mut visit);
            if x == x1 && y == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x += sx;
            }
            if e2 <= dx {
                err += dx;
                y += sy;
            }
        }
    }

    fn draw_line(
        image: &mut RgbaImage,
        region_origin: (i32, i32),
        from: (f32, f32),
        to: (f32, f32),
        color: [u8; 4],
        width: u32,
    ) {
        let (w, h) = (image.width() as i32, image.height() as i32);
        let rgba = Rgba(color);
        // Repeated brush hits write the same color. Paint immediately rather
        // than retaining every overlapping hit in a line-length-sized buffer.
        Self::trace_line(region_origin, from, to, width, |x, y| {
            if x >= 0 && y >= 0 && x < w && y < h {
                image.put_pixel(x as u32, y as u32, rgba);
            }
        });
    }

    fn draw_arrow(
        image: &mut RgbaImage,
        region_origin: (i32, i32),
        from: (f32, f32),
        to: (f32, f32),
        color: [u8; 4],
        width: u32,
    ) {
        Self::draw_line(image, region_origin, from, to, color, width);
        let angle = (from.1 - to.1).atan2(from.0 - to.0);
        let head = (width as f32 * 4.0).max(14.0);
        for offset in [0.55_f32, -0.55_f32] {
            let p = (
                to.0 + (angle + offset).cos() * head,
                to.1 + (angle + offset).sin() * head,
            );
            Self::draw_line(image, region_origin, to, p, color, width);
        }
    }

    fn draw_rect(
        image: &mut RgbaImage,
        region_origin: (i32, i32),
        from: (f32, f32),
        to: (f32, f32),
        color: [u8; 4],
        width: u32,
    ) {
        let p1 = (from.0.min(to.0), from.1.min(to.1));
        let p2 = (from.0.max(to.0), from.1.max(to.1));
        Self::draw_line(image, region_origin, p1, (p2.0, p1.1), color, width);
        Self::draw_line(image, region_origin, (p2.0, p1.1), p2, color, width);
        Self::draw_line(image, region_origin, p2, (p1.0, p2.1), color, width);
        Self::draw_line(image, region_origin, (p1.0, p2.1), p1, color, width);
    }

    fn draw_ellipse(
        image: &mut RgbaImage,
        region_origin: (i32, i32),
        from: (f32, f32),
        to: (f32, f32),
        color: [u8; 4],
        width: u32,
    ) {
        let cx = (from.0 + to.0) * 0.5;
        let cy = (from.1 + to.1) * 0.5;
        let rx = ((from.0 - to.0).abs() * 0.5).max(1.0);
        let ry = ((from.1 - to.1).abs() * 0.5).max(1.0);
        let steps = ((rx.max(ry) * 6.0) as usize).clamp(32, 720);
        let mut prev = (cx + rx, cy);
        for i in 1..=steps {
            let t = i as f32 / steps as f32 * std::f32::consts::TAU;
            let next = (cx + rx * t.cos(), cy + ry * t.sin());
            Self::draw_line(image, region_origin, prev, next, color, width);
            prev = next;
        }
    }

    fn wait_for_screenshot_file(png_path: &str) -> bool {
        let deadline = std::time::Instant::now() + SCREENSHOT_FILE_TIMEOUT;
        loop {
            if std::fs::metadata(png_path)
                .map(|metadata| metadata.len() > 0)
                .unwrap_or(false)
            {
                return true;
            }
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return false;
            };
            std::thread::sleep(SCREENSHOT_FILE_POLL_INTERVAL.min(remaining));
        }
    }

    /// Read clipboard-staging PNG bytes for the completion watcher.
    ///
    /// With an X11 `clipboard_image_sender`, offers immediately on the worker
    /// (ICCCM INCR lives on that thread) and returns `(png, offered: true)`.
    /// Without a sender (Wayland), only returns `(png, offered: false)` —
    /// `poll_screenshot_completion_jobs` calls [`Jwm::offer_clipboard_png`]
    /// on the main loop where `Backend` is borrowable (`set_clipboard_png`,
    /// then `wl-copy` fallback). Staging files hold private screen contents
    /// and are unlinked on every path.
    fn publish_image_path_to_clipboard(
        png_path: &str,
        image_sender: Option<crate::backend::clipboard_offer::ClipboardImageSender>,
    ) -> Option<(Vec<u8>, bool)> {
        let result = std::fs::read(png_path);
        // Once the bytes are memory-owned the staging file has served its
        // purpose; an unavailable clipboard must not leak it in /tmp.
        let _ = std::fs::remove_file(png_path);
        let png = match result {
            Ok(png) => png,
            Err(error) => {
                error!("[take_screenshot] clipboard source read failed: {error}");
                return None;
            }
        };

        if let Some(image_sender) = image_sender {
            if image_sender.send_png(png.clone()) {
                info!("[take_screenshot] copied image to native X11 clipboard");
                Some((png, true))
            } else {
                error!("[take_screenshot] native X11 clipboard owner is unavailable");
                None
            }
        } else {
            // Defer the offer to the main loop — worker cannot borrow Backend.
            info!("[take_screenshot] clipboard PNG ready for main-loop offer");
            Some((png, false))
        }
    }

    /// Publish in-memory PNG bytes via `wl-copy` (Wayland last-resort fallback).
    ///
    /// Used by [`Jwm::offer_clipboard_png`] when neither an X11 image sender
    /// nor `Backend::set_clipboard_png` is available — not from the screenshot
    /// completion worker.
    pub(crate) fn publish_png_bytes_via_wl_copy(png: &[u8]) -> bool {
        if png.is_empty() || !Self::path_has_executable("wl-copy") {
            return false;
        }
        let Ok((read, mut write)) = std::io::pipe() else {
            return false;
        };
        let bytes = png.to_vec();
        let writer = std::thread::Builder::new()
            .name("jwm-wl-copy-stdin".to_string())
            .spawn(move || {
                use std::io::Write as _;
                let _ = write.write_all(&bytes);
            });
        let Ok(_writer) = writer else {
            return false;
        };
        let output = clipboard_helper_output(
            "wl-copy",
            &["-t", "image/png"],
            std::fs::File::from(std::os::fd::OwnedFd::from(read)),
            CLIPBOARD_HELPER_TIMEOUT,
            MAX_CLIPBOARD_HELPER_STDERR_BYTES,
        );
        match output {
            Ok(output) if output.status.success() => true,
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                error!(
                    "[clipboard] wl-copy failed: status={} stderr={}",
                    output.status,
                    stderr.trim()
                );
                false
            }
            Err(error) => {
                error!("[clipboard] failed to run wl-copy: {error}");
                false
            }
        }
    }

    fn path_has_executable(bin: &str) -> bool {
        let Some(path) = std::env::var_os("PATH") else {
            return false;
        };
        std::env::split_paths(&path).any(|dir| {
            let candidate = dir.join(bin);
            candidate.is_file()
                && std::fs::metadata(&candidate)
                    .map(|m| {
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            m.permissions().mode() & 0o111 != 0
                        }
                        #[cfg(not(unix))]
                        {
                            true
                        }
                    })
                    .unwrap_or(false)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::compositor_common::screenshot_toolbar::ButtonFace;

    fn file_completions() -> [ScreenshotCompletion; 3] {
        [
            ScreenshotCompletion::Saved("/unused/older.png".into()),
            ScreenshotCompletion::SavedWithoutAnnotations("/unused/older.png".into()),
            ScreenshotCompletion::Failed("/unused/older.png".into()),
        ]
    }

    #[test]
    fn screenshot_result_ownership_cancel_then_immediate_new_selection() {
        for completion in file_completions() {
            crate::jwm::features::toggles::keyboard_grab_tests::assert_screenshot_completion_preserves_owner(
                |jwm, backend| {
                    let (old_job, publish_old) = connectivity::BackgroundJob::controlled_for_test();
                    assert!(old_job.started());
                    assert!(old_job.take().is_none());
                    jwm.features.screenshot_completions.push(old_job.into());
                    jwm.poll_screenshot_completion_jobs(backend);
                    assert_eq!(jwm.features.screenshot_completions.len(), 1);
                    assert!(jwm.begin_interactive_capture(backend, "/unused/cancelled.png").unwrap());
                    jwm.features.screenshot.select_rect(Rect::new(3, 4, 50, 60));
                    jwm.cancel_screenshot_select(backend);
                    assert_eq!(jwm.features.screenshot_completions.len(), 1, "cancel must retain already accepted work");
                    assert!(jwm.begin_interactive_capture(backend, "/unused/newer.png").unwrap());
                    jwm.features.screenshot.select_rect(Rect::new(20, 30, 80, 90));
                    jwm.sync_screenshot_toolbar(backend);
                    // The same accepted worker remains pending across cancel
                    // and reopen. Release it only after the new editor owns input.
                    assert_eq!(jwm.features.screenshot_completions.len(), 1);
                    assert!(jwm.features.screenshot_completions[0].take().is_none());
                    publish_old(completion);
                },
            );
        }
    }

    #[test]
    fn screenshot_result_ownership_repeated_alt_s_then_late_completion() {
        for completion in file_completions() {
            crate::jwm::features::toggles::keyboard_grab_tests::assert_screenshot_completion_preserves_owner(
                |jwm, backend| {
                    for _ in 0..3 {
                        // Inject only the prepared path; the real Alt+S
                        // active-selector branch performs the cancellation.
                        assert!(jwm.begin_interactive_capture(backend, "/unused/cancelled.png").unwrap());
                        jwm.take_screenshot(backend, &WMArgEnum::Int(0)).unwrap();
                        assert!(!jwm.features.screenshot.active);
                        assert!(jwm.features.screenshot.output_path.is_none());
                        assert!(jwm.features.screenshot_completions.is_empty());
                    }
                    jwm.features.screenshot_completions.push(connectivity::BackgroundJob::completed_for_test(completion).into());
                },
            );
        }
    }

    #[test]
    fn clipboard_timeout_discards_a_late_memory_writer_without_files() {
        use crate::backend::compositor_common::screenshot::{
            ScreenshotDestination, save_screenshot, screenshot_memory_channel,
        };
        let directory = ScratchDir::new("clipboard-late-memory-writer");
        let sentinel = directory.path().join("saved.png");
        std::fs::write(&sentinel, b"user saved output").unwrap();
        let (sender, receiver, cancellation) = screenshot_memory_channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            blocked.recv().unwrap();
            save_screenshot(
                ScreenshotDestination::Memory(sender),
                &[10, 20, 30, 255],
                1,
                1,
            )
        });
        let completion = Jwm::complete_memory_capture(
            receiver,
            &cancellation,
            (0, 0),
            &[],
            None,
            Duration::from_millis(1),
        );
        assert!(matches!(completion, ScreenshotCompletion::Failed(_)));
        release.send(()).unwrap();
        assert!(writer.join().unwrap().is_err());
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"user saved output");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn private_screenshot_shutdown_cancels_the_detached_worker_before_offer() {
        use crate::backend::compositor_common::screenshot::{
            ScreenshotDestination, save_screenshot, screenshot_memory_channel,
        };
        use crate::jwm::features::monitor_lock::test_support::{
            LockSpyBackend, jwm_on_two_monitors,
        };
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let (sender, receiver, cancellation) = screenshot_memory_channel();
        let worker_gate = cancellation.clone();
        let (native_sender, native_receiver) = std::sync::mpsc::channel();
        let native = crate::backend::clipboard_offer::ClipboardImageSender::new(native_sender);
        let watcher = std::thread::spawn(move || {
            Jwm::complete_memory_capture(
                receiver,
                &worker_gate,
                (0, 0),
                &[],
                Some(native),
                Duration::from_secs(1),
            )
        });
        let (job, _publish) = connectivity::BackgroundJob::controlled_for_test();
        jwm.features
            .screenshot_completions
            .push(ScreenshotCompletionJob {
                job,
                cancellation: Some(cancellation.clone()),
            });
        jwm.cancel_private_screenshot_completions();
        assert!(jwm.features.screenshot_completions.is_empty());
        assert!(cancellation.is_cancelled());
        assert!(
            save_screenshot(ScreenshotDestination::Memory(sender), &[0, 0, 0, 255], 1, 1).is_err()
        );
        assert!(matches!(
            watcher.join().unwrap(),
            ScreenshotCompletion::Failed(_)
        ));
        assert!(native_receiver.try_recv().is_err());
    }

    #[test]
    fn private_screenshot_refused_watcher_closes_its_producer() {
        use crate::backend::compositor_common::screenshot::{
            ScreenshotDestination, save_screenshot, screenshot_memory_channel,
        };
        use crate::jwm::features::monitor_lock::test_support::{
            LockSpyBackend, jwm_on_two_monitors,
        };
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let (sender, _receiver, cancellation) = screenshot_memory_channel();
        jwm.admit_memory_screenshot_completion_job(
            &mut backend,
            connectivity::BackgroundJob::refused(),
            cancellation.clone(),
        );
        assert!(cancellation.is_cancelled());
        assert!(jwm.features.screenshot_completions.is_empty());
        assert!(
            save_screenshot(ScreenshotDestination::Memory(sender), &[0, 0, 0, 255], 1, 1).is_err()
        );
    }

    #[test]
    fn annotated_file_publishes_only_the_final_pixels_and_never_clobbers_a_later_file() {
        use crate::backend::compositor_common::screenshot::{
            ScreenshotDestination, save_screenshot_owned, screenshot_rgba_channel,
        };
        let scratch = ScratchDir::new("annotated-rgba");
        let path = scratch.path().join("shot.png");
        let name = path.to_str().unwrap().to_owned();
        let mark = ScreenshotAnnotation::FilledRectangle {
            from: (95., 51.),
            to: (104., 54.),
            color: [255, 0, 0, 255],
        };
        let readback = || {
            let (sender, receiver, _) = screenshot_rgba_channel();
            let pixels = RgbaImage::from_pixel(8, 6, Rgba([10, 20, 30, 255]));
            save_screenshot_owned(
                ScreenshotDestination::Memory(sender),
                pixels.into_raw(),
                8,
                6,
            )
            .unwrap();
            receiver
        };
        let first = readback();
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 0);
        let save = |receiver| {
            Jwm::complete_annotated_file(
                receiver,
                name.clone(),
                (100, 50),
                std::slice::from_ref(&mark),
            )
        };
        assert_eq!(save(first), ScreenshotCompletion::Saved(name.clone()));
        let baked = image::open(&path).unwrap().to_rgba8();
        assert_eq!(baked.dimensions(), (8, 6));
        assert_eq!(*baked.get_pixel(0, 1), Rgba([255, 0, 0, 255]));
        assert_eq!(*baked.get_pixel(4, 1), Rgba([10, 20, 30, 255]));
        assert_eq!(*baked.get_pixel(0, 0), Rgba([10, 20, 30, 255]));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        std::fs::write(&path, b"later capture").unwrap();
        assert_eq!(save(readback()), ScreenshotCompletion::Failed(name.clone()));
        assert_eq!(std::fs::read(&path).unwrap(), b"later capture");
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_disconnected_annotated_readback_leaves_no_capture_or_staging_file() {
        let scratch = ScratchDir::new("annotated-disconnect");
        let path = scratch.path().join("shot.png").to_str().unwrap().to_owned();
        let (sender, receiver, _) =
            crate::backend::compositor_common::screenshot::screenshot_rgba_channel();
        drop(sender);
        assert_eq!(
            Jwm::complete_annotated_file(receiver, path.clone(), (0, 0), &[]),
            ScreenshotCompletion::Failed(path)
        );
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 0);
    }

    #[test]
    fn private_screenshot_annotations_are_baked_in_memory_and_offered() {
        use crate::backend::compositor_common::screenshot::{
            ScreenshotDestination, save_screenshot, screenshot_memory_channel,
        };
        let (sender, receiver, cancellation) = screenshot_memory_channel();
        let pixels = RgbaImage::from_pixel(8, 6, Rgba([10, 20, 30, 255]));
        save_screenshot(ScreenshotDestination::Memory(sender), pixels.as_raw(), 8, 6).unwrap();
        let annotation = ScreenshotAnnotation::FilledRectangle {
            from: (100.0, 100.0),
            to: (104.0, 104.0),
            color: [255, 0, 0, 255],
        };
        let (native_sender, native_receiver) = std::sync::mpsc::channel();
        let native = crate::backend::clipboard_offer::ClipboardImageSender::new(native_sender);
        let completion = Jwm::complete_memory_capture(
            receiver,
            &cancellation,
            (100, 100),
            &[annotation],
            Some(native),
            Duration::from_secs(1),
        );
        let ScreenshotCompletion::CopiedToClipboard {
            png,
            offered,
            annotations_lost,
        } = completion
        else {
            panic!("memory capture did not complete");
        };
        assert!(offered);
        assert!(!annotations_lost);
        let image = image::load_from_memory(&png).unwrap().into_rgba8();
        assert_eq!(*image.get_pixel(1, 1), Rgba([255, 0, 0, 255]));
        assert_eq!(*image.get_pixel(6, 5), Rgba([10, 20, 30, 255]));
        assert!(native_receiver.try_recv().is_ok());
    }

    #[test]
    fn private_screenshot_annotation_failure_preserves_original_bytes() {
        let original = b"invalid PNG";
        let annotation = ScreenshotAnnotation::FilledRectangle {
            from: (0.0, 0.0),
            to: (4.0, 4.0),
            color: [255, 0, 0, 255],
        };
        let (preserved, lost) = Jwm::annotate_memory_png(original.to_vec(), (0, 0), &[annotation]);
        assert!(lost);
        assert_eq!(preserved, original);
    }

    #[test]
    fn screenshot_result_ownership_late_writer_cannot_replace_newer_saved_capture() {
        use crate::backend::compositor_common::screenshot::save_png_atomically;
        let directory = ScratchDir::new("late-writer");
        let path = directory.path().join("same-destination.png");
        save_png_atomically(&path, &[0, 255, 0, 255], 1, 1).unwrap();
        let newer = std::fs::read(&path).unwrap();
        assert!(save_png_atomically(&path, &[255, 0, 0, 255], 1, 1).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), newer);
        assert!(!screenshot_staging_path(&path).exists());
    }

    #[test]
    fn screenshot_takes_input_only_after_cancelling_the_previous_drag() {
        crate::jwm::features::toggles::keyboard_grab_tests::assert_drag_handoff(
            true,
            |jwm, backend| jwm.begin_interactive_capture(backend, "/unused/handoff.png"),
        );
    }

    #[test]
    fn a_direct_screenshot_preserves_its_retry_until_both_grabs_succeed() {
        crate::jwm::features::toggles::keyboard_grab_tests::assert_drag_handoff(
            true,
            |jwm, backend| {
                let parked = DeferredGrab::new(
                    DeferredGrabAction::Screenshot {
                        output_path: "/unused/parked.png".into(),
                    },
                    std::time::Instant::now(),
                );
                jwm.features.deferred_grab = Some(parked.clone());
                let result = jwm.begin_interactive_capture(backend, "/unused/handoff.png");
                if matches!(result, Ok(true)) {
                    assert!(jwm.features.deferred_grab.is_none());
                } else {
                    // Pointer-busy, pointer transport failure and keyboard
                    // refusal never claim ownership of the pending request.
                    assert_eq!(jwm.features.deferred_grab.as_ref(), Some(&parked));
                }
                result
            },
        );
    }

    #[test]
    fn screenshot_watcher_admission_refuses_fullscreen_before_path_preflight() {
        use crate::jwm::features::monitor_lock::test_support::{
            LockSpyBackend, jwm_on_two_monitors,
        };
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        // Retained handles consume slots until the normal completion poll.
        // Refused test handles avoid starting any file watcher or host process.
        for _ in 0..MAX_SCREENSHOT_WATCHERS {
            jwm.features
                .screenshot_completions
                .push(connectivity::BackgroundJob::refused().into());
        }
        let error = jwm.submit_screenshot_fullscreen(&mut backend).unwrap_err();
        assert!(error.to_string().contains("screenshot busy"));
        assert_eq!(
            jwm.features.screenshot_completions.len(),
            MAX_SCREENSHOT_WATCHERS
        );
    }

    #[test]
    fn screenshot_watcher_admission_cleans_up_a_refused_selection() {
        use crate::jwm::features::monitor_lock::test_support::{
            LockSpyBackend, jwm_on_two_monitors,
        };
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        for _ in 0..MAX_SCREENSHOT_WATCHERS {
            jwm.features
                .screenshot_completions
                .push(connectivity::BackgroundJob::refused().into());
        }
        jwm.features.screenshot.start();
        jwm.features.screenshot.output_path = Some("/nonexistent/not-captured.png".into());
        jwm.features.screenshot.select_rect(Rect::new(0, 0, 8, 8));
        jwm.finish_screenshot_select(&mut backend, false);
        assert!(!jwm.features.screenshot.active);
        assert!(jwm.features.screenshot.output_path.is_none());
        assert_eq!(
            jwm.features.screenshot_completions.len(),
            MAX_SCREENSHOT_WATCHERS
        );
    }

    #[test]
    fn screenshot_watcher_admission_precedes_capture_and_never_evicts_live_jobs() {
        const SOURCE: &str = include_str!("screenshot.rs");
        let shipped = SOURCE.split_once("#[cfg(test)]").unwrap().0;
        let full = shipped
            .split_once("fn submit_screenshot_fullscreen")
            .unwrap()
            .1
            .split_once("fn cancel_screenshot_select")
            .unwrap()
            .0;
        assert!(
            full.find("ensure_screenshot_completion_capacity").unwrap()
                < full.find("prepare_screenshot_path").unwrap()
        );
        let region = shipped
            .split_once("fn finish_screenshot_select")
            .unwrap()
            .1
            .split_once("fn ensure_screenshot_completion_capacity")
            .unwrap()
            .0;
        let admission = region
            .find("if self.ensure_screenshot_completion_capacity")
            .unwrap();
        assert!(region.find("ungrab_keyboard()").unwrap() < admission);
        assert!(region.find("ungrab_pointer()").unwrap() < admission);
        assert!(
            admission
                < region
                    .find("execute_capture_plan_to_memory(backend")
                    .unwrap()
        );
        assert!(admission < region.find("execute_capture_plan(backend").unwrap());
        let track = shipped
            .split_once("fn track_screenshot_completion")
            .unwrap()
            .1
            .split_once("fn complete_capture")
            .unwrap()
            .0;
        assert!(
            track.find("screenshot_watcher_capacity").unwrap()
                < track.find("BackgroundJob::spawn").unwrap()
        );
        assert!(!track.contains("screenshot_completions.remove"));
        for pending in 0..MAX_SCREENSHOT_WATCHERS {
            assert!(screenshot_watcher_capacity(pending).is_ok());
        }
        assert!(screenshot_watcher_capacity(MAX_SCREENSHOT_WATCHERS).is_err());
        assert!(screenshot_watcher_capacity(usize::MAX).is_err());
    }

    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(label: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock is after Unix epoch")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "jwm-screenshot-{label}-{}-{nanos}-{sequence}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create screenshot test directory");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Every grab-holding mode `take_screenshot` must not stack a selector
    /// over, set up by hand on a fresh `Jwm`.
    fn grab_holding_modes() -> Vec<(&'static str, fn(&mut Jwm))> {
        vec![
            ("a system UI panel", |jwm: &mut Jwm| {
                jwm.features.system_ui = crate::jwm::features::SystemUiState::notification_center(
                    &jwm.features.notifications,
                    0,
                );
            }),
            ("the overview", |jwm: &mut Jwm| {
                jwm.features.overview.active = true;
            }),
            ("expose", |jwm: &mut Jwm| {
                jwm.features.expose_active = true;
            }),
            ("screen annotation", |jwm: &mut Jwm| {
                jwm.features.annotation_active = true;
            }),
        ]
    }

    /// The selector takes the keyboard and the pointer, and IPC reaches
    /// `take_screenshot` whatever is on screen: over an open panel it armed a
    /// selector the panel's exit then ungrabbed. It is refused — before a
    /// path is chosen, so nothing is created on disk — and a request parked
    /// for the pointer goes with it.
    #[test]
    fn take_screenshot_refuses_to_stack_on_a_grab_holding_mode() {
        use crate::jwm::features::monitor_lock::test_support::{
            LockSpyBackend, jwm_on_two_monitors,
        };

        for (mode, enter) in grab_holding_modes() {
            let mut backend = LockSpyBackend::new();
            let mut jwm = jwm_on_two_monitors(&mut backend);
            enter(&mut jwm);
            jwm.features.deferred_grab = Some(DeferredGrab::new(
                DeferredGrabAction::Screenshot {
                    output_path: "/nonexistent/parked.png".into(),
                },
                std::time::Instant::now(),
            ));

            let error = jwm
                .take_screenshot(&mut backend, &WMArgEnum::Int(0))
                .expect_err("the selector must not open over another mode");

            assert!(error.to_string().contains(mode), "{mode}: {error}");
            assert!(!jwm.features.screenshot.active, "{mode}");
            assert!(jwm.features.deferred_grab.is_none(), "{mode}");
        }
    }

    #[test]
    fn a_direct_screenshot_start_retires_older_deferred_surfaces() {
        use crate::jwm::features::monitor_lock::test_support::{
            LockSpyBackend, jwm_on_two_monitors,
        };

        for action in [
            DeferredGrabAction::Screenshot {
                output_path: "/unused/older-shot.png".into(),
            },
            DeferredGrabAction::ShellHub { route: None },
        ] {
            let mut backend = LockSpyBackend::new();
            let mut jwm = jwm_on_two_monitors(&mut backend);
            jwm.features.deferred_grab = Some(DeferredGrab::new(action, std::time::Instant::now()));
            jwm.features
                .screenshot_completions
                .push(connectivity::BackgroundJob::refused().into());

            // A second direct request wins the grabs before the maintenance
            // tick can revisit the old, pointer-busy request. No capture or
            // output preflight runs in this display-free fixture.
            assert!(
                jwm.begin_interactive_capture(&mut backend, "/unused/newer-shot.png")
                    .unwrap()
            );
            assert!(jwm.features.screenshot.active);
            assert_eq!(
                jwm.features.screenshot.output_path.as_deref(),
                Some("/unused/newer-shot.png")
            );
            assert!(
                jwm.features.deferred_grab.is_none(),
                "the older surface must lose its retry when the new selector owns input"
            );
            assert_eq!(jwm.features.screenshot_completions.len(), 1);
            jwm.cancel_screenshot_select(&mut backend);
        }
    }

    fn assert_direct_screenshot_cannot_replay_after_exit(finish: bool) {
        use crate::jwm::features::monitor_lock::test_support::{
            LockSpyBackend, jwm_on_two_monitors,
        };
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let now = std::time::Instant::now();
        jwm.features.deferred_grab = Some(DeferredGrab::new(
            DeferredGrabAction::Screenshot {
                output_path: "/unused/older-shot.png".into(),
            },
            now,
        ));
        assert!(
            jwm.begin_interactive_capture(&mut backend, "/unused/newer-shot.png")
                .unwrap()
        );
        if finish {
            // Exercise completion's own cleanup branch without asking for an
            // actual screenshot, writing files, or starting a watcher.
            jwm.features.screenshot.select_rect(Rect::new(0, 0, 1, 1));
            jwm.finish_screenshot_select(&mut backend, false);
        } else {
            jwm.cancel_screenshot_select(&mut backend);
        }
        assert!(!jwm.features.screenshot.active);
        assert!(jwm.features.screenshot.output_path.is_none());
        for _ in 0..2 {
            jwm.tick_deferred_grab(&mut backend, now);
            assert!(
                !jwm.features.screenshot.active,
                "a selector that already exited must not reopen from an older retry"
            );
            assert!(!jwm.features.system_ui.is_active());
            assert!(jwm.features.deferred_grab.is_none());
        }
        assert!(jwm.features.screenshot_completions.is_empty());
    }

    #[test]
    fn a_cancelled_direct_screenshot_cannot_replay_an_older_retry() {
        assert_direct_screenshot_cannot_replay_after_exit(false);
    }

    #[test]
    fn a_completed_direct_screenshot_cannot_replay_an_older_retry() {
        assert_direct_screenshot_cannot_replay_after_exit(true);
    }

    /// A selector parked waiting for the pointer is dropped, not armed, when
    /// a grab-holding mode came up meanwhile — the same refusal as
    /// `take_screenshot`'s, for the request that got in before the mode did.
    #[test]
    fn a_parked_screenshot_is_dropped_when_a_grab_holding_mode_came_up() {
        use crate::jwm::features::monitor_lock::test_support::{
            LockSpyBackend, jwm_on_two_monitors,
        };

        let park = |jwm: &mut Jwm| {
            jwm.features.deferred_grab = Some(DeferredGrab::new(
                DeferredGrabAction::Screenshot {
                    output_path: "/nonexistent/parked.png".into(),
                },
                std::time::Instant::now(),
            ));
        };

        // Control: with nothing else on screen the retry arms the selector,
        // so the refusals below are the check's doing.
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        park(&mut jwm);
        jwm.tick_deferred_grab(&mut backend, std::time::Instant::now());
        assert!(jwm.features.screenshot.active);
        assert!(jwm.features.deferred_grab.is_none());
        jwm.cancel_screenshot_select(&mut backend);

        for (mode, enter) in grab_holding_modes() {
            let mut backend = LockSpyBackend::new();
            let mut jwm = jwm_on_two_monitors(&mut backend);
            park(&mut jwm);
            enter(&mut jwm);

            jwm.tick_deferred_grab(&mut backend, std::time::Instant::now());

            assert!(!jwm.features.screenshot.active, "{mode}");
            assert!(jwm.features.deferred_grab.is_none(), "{mode}");
        }
    }

    #[test]
    fn quit_discards_deferred_surfaces_before_the_next_retry() {
        use crate::jwm::features::monitor_lock::test_support::{
            LockSpyBackend, jwm_on_two_monitors,
        };

        for action in [
            DeferredGrabAction::Screenshot {
                output_path: "/nonexistent/parked.png".into(),
            },
            DeferredGrabAction::ShellHub { route: None },
        ] {
            let mut backend = LockSpyBackend::new();
            let mut jwm = jwm_on_two_monitors(&mut backend);
            let now = std::time::Instant::now();
            jwm.features.deferred_grab = Some(DeferredGrab::new(action, now));
            jwm.quit(&mut backend, &WMArgEnum::Int(0)).unwrap();
            jwm.tick_deferred_grab(&mut backend, now);
            assert!(jwm.features.deferred_grab.is_none());
            assert!(!jwm.features.screenshot.active);
            assert!(!jwm.features.system_ui.is_active());
            // The discarded request cannot replay on a later tick.
            jwm.tick_deferred_grab(&mut backend, now);
            assert!(!jwm.features.screenshot.active);
            assert!(!jwm.features.system_ui.is_active());
        }
    }

    #[test]
    fn dropping_a_deferred_surface_on_exit_preserves_submitted_capture_jobs() {
        use crate::jwm::features::monitor_lock::test_support::{
            LockSpyBackend, jwm_on_two_monitors,
        };

        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        jwm.features
            .screenshot_completions
            .push(connectivity::BackgroundJob::refused().into());
        jwm.features.deferred_grab = Some(DeferredGrab::new(
            DeferredGrabAction::Screenshot {
                output_path: "/nonexistent/parked.png".into(),
            },
            std::time::Instant::now(),
        ));
        jwm.quit(&mut backend, &WMArgEnum::Int(0)).unwrap();
        jwm.tick_deferred_grab(&mut backend, std::time::Instant::now());
        assert!(jwm.features.deferred_grab.is_none());
        assert_eq!(jwm.features.screenshot_completions.len(), 1);
    }

    #[test]
    fn the_screenshot_workers_survive_an_os_that_refuses_a_thread() {
        // The completion watcher spawns from the event loop, and a plain
        // `spawn` panics when the OS refuses a thread (a pids cgroup limit,
        // RLIMIT_NPROC, memory pressure) — which on that thread ends the
        // session, every window, for one screenshot. All capture follow-up
        // work therefore runs through `BackgroundJob`, whose named `Builder`
        // turns a refusal into a logged warning and a slot that never fills.
        // Needles are assembled at runtime and the haystack stops at this
        // module, so neither can match here.
        const SOURCE: &str = include_str!("screenshot.rs");
        let shipped = SOURCE
            .split_once("#[cfg(test)]")
            .expect("the test module")
            .0;
        let panicking = format!("{}{}", "std::thread::", "spawn(");
        assert!(
            !shipped.contains(&panicking),
            "a screenshot worker regained a compositor-killing thread spawn"
        );
        let tracked = format!("{}{}", "BackgroundJob::", "spawn");
        assert!(
            shipped.contains(&tracked),
            "capture completion is no longer watched through a BackgroundJob"
        );
    }

    #[test]
    fn completion_toasts_follow_the_destination_and_only_failures_break_dnd() {
        use crate::jwm::features::notifications::system_toast_allowed;

        // File destination: the saved path is the whole point of the card.
        let saved = screenshot_completion_toast(&ScreenshotCompletion::Saved(
            "/home/u/Pictures/shot.png".into(),
        ));
        assert_eq!(saved.title, "\u{f030}  Screenshot saved");
        assert_eq!(saved.body, "/home/u/Pictures/shot.png");
        assert_eq!(saved.urgency, 1);
        assert!(saved.actions.is_empty() && saved.notification_id == 0);

        // Clipboard destination: the private staging path must not surface.
        let copied = screenshot_completion_toast(&ScreenshotCompletion::CopiedToClipboard {
            png: vec![1, 2, 3],
            offered: false,
            annotations_lost: false,
        });
        assert_eq!(copied.title, "\u{f030}  Screenshot copied to clipboard");
        assert!(copied.body.is_empty());
        assert!(!copied.body.contains("/tmp/.jwm-screenshot-clipboard"));

        // Failures are critical so Do-Not-Disturb cannot hide them; the
        // success cards stay quiet exactly like any system toast.
        let failed = screenshot_completion_toast(&ScreenshotCompletion::Failed(
            "/home/u/Pictures/shot.png".into(),
        ));
        assert_eq!(failed.title, "\u{f030}  Screenshot failed");
        assert_eq!(failed.urgency, 2);
        assert!(system_toast_allowed(true, failed.urgency));
        assert!(!system_toast_allowed(true, saved.urgency));
        assert!(!system_toast_allowed(true, copied.urgency));
        assert!(system_toast_allowed(false, saved.urgency));
    }

    #[test]
    fn a_capture_that_lost_its_ink_says_so_even_under_dnd() {
        use crate::jwm::features::notifications::system_toast_allowed;

        let toast = screenshot_completion_toast(&ScreenshotCompletion::SavedWithoutAnnotations(
            "/home/u/Pictures/shot.png".into(),
        ));
        assert_eq!(
            toast.title,
            "\u{f030}  Screenshot saved without annotations"
        );
        assert_eq!(toast.body, "/home/u/Pictures/shot.png");
        assert_eq!(toast.urgency, 2);
        assert!(system_toast_allowed(true, toast.urgency));
    }

    #[test]
    fn a_copied_capture_that_lost_its_ink_says_so_even_under_dnd() {
        use crate::jwm::features::notifications::system_toast_allowed;

        let toast = screenshot_completion_toast(&ScreenshotCompletion::CopiedToClipboard {
            png: vec![1, 2, 3],
            offered: false,
            annotations_lost: true,
        });
        assert_eq!(
            toast.title,
            "\u{f030}  Screenshot copied without annotations"
        );
        assert!(
            toast.body.is_empty(),
            "the private staging path must not surface"
        );
        assert_eq!(toast.urgency, 2);
        assert!(system_toast_allowed(true, toast.urgency));
    }

    fn write_capture(path: &Path) -> Vec<u8> {
        RgbaImage::from_pixel(8, 6, Rgba([10, 20, 30, 255]))
            .save(path)
            .expect("write the published capture");
        std::fs::read(path).expect("read the published capture")
    }

    /// The regression: the old bake rewrote the published PNG in place, so
    /// a write that failed partway left a truncated file. The replacement is
    /// all or nothing — a mid-write failure keeps every original byte.
    #[test]
    fn a_rewrite_that_fails_mid_write_leaves_the_published_capture_intact() {
        use std::io::Write as _;

        let scratch = ScratchDir::new("bake-mid-write");
        let path = scratch.path().join("shot.png");
        let original = write_capture(&path);

        let result = Jwm::replace_file_atomically(&path, |file| {
            file.write_all(&original[..original.len() / 2])?;
            Err(io::Error::other("no space left on device").into())
        });

        assert!(result.is_err());
        assert_eq!(std::fs::read(&path).expect("capture survives"), original);
        let staging = Jwm::annotated_staging_path(&path).expect("staging name");
        assert!(!staging.exists(), "the half-written sibling is removed");
    }

    #[test]
    fn a_bake_that_cannot_stage_reports_the_lost_ink_and_keeps_the_capture() {
        let scratch = ScratchDir::new("bake-no-staging");
        let path = scratch.path().join("shot.png");
        let original = write_capture(&path);
        // Something already holds the sibling's name: `create_new` refuses
        // it, so the bake fails before a byte of the capture is touched.
        let staging = Jwm::annotated_staging_path(&path).expect("staging name");
        std::fs::create_dir(&staging).expect("occupy the staging name");

        let completion = Jwm::complete_capture(
            path.to_string_lossy().into_owned(),
            (0, 0),
            vec![ScreenshotAnnotation::FilledRectangle {
                from: (0.0, 0.0),
                to: (4.0, 4.0),
                color: [255, 0, 0, 255],
            }],
            false,
            None,
        );

        assert_eq!(
            completion,
            ScreenshotCompletion::SavedWithoutAnnotations(path.to_string_lossy().into_owned())
        );
        assert_eq!(std::fs::read(&path).expect("capture survives"), original);
        assert!(
            staging.is_dir(),
            "a name the bake did not create is not removed"
        );
    }

    /// The clipboard twin of the test above: the unannotated capture is
    /// still published, but the completion carries the lost ink so the
    /// toast cannot claim a plain "copied".
    #[test]
    fn a_clipboard_bake_that_cannot_stage_reports_the_lost_ink() {
        let scratch = ScratchDir::new("bake-no-staging-clipboard");
        let path = scratch.path().join("shot.png");
        let original = write_capture(&path);
        let staging = Jwm::annotated_staging_path(&path).expect("staging name");
        std::fs::create_dir(&staging).expect("occupy the staging name");

        let completion = Jwm::complete_capture(
            path.to_string_lossy().into_owned(),
            (0, 0),
            vec![ScreenshotAnnotation::FilledRectangle {
                from: (0.0, 0.0),
                to: (4.0, 4.0),
                color: [255, 0, 0, 255],
            }],
            true,
            None,
        );

        assert_eq!(
            completion,
            ScreenshotCompletion::CopiedToClipboard {
                png: original,
                offered: false,
                annotations_lost: true,
            }
        );
        assert_eq!(screenshot_completion_toast(&completion).urgency, 2);
        assert!(!path.exists(), "the clipboard staging file is consumed");
    }

    #[test]
    fn a_successful_bake_replaces_the_capture_privately() {
        let scratch = ScratchDir::new("bake-success");
        let path = scratch.path().join("shot.png");
        write_capture(&path);

        let completion = Jwm::complete_capture(
            path.to_string_lossy().into_owned(),
            (100, 50),
            vec![ScreenshotAnnotation::FilledRectangle {
                from: (100.0, 50.0),
                to: (104.0, 54.0),
                color: [255, 0, 0, 255],
            }],
            false,
            None,
        );

        assert_eq!(
            completion,
            ScreenshotCompletion::Saved(path.to_string_lossy().into_owned())
        );
        let baked = image::open(&path).expect("baked PNG decodes").to_rgba8();
        assert_eq!(baked.dimensions(), (8, 6));
        assert_eq!(*baked.get_pixel(1, 1), Rgba([255, 0, 0, 255]));
        assert_eq!(*baked.get_pixel(6, 5), Rgba([10, 20, 30, 255]));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "the replacement stays private");
        }
        let staging = Jwm::annotated_staging_path(&path).expect("staging name");
        assert!(!staging.exists(), "the sibling became the capture");
    }

    #[test]
    fn failure_mapping_names_the_file_but_not_the_private_staging_path() {
        // File destination: the body is the PNG that never landed.
        assert_eq!(
            capture_failure_detail(false, "/home/u/Pictures/shot.png"),
            "/home/u/Pictures/shot.png"
        );
        // Clipboard destination: the staging path is a private /tmp file that
        // is gone by report time; the body must say what failed instead.
        let detail = capture_failure_detail(true, "/tmp/.jwm-screenshot-clipboard-1-2.png");
        assert_eq!(detail, "the capture could not be copied to the clipboard");
        assert!(!detail.contains("/tmp/"));
    }

    #[test]
    fn clipboard_helper_preserves_input_and_bounds_stderr() {
        let scratch = ScratchDir::new("clipboard-helper-io");
        let input = scratch.path().join("image.png");
        std::fs::write(&input, b"png payload").unwrap();

        let output = clipboard_helper_output(
            "sh",
            &["-c", "test \"$(cat)\" = 'png payload'; printf 123456789"],
            std::fs::File::open(&input).unwrap(),
            Duration::from_secs(1),
            8,
        )
        .expect("stdout is discarded rather than retained");
        assert!(output.status.success());
        assert!(output.stdout.is_empty());

        let error = clipboard_helper_output(
            "sh",
            &["-c", "cat >/dev/null; printf 123456789 >&2"],
            std::fs::File::open(&input).unwrap(),
            Duration::from_secs(1),
            8,
        )
        .expect_err("oversized stderr must be rejected");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn clipboard_helper_wait_has_a_hard_deadline() {
        let scratch = ScratchDir::new("clipboard-helper-timeout");
        let input = scratch.path().join("image.png");
        std::fs::write(&input, b"png payload").unwrap();

        let started = std::time::Instant::now();
        let error = clipboard_helper_output(
            "sh",
            &["-c", "cat >/dev/null; exec sleep 10"],
            std::fs::File::open(input).unwrap(),
            Duration::from_millis(25),
            64,
        )
        .expect_err("sleeping clipboard helper must time out");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn clipboard_helper_preserves_successful_background_owner() {
        let scratch = ScratchDir::new("clipboard-helper-owner");
        let input = scratch.path().join("image.png");
        let marker = scratch.path().join("owner-finished");
        std::fs::write(&input, vec![0x5a; 2 * 1024 * 1024]).unwrap();
        let marker_arg = marker.to_string_lossy().into_owned();

        let output = clipboard_helper_output(
            "sh",
            &[
                "-c",
                // Publish the receipt atomically: existence alone would otherwise
                // let the observer open the file between create and printf.
                "cat >/dev/null; (sleep 0.05; printf ready > \"$1.tmp\" && mv \"$1.tmp\" \"$1\") &",
                "jwm-clipboard-test",
                &marker_arg,
            ],
            std::fs::File::open(input).unwrap(),
            Duration::from_secs(2),
            64,
        )
        .expect("successful selection launcher should return");
        assert!(output.status.success());

        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while !marker.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(std::fs::read(marker).unwrap(), b"ready");
    }

    #[test]
    fn native_clipboard_takes_large_png_bytes_and_unlinks_staging_file() {
        let scratch = ScratchDir::new("native-clipboard-large-png");
        let input = scratch.path().join("image.png");
        // Reproduce the observed failure size: just beyond xclip 0.13's
        // 1,048,575-byte cliff.
        let expected = vec![0x96; 1_053_049];
        std::fs::write(&input, &expected).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let image_sender = crate::backend::clipboard_offer::ClipboardImageSender::new(send);

        Jwm::publish_image_path_to_clipboard(input.to_str().unwrap(), Some(image_sender));

        assert!(!input.exists());
        let crate::backend::clipboard_offer::ClipboardOffer::Png(actual) =
            receive.recv_timeout(Duration::from_secs(1)).unwrap()
        else {
            panic!("native clipboard received a non-PNG offer");
        };
        assert_eq!(actual, expected);
    }

    #[test]
    fn native_clipboard_sender_marks_completion_as_already_offered() {
        let scratch = ScratchDir::new("native-clipboard-offered-flag");
        let input = scratch.path().join("image.png");
        let expected = b"already-offered-png".to_vec();
        std::fs::write(&input, &expected).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let image_sender = crate::backend::clipboard_offer::ClipboardImageSender::new(send);

        let (png, offered) =
            Jwm::publish_image_path_to_clipboard(input.to_str().unwrap(), Some(image_sender))
                .expect("sender path must return bytes");
        assert_eq!(png, expected);
        assert!(
            offered,
            "successful send_png must tag offered=true for poll honesty"
        );
        assert!(!input.exists());
        let crate::backend::clipboard_offer::ClipboardOffer::Png(actual) =
            receive.recv_timeout(Duration::from_secs(1)).unwrap()
        else {
            panic!("native clipboard received a non-PNG offer");
        };
        assert_eq!(actual, expected);
    }

    #[test]
    fn clipboard_staging_without_sender_returns_bytes_without_wl_copy() {
        let scratch = ScratchDir::new("clipboard-defer-no-sender");
        let input = scratch.path().join("image.png");
        let expected = b"deferred-png-payload".to_vec();
        std::fs::write(&input, &expected).unwrap();

        let got = Jwm::publish_image_path_to_clipboard(input.to_str().unwrap(), None)
            .expect("bytes must return without a sender");
        assert_eq!(got, (expected, false));
        assert!(!input.exists(), "staging file must still be unlinked");

        // Source pin: the worker path must not arm wl-copy anymore.
        const SOURCE: &str = include_str!("screenshot.rs");
        let publish = SOURCE
            .split_once("fn publish_image_path_to_clipboard(")
            .expect("publish_image_path_to_clipboard")
            .1
            .split_once("pub(crate) fn publish_png_bytes_via_wl_copy(")
            .expect("publish_png_bytes_via_wl_copy follows")
            .0;
        assert!(
            !publish.contains("publish_png_bytes_via_wl_copy")
                && !publish.contains("use_wl_copy")
                && !publish.contains("path_has_executable(\"wl-copy\")"),
            "worker without sender must not call wl-copy; defer to poll offer"
        );
    }

    #[test]
    fn screenshot_clipboard_completion_offers_before_record() {
        const SOURCE: &str = include_str!("screenshot.rs");
        let shipped = SOURCE
            .split_once("#[cfg(test)]")
            .expect("the test module")
            .0;
        let poll = shipped
            .split_once("fn poll_screenshot_completion_jobs(")
            .expect("poll_screenshot_completion_jobs")
            .1
            .split_once("fn take_screenshot_fullscreen(")
            .expect("next fn after poll")
            .0;
        let offer_at = poll
            .find("offer_clipboard_png(")
            .expect("poll must call offer_clipboard_png");
        let record_at = poll
            .find("record_clipboard_png(")
            .expect("poll must record after a successful offer");
        assert!(
            offer_at < record_at,
            "offer_clipboard_png must run before record_clipboard_png"
        );
        assert!(
            poll.contains("screenshot_clipboard_poll_succeeded(offer_ok, offered)"),
            "poll must soft-succeed when the worker already offered"
        );
        assert!(
            poll.contains("worker already offered"),
            "failed re-offer after worker land must log soft-fail, not claim failure"
        );
        assert!(
            !shipped.contains("use_wl_copy"),
            "wl-copy arming via is_udev_backend must not return to the watcher path"
        );
        let track = shipped
            .split_once("fn track_screenshot_completion(")
            .expect("track_screenshot_completion")
            .1
            .split_once("fn complete_capture(")
            .expect("complete_capture follows")
            .0;
        assert!(
            !track.contains("is_udev_backend"),
            "nested Wayland must not be gated on udev for clipboard deferral"
        );
    }

    #[test]
    fn clipboard_poll_honesty_keeps_worker_offer_and_wayland_first_offer() {
        // X11: worker already offered; a redundant poll re-offer failure must
        // still count as success — the clipboard already has the PNG.
        assert!(screenshot_clipboard_poll_succeeded(false, true));
        assert!(screenshot_clipboard_poll_succeeded(true, true));
        // Wayland / no sender: first offer is on poll; failure stays failure.
        assert!(!screenshot_clipboard_poll_succeeded(false, false));
        assert!(screenshot_clipboard_poll_succeeded(true, false));

        // Worker tags offered=true only after send_png; no sender → false.
        const SOURCE: &str = include_str!("screenshot.rs");
        let publish = SOURCE
            .split_once("fn publish_image_path_to_clipboard(")
            .expect("publish_image_path_to_clipboard")
            .1
            .split_once("pub(crate) fn publish_png_bytes_via_wl_copy(")
            .expect("publish_png_bytes_via_wl_copy follows")
            .0;
        assert!(
            publish.contains("Some((png, true))") && publish.contains("Some((png, false))"),
            "worker must tag offered=true on send_png success and false when deferred"
        );
        let poll = SOURCE
            .split_once("fn poll_screenshot_completion_jobs(")
            .expect("poll_screenshot_completion_jobs")
            .1
            .split_once("fn take_screenshot_fullscreen(")
            .expect("next fn after poll")
            .0;
        let success_gate = poll
            .find("screenshot_clipboard_poll_succeeded(offer_ok, offered)")
            .expect("poll must gate toast on soft-success helper");
        let failed_toast = poll
            .find("ScreenshotCompletion::Failed(")
            .expect("never-offered poll failure must still push Failed toast");
        assert!(
            success_gate < failed_toast,
            "soft-success path must precede the Failed toast branch"
        );
        assert!(
            poll.contains("record_clipboard_png(&png)"),
            "worker-offered soft-success must still record into history"
        );
    }

    #[test]
    fn screenshot_path_preflight_creates_directory_and_cleans_probe() {
        let scratch = ScratchDir::new("preflight-ok");
        let output_dir = scratch.path().join("Pictures");

        let path = prepare_screenshot_path_in_directory(&output_dir, "shot.png").unwrap();

        assert_eq!(path, output_dir.join("shot.png"));
        assert!(output_dir.is_dir());
        assert!(!path.exists(), "preflight must not publish an empty PNG");
        assert!(
            !screenshot_staging_path(&path).exists(),
            "the staging probe must be removed before submission"
        );
    }

    #[test]
    fn screenshot_path_preflight_rejects_a_non_directory_target() {
        let scratch = ScratchDir::new("directory-error");
        let not_a_directory = scratch.path().join("Pictures");
        std::fs::write(&not_a_directory, b"file").unwrap();

        let error = prepare_screenshot_path_in_directory(&not_a_directory, "shot.png").unwrap_err();

        assert!(error.to_string().contains("output directory"));
    }

    #[test]
    fn screenshot_path_preflight_rejects_an_uncreatable_staging_file() {
        let scratch = ScratchDir::new("staging-error");
        let output_dir = scratch.path().join("Pictures");
        std::fs::create_dir_all(&output_dir).unwrap();
        let output_path = output_dir.join("shot.png");
        std::fs::create_dir(screenshot_staging_path(&output_path)).unwrap();

        let error = prepare_screenshot_path_in_directory(&output_dir, "shot.png").unwrap_err();

        assert!(error.to_string().contains("staging file"));
        assert!(!output_path.exists());
    }

    #[test]
    fn screenshot_path_preflight_uses_fallback_and_reports_double_failure() {
        let scratch = ScratchDir::new("fallback");
        let blocked_preferred = scratch.path().join("preferred-file");
        std::fs::write(&blocked_preferred, b"file").unwrap();
        let fallback = scratch.path().join("fallback");

        let path = prepare_screenshot_path_with_fallback(&blocked_preferred, &fallback, "shot.png")
            .unwrap();
        assert_eq!(path, fallback.join("shot.png"));

        let blocked_fallback = scratch.path().join("fallback-file");
        std::fs::write(&blocked_fallback, b"file").unwrap();
        let error = prepare_screenshot_path_with_fallback(
            &blocked_preferred,
            &blocked_fallback,
            "other.png",
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("preferred-file"));
        assert!(message.contains("fallback-file"));
        assert!(message.contains("also failed"));
    }

    #[test]
    fn test_screenshot_workflow() {
        let mut state = ScreenshotState::new();

        // 开始截图
        state.start();
        assert!(state.active);
        assert!(!state.committed);

        // 开始拖动
        state.begin_drag(100.0, 100.0);
        assert!(state.dragging);

        // 更新位置
        state.update_drag(200.0, 200.0);
        assert_eq!(state.end, (200.0, 200.0));

        // 完成选择
        state.commit();
        assert!(!state.dragging);
        assert!(state.committed);

        // 获取选择区域
        let rect = state.get_selection_rect().unwrap();
        assert_eq!(rect.x, 100);
        assert_eq!(rect.y, 100);
        assert_eq!(rect.w, 100);
        assert_eq!(rect.h, 100);
    }

    #[test]
    fn test_cancel() {
        let mut state = ScreenshotState::new();
        state.start();
        state.begin_drag(10.0, 10.0);

        state.cancel();
        assert!(!state.active);
        assert!(!state.dragging);
    }

    #[test]
    fn test_empty_selection() {
        let mut state = ScreenshotState::new();
        state.start();
        state.begin_drag(100.0, 100.0);
        state.update_drag(100.0, 100.0); // 同一点
        state.commit();

        // 零尺寸选择应该返回 None
        assert!(state.get_selection_rect().is_none());
    }

    #[test]
    fn selected_screenshot_stays_neutral_until_a_tool_is_chosen() {
        let mut state = ScreenshotState::new();
        state.start();
        state.select_rect(Rect::new(100, 100, 200, 150));
        assert_eq!(state.tool, ScreenshotTool::Select);
        state.begin_annotation(150.0, 150.0);
        state.update_annotation(170.0, 170.0);
        state.commit_annotation();
        assert!(!state.drawing_annotation);
        assert!(state.annotations.is_empty());
        state.set_tool(ScreenshotTool::Pencil);
        state.begin_annotation(150.0, 150.0);
        state.update_annotation(170.0, 170.0);
        state.commit_annotation();
        assert_eq!(state.annotations.len(), 1);
    }

    #[test]
    fn test_annotation_workflow() {
        let mut state = ScreenshotState::new();
        state.start();
        state.set_tool(ScreenshotTool::Arrow);
        state.set_palette_color(3);
        state.increase_line_width();

        state.begin_annotation(10.0, 20.0);
        state.update_annotation(110.0, 80.0);
        state.commit_annotation();

        assert_eq!(state.annotations.len(), 1);
        match &state.annotations[0] {
            ScreenshotAnnotation::Arrow {
                from,
                to,
                color,
                width,
            } => {
                assert_eq!(*from, (10.0, 20.0));
                assert_eq!(*to, (110.0, 80.0));
                assert_eq!(*color, [80, 170, 255, 255]);
                assert_eq!(*width, 5);
            }
            other => panic!("expected arrow annotation, got {other:?}"),
        }

        state.undo_annotation();
        assert!(state.annotations.is_empty());
    }

    #[test]
    fn test_freehand_requires_multiple_points() {
        let mut state = ScreenshotState::new();
        state.start();
        state.set_tool(ScreenshotTool::Pencil);
        state.begin_annotation(10.0, 20.0);
        state.commit_annotation();
        assert!(state.annotations.is_empty());

        state.begin_annotation(10.0, 20.0);
        state.update_annotation(12.0, 24.0);
        state.commit_annotation();
        assert_eq!(state.annotations.len(), 1);
    }

    #[test]
    fn test_move_committed_selection() {
        let mut state = ScreenshotState::new();
        state.start();
        state.begin_drag(100.0, 120.0);
        state.update_drag(240.0, 260.0);
        state.commit();

        state.move_selection(5.0, -10.0);

        let rect = state.get_selection_rect().unwrap();
        assert_eq!(rect.x, 105);
        assert_eq!(rect.y, 110);
        assert_eq!(rect.w, 140);
        assert_eq!(rect.h, 140);
    }

    #[test]
    fn moving_selection_keeps_annotations_attached() {
        let mut state = ScreenshotState::new();
        state.start();
        state.select_rect(Rect::new(70, 20, 20, 30));
        state.set_tool(ScreenshotTool::Arrow);
        state.begin_annotation(72.0, 24.0);
        state.update_annotation(86.0, 42.0);
        state.commit_annotation();

        state.move_selection_within(50.0, 0.0, Rect::new(0, 0, 100, 100));

        assert_eq!(state.get_selection_rect(), Some(Rect::new(80, 20, 20, 30)));
        match &state.annotations[0] {
            ScreenshotAnnotation::Arrow { from, to, .. } => {
                assert_eq!(*from, (82.0, 24.0));
                assert_eq!(*to, (96.0, 42.0));
            }
            other => panic!("expected arrow annotation, got {other:?}"),
        }
    }

    #[test]
    fn moving_selection_keeps_redo_annotations_attached() {
        let mut state = ScreenshotState::new();
        state.start();
        state.select_rect(Rect::new(70, 20, 20, 30));
        state.set_tool(ScreenshotTool::Arrow);
        state.begin_annotation(72.0, 24.0);
        state.update_annotation(86.0, 42.0);
        state.commit_annotation();
        state.undo_annotation();

        // Only ten of the requested fifty pixels fit. Redo must follow the
        // actual crop movement, including repeated nudges against its edge.
        state.move_selection_within(50.0, 0.0, Rect::new(0, 0, 100, 100));
        state.move_selection_within(50.0, 0.0, Rect::new(0, 0, 100, 100));
        assert!(state.annotations.is_empty());
        assert!(state.can_redo());
        state.redo_annotation();

        assert_eq!(state.get_selection_rect(), Some(Rect::new(80, 20, 20, 30)));
        match &state.annotations[0] {
            ScreenshotAnnotation::Arrow { from, to, .. } => {
                assert_eq!(*from, (82.0, 24.0));
                assert_eq!(*to, (96.0, 42.0));
            }
            other => panic!("expected arrow annotation, got {other:?}"),
        }

        // Undoing again must retain the already moved geometry, so another
        // crop move does not restore the original desktop-space endpoints.
        state.undo_annotation();
        state.move_selection(-5.0, -3.0);
        state.redo_annotation();
        match &state.annotations[0] {
            ScreenshotAnnotation::Arrow { from, to, .. } => {
                assert_eq!(*from, (77.0, 21.0));
                assert_eq!(*to, (91.0, 39.0));
            }
            other => panic!("expected arrow annotation, got {other:?}"),
        }
    }

    /// Set up an editor with a committed selection — the state every toolbar
    /// test starts from, since the strip only exists once there is something
    /// to edit.
    fn editing(w: i32, h: i32) -> ScreenshotState {
        let mut state = ScreenshotState::new();
        state.start();
        state.select_rect(Rect::new(100, 100, w, h));
        state
    }

    #[test]
    fn undo_and_redo_walk_the_same_marks_in_both_directions() {
        let mut state = editing(300, 200);
        for tool in [ScreenshotTool::Line, ScreenshotTool::Arrow] {
            state.set_tool(tool);
            state.begin_annotation(110.0, 110.0);
            state.update_annotation(200.0, 180.0);
            state.commit_annotation();
        }
        assert_eq!(state.annotations.len(), 2);
        assert!(state.can_undo() && !state.can_redo());

        state.undo_annotation();
        state.undo_annotation();
        assert!(state.annotations.is_empty());
        assert!(!state.can_undo() && state.can_redo());

        state.redo_annotation();
        state.redo_annotation();
        assert_eq!(state.annotations.len(), 2);
        assert!(!state.can_redo());
    }

    /// The usual editor contract: branching off an undone history throws the
    /// forward history away rather than leaving a redo that would reappear
    /// out of order.
    #[test]
    fn drawing_after_an_undo_drops_the_redo_history() {
        let mut state = editing(300, 200);
        state.set_tool(ScreenshotTool::Line);
        state.begin_annotation(110.0, 110.0);
        state.update_annotation(200.0, 180.0);
        state.commit_annotation();
        state.undo_annotation();
        assert!(state.can_redo());

        state.begin_annotation(120.0, 120.0);
        state.update_annotation(210.0, 190.0);
        state.commit_annotation();
        assert!(!state.can_redo());
        assert_eq!(state.annotations.len(), 1);
    }

    #[test]
    fn counters_number_themselves_and_give_the_number_back_on_undo() {
        let mut state = editing(300, 200);
        state.set_tool(ScreenshotTool::Counter);
        for expected in 1..=3u32 {
            state.begin_annotation(110.0 + expected as f32 * 10.0, 120.0);
            match state.annotations.last().expect("counter placed") {
                ScreenshotAnnotation::Counter { number, .. } => assert_eq!(*number, expected),
                other => panic!("expected a counter, got {other:?}"),
            }
        }
        assert_eq!(state.counter_next, 4);

        state.undo_annotation();
        assert_eq!(state.counter_next, 3, "an undone number must be reusable");
        state.redo_annotation();
        assert_eq!(state.counter_next, 4);
    }

    /// A click-placed tool has no drag, so it must land its mark on press —
    /// waiting for a motion would lose every careful click.
    #[test]
    fn a_click_placed_tool_needs_no_drag() {
        let mut state = editing(300, 200);
        state.set_tool(ScreenshotTool::Counter);
        state.begin_annotation(150.0, 150.0);
        assert_eq!(state.annotations.len(), 1);
        assert!(!state.drawing_annotation, "no drag is in flight");
    }

    #[test]
    fn typing_a_label_commits_it_and_an_empty_one_leaves_nothing_behind() {
        let mut state = editing(300, 200);
        state.set_tool(ScreenshotTool::Text);

        state.begin_annotation(140.0, 160.0);
        assert!(state.is_typing());
        for ch in "hi!".chars() {
            state.text_input(ch);
        }
        state.text_backspace();
        assert!(state.text_draft_preview().is_some());
        state.commit_text_draft();
        assert!(!state.is_typing());
        match state.annotations.last().expect("label committed") {
            ScreenshotAnnotation::Text { at, text, .. } => {
                assert_eq!(*at, (140.0, 160.0));
                assert_eq!(text, "hi");
            }
            other => panic!("expected text, got {other:?}"),
        }

        // A stray click with the text tool must not leave an empty label.
        state.begin_annotation(200.0, 160.0);
        state.commit_text_draft();
        assert_eq!(state.annotations.len(), 1);
    }

    /// Undo reaches the open draft before it reaches the canvas — the draft is
    /// the newest thing on screen, so anything else would feel like a skip.
    #[test]
    fn undo_cancels_an_open_label_before_touching_committed_marks() {
        let mut state = editing(300, 200);
        state.set_tool(ScreenshotTool::Text);
        state.begin_annotation(140.0, 160.0);
        state.text_input('a');
        state.commit_text_draft();

        state.begin_annotation(180.0, 160.0);
        state.text_input('b');
        assert!(state.is_typing());

        state.undo_annotation();
        assert!(!state.is_typing());
        assert_eq!(state.annotations.len(), 1, "the committed label survives");

        state.undo_annotation();
        assert!(state.annotations.is_empty());
    }

    #[test]
    fn a_marker_stroke_is_translucent_and_much_fatter_than_the_pen() {
        let mut state = editing(300, 200);
        state.set_tool(ScreenshotTool::Marker);
        assert_eq!(state.stroke_width(), state.line_width * MARKER_WIDTH_FACTOR);

        state.begin_annotation(110.0, 110.0);
        state.update_annotation(150.0, 140.0);
        state.commit_annotation();
        match state.annotations.last().expect("marker stroke") {
            ScreenshotAnnotation::Marker { color, width, .. } => {
                assert_eq!(color[3], MARKER_ALPHA);
                assert_eq!(*width, state.line_width * MARKER_WIDTH_FACTOR);
            }
            other => panic!("expected a marker, got {other:?}"),
        }

        state.set_tool(ScreenshotTool::Pencil);
        assert_eq!(state.stroke_width(), state.line_width);
    }

    #[test]
    fn annotation_tools_advertise_distinct_cursors() {
        use crate::backend::common_define::StdCursorKind;

        assert_eq!(ScreenshotTool::Text.cursor(), StdCursorKind::XTerm);
        assert_eq!(ScreenshotTool::Select.cursor(), StdCursorKind::LeftPtr);
        assert_eq!(ScreenshotTool::Pencil.cursor(), StdCursorKind::Crosshair);
        assert_eq!(ScreenshotTool::Arrow.cursor(), StdCursorKind::Crosshair);
    }

    #[test]
    fn the_toolbar_offers_every_tool_and_marks_the_current_one() {
        let mut state = editing(640, 480);
        state.set_tool(ScreenshotTool::Arrow);
        let entries = state.toolbar_entries();

        for tool in ScreenshotTool::PALETTE {
            let found = entries
                .iter()
                .find(|entry| entry.command == Some(ToolbarCommand::SelectTool(tool)))
                .unwrap_or_else(|| panic!("{tool:?} has no button"));
            assert_eq!(
                found.button.active,
                tool == ScreenshotTool::Arrow,
                "{tool:?} selected state"
            );
        }

        // Every ending is reachable without a keyboard.
        for command in [
            ToolbarCommand::Undo,
            ToolbarCommand::Redo,
            ToolbarCommand::Copy,
            ToolbarCommand::Save,
            ToolbarCommand::Cancel,
            ToolbarCommand::NextColor,
            ToolbarCommand::Thinner,
            ToolbarCommand::Thicker,
        ] {
            assert!(
                entries.iter().any(|entry| entry.command == Some(command)),
                "{command:?} has no button"
            );
        }
    }

    #[test]
    fn the_size_readout_returns_to_crop_mode_without_an_extra_cell() {
        let state = editing(640, 480);
        let entries = state.toolbar_entries();
        let label = entries
            .iter()
            .find(|entry| matches!(entry.button.face, ButtonFace::Label(_)))
            .expect("a size readout");
        match &label.button.face {
            ButtonFace::Label(text) => assert_eq!(text, "640×480"),
            other => panic!("expected a label, got {other:?}"),
        }
        assert_eq!(
            label.command,
            Some(ToolbarCommand::SelectTool(ScreenshotTool::Select))
        );
        assert!(label.button.enabled && label.button.active);
    }

    #[test]
    fn controls_with_nothing_to_do_are_disabled_rather_than_missing() {
        let mut state = editing(300, 200);
        let disabled = |state: &ScreenshotState, command| {
            state
                .toolbar_entries()
                .into_iter()
                .find(|entry| entry.command == Some(command))
                .map(|entry| !entry.button.enabled)
                .expect("button exists")
        };

        assert!(
            disabled(&state, ToolbarCommand::Undo),
            "nothing to undo yet"
        );
        assert!(
            disabled(&state, ToolbarCommand::Redo),
            "nothing to redo yet"
        );
        assert!(!disabled(&state, ToolbarCommand::Thinner));
        assert!(!disabled(&state, ToolbarCommand::Thicker));

        while state.line_width > MIN_LINE_WIDTH {
            state.decrease_line_width();
        }
        assert!(disabled(&state, ToolbarCommand::Thinner), "at the floor");
        while state.line_width < MAX_LINE_WIDTH {
            state.increase_line_width();
        }
        assert!(disabled(&state, ToolbarCommand::Thicker), "at the ceiling");

        state.set_tool(ScreenshotTool::Line);
        state.begin_annotation(110.0, 110.0);
        state.update_annotation(200.0, 180.0);
        state.commit_annotation();
        assert!(!disabled(&state, ToolbarCommand::Undo));

        // …and the row keeps the same number of cells throughout, so it never
        // reflows under the pointer mid-edit.
        let count = state.toolbar_entries().len();
        state.undo_annotation();
        assert_eq!(state.toolbar_entries().len(), count);
    }

    #[test]
    fn the_swatch_walks_the_palette_and_carries_the_current_ink() {
        let mut state = editing(300, 200);
        assert_eq!(state.color, PALETTE[0]);
        state.next_palette_color();
        assert_eq!(state.color, PALETTE[1]);

        let swatch = state
            .toolbar_entries()
            .into_iter()
            .find(|entry| entry.command == Some(ToolbarCommand::NextColor))
            .expect("a swatch");
        assert_eq!(swatch.button.tint, Some(PALETTE[1]));

        for _ in 0..PALETTE.len() {
            state.next_palette_color();
        }
        assert_eq!(state.color, PALETTE[1], "the ring closes");
    }

    #[test]
    fn line_width_stays_inside_its_bounds() {
        let mut state = editing(300, 200);
        for _ in 0..100 {
            state.increase_line_width();
        }
        assert_eq!(state.line_width, MAX_LINE_WIDTH);
        for _ in 0..100 {
            state.decrease_line_width();
        }
        assert_eq!(state.line_width, MIN_LINE_WIDTH);
    }

    /// Every derived metric has to move with the width control, or the one
    /// slider only reaches half the tools.
    #[test]
    fn the_width_control_scales_the_click_placed_tools_too() {
        let mut state = editing(300, 200);
        let (radius, size, block) = (
            state.counter_radius(),
            state.text_size(),
            state.pixelate_block(),
        );
        for _ in 0..8 {
            state.increase_line_width();
        }
        assert!(state.counter_radius() > radius);
        assert!(state.text_size() > size);
        assert!(state.pixelate_block() > block);
    }

    #[test]
    fn redrawing_the_selection_clears_the_editor() {
        let mut state = editing(300, 200);
        state.set_tool(ScreenshotTool::Counter);
        state.begin_annotation(150.0, 150.0);
        state.hovered_button = Some(2);
        assert!(!state.annotations.is_empty());

        state.reset_selection();
        assert!(state.annotations.is_empty());
        assert!(state.undone.is_empty());
        assert!(state.toolbar.is_none());
        assert_eq!(state.hovered_button, None);
        assert_eq!(state.counter_next, 1);
        assert!(!state.is_typing());
    }

    /// Moving a committed selection has always carried its marks with it; the
    /// click-placed ones must not be the exception.
    #[test]
    fn moving_the_selection_carries_labels_and_counters_along() {
        let mut state = editing(60, 60);
        state.set_tool(ScreenshotTool::Counter);
        state.begin_annotation(120.0, 130.0);
        state.set_tool(ScreenshotTool::Text);
        state.begin_annotation(140.0, 150.0);
        state.text_input('x');
        state.commit_text_draft();

        state.move_selection(10.0, -5.0);
        match &state.annotations[0] {
            ScreenshotAnnotation::Counter { at, .. } => assert_eq!(*at, (130.0, 125.0)),
            other => panic!("expected a counter, got {other:?}"),
        }
        match &state.annotations[1] {
            ScreenshotAnnotation::Text { at, .. } => assert_eq!(*at, (150.0, 145.0)),
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn fractional_selection_rounds_outward() {
        let mut state = ScreenshotState::new();
        state.start();
        state.begin_drag(10.8, 12.2);
        state.update_drag(20.2, 30.7);
        state.commit();

        assert_eq!(state.get_selection_rect(), Some(Rect::new(10, 12, 11, 19)));
    }

    fn full_source_blend_reference(
        image: &mut RgbaImage,
        pixels: &[u8],
        w: u32,
        h: u32,
        ox: i32,
        oy: i32,
    ) {
        if w == 0 || h == 0 || pixels.len() < (w * h * 4) as usize {
            return;
        }
        for y in 0..h {
            let ty = oy + y as i32;
            if ty < 0 || ty as u32 >= image.height() {
                continue;
            }
            for x in 0..w {
                let tx = ox + x as i32;
                if tx < 0 || tx as u32 >= image.width() {
                    continue;
                }
                let offset = ((y * w + x) * 4) as usize;
                let alpha = f32::from(pixels[offset + 3]) / 255.0;
                if alpha <= 0.0 {
                    continue;
                }
                let pixel = image.get_pixel_mut(tx as u32, ty as u32);
                for c in 0..3 {
                    pixel[c] = (f32::from(pixel[c]) * (1.0 - alpha)
                        + f32::from(pixels[offset + c]) * alpha)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                }
            }
        }
    }

    #[test]
    fn clipped_rgba_blend_matches_full_source_scan() {
        for (w, h) in [(0, 0), (0, 3), (3, 0), (1, 1), (3, 5), (9, 7)] {
            for target in [(0, 0), (1, 1), (7, 5), (13, 9)] {
                for (ox, oy) in [
                    (-20, -20),
                    (-8, -2),
                    (-1, -1),
                    (0, 0),
                    (1, 2),
                    (6, 4),
                    (12, 8),
                    (20, 20),
                ] {
                    for alpha in [0, 1, 96, 255] {
                        let pixels: Vec<u8> =
                            (0..w * h).flat_map(|i| [i as u8, 173, 91, alpha]).collect();
                        let mut actual = RgbaImage::from_fn(target.0, target.1, |x, y| {
                            Rgba([31, x as u8 * 7, y as u8 * 11, (x + y) as u8])
                        });
                        let mut expected = actual.clone();
                        full_source_blend_reference(&mut expected, &pixels, w, h, ox, oy);
                        Jwm::blend_rgba(&mut actual, &pixels, w, h, ox, oy);
                        assert_eq!(
                            actual, expected,
                            "source={w}x{h} target={target:?} offset=({ox},{oy}) alpha={alpha}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn clipped_rgba_blend_rejects_short_input_and_preserves_trailing_bytes() {
        let original = RgbaImage::from_pixel(5, 5, Rgba([21, 52, 97, 43]));
        for len in [0, 1, 15, 35] {
            let mut actual = original.clone();
            Jwm::blend_rgba(&mut actual, &vec![255; len], 3, 3, -1, -1);
            assert_eq!(actual, original);
        }
        let mut pixels = vec![255; 36];
        let mut expected = original.clone();
        Jwm::blend_rgba(&mut expected, &pixels, 3, 3, -1, -1);
        pixels.extend_from_slice(&[2, 7, 13, 19, 23]);
        let mut actual = original.clone();
        Jwm::blend_rgba(&mut actual, &pixels, 3, 3, -1, -1);
        assert_eq!(actual, expected);
        assert_eq!(actual.get_pixel(0, 0)[3], 43);
        for (w, h) in [(u32::MAX, u32::MAX), (u32::MAX, 1), (1, u32::MAX)] {
            let mut actual = original.clone();
            Jwm::blend_rgba(&mut actual, &[], w, h, i32::MIN, i32::MAX);
            assert_eq!(actual, original);
        }
    }

    #[test]
    fn rgba_blend_intersection_handles_extreme_origins_and_single_pixels() {
        assert_eq!(
            Jwm::rgba_blend_bounds((5, 5), (3, 3), (-2, -2)),
            Some((2, 2, 3, 3))
        );
        assert_eq!(
            Jwm::rgba_blend_bounds((5, 5), (3, 3), (4, 4)),
            Some((0, 0, 1, 1))
        );
        for origin in [(i32::MIN, 0), (i32::MAX, 0), (0, i32::MIN), (0, i32::MAX)] {
            assert!(Jwm::rgba_blend_bounds((5, 5), (3, 3), origin).is_none());
            let mut actual = RgbaImage::from_pixel(5, 5, Rgba([2, 3, 4, 5]));
            let expected = actual.clone();
            Jwm::blend_rgba(&mut actual, &[255; 36], 3, 3, origin.0, origin.1);
            assert_eq!(actual, expected);
        }
        // Bounds only: no impossible multi-gigabyte source allocation.
        assert_eq!(
            Jwm::rgba_blend_bounds((10, 10), (u32::MAX, 10), (i32::MIN, 0)),
            Some((2_147_483_648, 0, 2_147_483_658, 10))
        );
    }

    #[test]
    fn mostly_clipped_label_scans_only_its_visible_columns() {
        let (w, h) = (16_384, 32);
        let bounds = Jwm::rgba_blend_bounds((80, 32), (w, h), (-16_304, 0)).unwrap();
        assert_eq!(bounds, (16_304, 0, 16_384, 32));
        assert_eq!(
            u64::from(bounds.2 - bounds.0) * u64::from(bounds.3 - bounds.1),
            2560
        );
        assert_eq!(u64::from(w) * u64::from(h), 524_288);
        let pixels: Vec<u8> = (0..w * h)
            .flat_map(|i| [(i % 251) as u8, 61, 109, (i % 256) as u8])
            .collect();
        let mut actual = RgbaImage::from_pixel(80, 32, Rgba([11, 27, 93, 255]));
        let mut expected = actual.clone();
        full_source_blend_reference(&mut expected, &pixels, w, h, -16_304, 0);
        Jwm::blend_rgba(&mut actual, &pixels, w, h, -16_304, 0);
        assert_eq!(actual, expected);
    }

    fn full_frame_marker_reference(
        image: &mut RgbaImage,
        origin: (i32, i32),
        points: &[(f32, f32)],
        color: [u8; 4],
        width: u32,
    ) {
        if points.len() < 2 {
            return;
        }
        let (w, h) = (image.width(), image.height());
        let mut mask = vec![false; w as usize * h as usize];
        for pair in points.windows(2) {
            Jwm::trace_line(origin, pair[0], pair[1], width, |x, y| {
                if x >= 0 && y >= 0 && (x as u32) < w && (y as u32) < h {
                    mask[y as usize * w as usize + x as usize] = true;
                }
            });
        }
        let alpha = f32::from(color[3]) / 255.0;
        for y in 0..h {
            for x in 0..w {
                if mask[y as usize * w as usize + x as usize] {
                    let pixel = image.get_pixel_mut(x, y);
                    for c in 0..3 {
                        pixel[c] = (f32::from(pixel[c]) * (1.0 - alpha)
                            + f32::from(color[c]) * alpha)
                            .round()
                            .clamp(0.0, 255.0) as u8;
                    }
                }
            }
        }
    }

    #[test]
    fn cropped_marker_mask_matches_full_frame_pixels() {
        let strokes = [
            vec![(2.0, 3.0), (12.0, 3.0)],
            vec![(12.0, 3.0), (2.0, 3.0)],
            vec![(5.0, 5.0), (5.0, 5.0)],
            vec![(-8.0, 6.0), (28.0, 6.0)],
            vec![(-10.0, -10.0), (-5.0, -5.0)],
            vec![(-0.5, 0.5), (14.5, 8.5)],
            vec![(1.0, 1.0), (15.0, 11.0), (1.0, 11.0), (15.0, 1.0)],
            vec![(1.0, 4.0), (15.0, 4.0), (1.0, 4.0), (15.0, 4.0)],
        ];
        for origin in [(0, 0), (-20, 7), (19, -12)] {
            for width in [0, 1, 2, 3, 8, 17] {
                for alpha in [0, 1, 96, 255] {
                    for points in &strokes {
                        let global: Vec<_> = points
                            .iter()
                            .map(|&(x, y)| (x + origin.0 as f32, y + origin.1 as f32))
                            .collect();
                        let mut actual = RgbaImage::from_fn(17, 13, |x, y| {
                            Rgba([x as u8 * 7, y as u8 * 11, 173, (x + y) as u8 * 5])
                        });
                        let mut expected = actual.clone();
                        let color = [233, 71, 18, alpha];
                        full_frame_marker_reference(&mut expected, origin, &global, color, width);
                        Jwm::draw_translucent_polyline(&mut actual, origin, &global, color, width);
                        assert_eq!(
                            actual, expected,
                            "origin={origin:?} width={width} alpha={alpha} points={points:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn cropped_marker_mask_matches_seeded_random_polylines() {
        let mut seed = 0x91d8_7443_u64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 32) as u32
        };
        for _ in 0..256 {
            let w = next() % 24 + 1;
            let h = next() % 24 + 1;
            let origin = ((next() % 41) as i32 - 20, (next() % 41) as i32 - 20);
            let count = next() % 6;
            let points: Vec<_> = (0..count)
                .map(|_| {
                    (
                        ((next() % 61) as i32 - 20 + origin.0) as f32 + 0.25,
                        ((next() % 61) as i32 - 20 + origin.1) as f32 - 0.25,
                    )
                })
                .collect();
            let width = next() % 12;
            let color = [next() as u8, next() as u8, next() as u8, next() as u8];
            let mut actual = RgbaImage::from_fn(w, h, |x, y| Rgba([x as u8, y as u8, 97, 255]));
            let mut expected = actual.clone();
            full_frame_marker_reference(&mut expected, origin, &points, color, width);
            Jwm::draw_translucent_polyline(&mut actual, origin, &points, color, width);
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn marker_mask_bounds_are_clipped_and_small_on_an_8k_capture() {
        let bounds =
            Jwm::marker_mask_bounds((7680, 4320), (0, 0), &[(100.0, 100.0), (200.0, 120.0)], 16)
                .unwrap();
        assert_eq!(bounds, (92, 92, 209, 129));
        let mask_pixels = u64::from(bounds.2 - bounds.0) * u64::from(bounds.3 - bounds.1);
        assert_eq!(mask_pixels, 4329);
        assert_eq!(7680_u64 * 4320, 33_177_600);
        assert!(Jwm::marker_mask_bounds((0, 10), (0, 0), &[(0.0, 0.0)], 16).is_none());
        assert!(Jwm::marker_mask_bounds((10, 0), (0, 0), &[(0.0, 0.0)], 16).is_none());
        assert!(Jwm::marker_mask_bounds((10, 10), (0, 0), &[], 16).is_none());
        // Wide bound arithmetic only: these do not claim that trace_line
        // supports extreme coordinate deltas or impractically huge brushes.
        assert!(
            Jwm::marker_mask_bounds(
                (10, 10),
                (i32::MIN, i32::MIN),
                &[(i32::MAX as f32, i32::MAX as f32)],
                16
            )
            .is_none()
        );
        assert_eq!(
            Jwm::marker_mask_bounds(
                (10, 10),
                (i32::MIN, i32::MIN),
                &[(i32::MIN as f32, i32::MIN as f32)],
                1
            ),
            Some((0, 0, 1, 1))
        );
        assert_eq!(
            Jwm::marker_mask_bounds((10, 10), (0, 0), &[(-100.0, -100.0), (100.0, 100.0)], 2),
            Some((0, 0, 10, 10))
        );
    }

    #[test]
    fn cropped_marker_self_overlap_blends_once_and_keeps_destination_alpha() {
        let mut single = RgbaImage::from_pixel(20, 12, Rgba([20, 80, 160, 71]));
        let mut retraced = single.clone();
        Jwm::draw_translucent_polyline(
            &mut single,
            (0, 0),
            &[(2.0, 6.0), (17.0, 6.0)],
            [240, 30, 10, 96],
            4,
        );
        Jwm::draw_translucent_polyline(
            &mut retraced,
            (0, 0),
            &[(2.0, 6.0), (17.0, 6.0), (2.0, 6.0), (17.0, 6.0)],
            [240, 30, 10, 96],
            4,
        );
        assert_eq!(single, retraced);
        assert_eq!(single.get_pixel(8, 6)[3], 71);
        let mut empty = RgbaImage::new(0, 0);
        Jwm::draw_translucent_polyline(
            &mut empty,
            (0, 0),
            &[(0.0, 0.0), (1.0, 1.0)],
            [240, 30, 10, 96],
            4,
        );
    }

    #[test]
    fn streamed_annotation_lines_match_buffered_pixels() {
        let segments = [
            ((-8.0, 8.0), (24.0, 8.0)),
            ((8.0, -8.0), (8.0, 24.0)),
            ((-8.0, -8.0), (24.0, 24.0)),
            ((24.0, -8.0), (-8.0, 24.0)),
            ((2.25, 3.75), (13.75, 9.25)),
            ((7.0, 7.0), (7.0, 7.0)),
            ((-40.0, -40.0), (-30.0, -30.0)),
        ];
        for origin in [(0, 0), (-1920, -1080), (3840, 2160)] {
            for (from, to) in segments {
                let global = |p: (f32, f32)| (p.0 + origin.0 as f32, p.1 + origin.1 as f32);
                for (from, to) in [(global(from), global(to)), (global(to), global(from))] {
                    for width in [0, 1, 2, 3, MAX_LINE_WIDTH, MAX_LINE_WIDTH * 4] {
                        for alpha in [0, 127, 255] {
                            let color = [200, 80, 40, alpha];
                            let mut expected = RgbaImage::from_pixel(16, 16, Rgba([7, 9, 11, 81]));
                            let mut actual = expected.clone();
                            // The former implementation deferred these exact
                            // overwrite operations; it never alpha-blended them.
                            let mut writes = Vec::new();
                            Jwm::trace_line(origin, from, to, width, |x, y| {
                                if (0..16).contains(&x) && (0..16).contains(&y) {
                                    writes.push((x as u32, y as u32));
                                }
                            });
                            for (x, y) in writes {
                                expected.put_pixel(x, y, Rgba(color));
                            }
                            Jwm::draw_line(&mut actual, origin, from, to, color, width);
                            assert_eq!(actual, expected);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn wide_annotation_strokes_keep_the_same_clipped_coverage() {
        let mut image = RgbaImage::new(7680, 32);
        let color = [200, 80, 40, 127];
        Jwm::draw_line(
            &mut image,
            (-3840, 0),
            (-3840.0, 16.0),
            (3839.0, 16.0),
            color,
            MAX_LINE_WIDTH,
        );
        for (x, y, pixel) in image.enumerate_pixels() {
            let expected = if (4..=28).contains(&y) {
                Rgba(color)
            } else {
                Rgba([0; 4])
            };
            assert_eq!(*pixel, expected, "pixel {x},{y}");
        }
    }

    #[test]
    fn annotation_lines_accept_empty_images() {
        for (w, h) in [(0, 0), (0, 16), (16, 0)] {
            let mut image = RgbaImage::new(w, h);
            Jwm::draw_line(&mut image, (0, 0), (-2.0, -2.0), (18.0, 18.0), [255; 4], 24);
            assert!(image.as_raw().is_empty());
        }
    }

    #[test]
    fn fallback_annotations_use_the_full_image_origin() {
        use crate::jwm::features::capture_plan::CaptureExecution;

        let color = [200, 80, 40, 255];
        let annotation = ScreenshotAnnotation::FilledRectangle {
            from: (20.0, 15.0),
            to: (24.0, 19.0),
            color,
        };
        for (execution, size, expected) in [
            (CaptureExecution::CapturedRegion, (40, 30), (10, 5)),
            (CaptureExecution::CapturedFullFallback, (80, 60), (20, 15)),
        ] {
            let origin = execution.annotation_origin((10, 10)).unwrap();
            let mut image = RgbaImage::new(size.0, size.1);
            Jwm::draw_annotation(&mut image, origin, &annotation);
            for (x, y, pixel) in image.enumerate_pixels() {
                let inside = (expected.0..expected.0 + 4).contains(&x)
                    && (expected.1..expected.1 + 4).contains(&y);
                assert_eq!(*pixel, if inside { Rgba(color) } else { Rgba([0; 4]) });
            }
        }
    }

    #[test]
    fn toolbar_hint_priority_is_text_then_enabled_hover_then_editor() {
        use crate::backend::compositor_common::capture_hint::screenshot_editor_hint_label;

        let mut state = editing(300, 200);
        let entries = state.toolbar_entries();
        let index = |command| {
            entries
                .iter()
                .position(|entry| entry.command == Some(command))
                .unwrap()
        };
        let pencil = index(ToolbarCommand::SelectTool(ScreenshotTool::Pencil));
        let undo = index(ToolbarCommand::Undo);
        let crop = ToolbarCommand::SelectTool(ScreenshotTool::Select);
        let readout = index(crop);
        for typing in [false, true] {
            if typing {
                state.set_tool(ScreenshotTool::Text);
                state.begin_annotation(110.0, 110.0);
                state.text_input('x');
            }
            for (hovered, hint) in [
                (None, screenshot_editor_hint_label(false)),
                (
                    Some(pencil),
                    ToolbarCommand::SelectTool(ScreenshotTool::Pencil).hint(),
                ),
                (Some(undo), screenshot_editor_hint_label(false)),
                (Some(readout), crop.hint()),
                (Some(usize::MAX), screenshot_editor_hint_label(false)),
            ] {
                state.hovered_button = hovered;
                let expected = if typing {
                    screenshot_editor_hint_label(true)
                } else {
                    hint
                };
                assert_eq!(state.editor_hint_label(), expected);
            }
        }
        state.cancel_text_draft();
        state.hovered_button = None;
        assert_eq!(
            state.editor_hint_label(),
            screenshot_editor_hint_label(false)
        );
    }

    #[test]
    fn toolbar_hints_recheck_current_action_availability() {
        use crate::backend::compositor_common::capture_hint::screenshot_editor_hint_label;

        let mut state = editing(300, 200);
        let index = |state: &ScreenshotState, command| {
            state
                .toolbar_entries()
                .iter()
                .position(|entry| entry.command == Some(command))
                .unwrap()
        };
        let undo = index(&state, ToolbarCommand::Undo);
        let redo = index(&state, ToolbarCommand::Redo);
        state.set_tool(ScreenshotTool::Line);
        state.begin_annotation(110.0, 110.0);
        state.update_annotation(120.0, 120.0);
        state.commit_annotation();
        state.hovered_button = Some(undo);
        assert_eq!(state.editor_hint_label(), ToolbarCommand::Undo.hint());
        state.undo_annotation();
        assert_eq!(
            state.editor_hint_label(),
            screenshot_editor_hint_label(false)
        );
        state.hovered_button = Some(redo);
        assert_eq!(state.editor_hint_label(), ToolbarCommand::Redo.hint());
        state.redo_annotation();
        assert_eq!(
            state.editor_hint_label(),
            screenshot_editor_hint_label(false)
        );
        assert_eq!(index(&state, ToolbarCommand::Undo), undo);
        assert_eq!(index(&state, ToolbarCommand::Redo), redo);
        for (command, width) in [
            (ToolbarCommand::Thinner, MIN_LINE_WIDTH),
            (ToolbarCommand::Thicker, MAX_LINE_WIDTH),
        ] {
            state.line_width = width;
            state.hovered_button = Some(index(&state, command));
            assert_eq!(
                state.editor_hint_label(),
                screenshot_editor_hint_label(false)
            );
        }
    }
}
