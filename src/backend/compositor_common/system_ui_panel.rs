//! Geometry for the modal system-UI card.
//!
//! The launcher, the Shell Hub, the pickers, the calendar and the lock card
//! are all the same surface: a title, an optional search field, a list, and a
//! footer hint. Both compositors used to compute that layout inline, in two
//! ~290-line functions that had to be kept in step by hand — so every change
//! to the panel's look was two edits and a diff review.
//!
//! Everything here is pure arithmetic on the rasterized section sizes, exactly
//! like [`super::layout_strip`] is for the film strip. That is what lets the
//! X11 and Wayland renderers draw the same card, and what makes the layout
//! testable without a GL context.
//!
//! Two rules the arithmetic encodes, which are easy to lose in a draw loop:
//!
//! * the card's width only ever grows while a panel is on screen. The list is
//!   re-measured on every keystroke, so a width that tracked its content would
//!   breathe in and out under the user's typing.
//! * the selection pill's height is the *rasterizer's* line height, recovered
//!   as `(items_h - 2 * TEXT_PAD) / rows`. The list is one texture, so this is
//!   the only handle the renderer has on a row.
//!
//! The wallpaper picker's side preview lives here too — frame, letterbox and
//! hit-test dead zone — because both renderers must place it identically and
//! its arithmetic is exactly as pure as the card's.

pub(crate) mod calendar;
pub(crate) mod hub;
pub(crate) mod notices;
pub(crate) mod scopes;
pub(crate) mod timeline;

/// A rectangle in screen pixels: `[x, y, w, h]`.
pub(crate) type Rect = [f32; 4];

/// Trailing search-field space reserved for the clear control.
pub(crate) const QUERY_CLEAR_SLOT: f32 = 32.0;

/// Keep the clear target inside the field and leave room for query text.
pub(crate) fn query_clear_rect(field: Rect) -> Option<Rect> {
    let [x, y, w, h] = field;
    if !field.iter().all(|v| v.is_finite()) || w < QUERY_CLEAR_SLOT * 2.0 || h <= 0.0 {
        return None;
    }
    let size = QUERY_CLEAR_SLOT.min(h);
    Some([
        x + w - QUERY_CLEAR_SLOT + (QUERY_CLEAR_SLOT - size) * 0.5,
        y + (h - size) * 0.5,
        size,
        size,
    ])
}

/// A rasterized section's `(width, height)` in pixels. `(0.0, 0.0)` means the
/// section is absent.
pub(crate) type Size = (f32, f32);

use crate::backend::api::{
    CalculatorVisual, MeetingAction, PreviewAction, PromptAction, SystemUiButton,
    SystemUiButtonState, SystemUiOverlay,
};
use crate::backend::compositor_common::ui_theme;

/// Padding between the card edge and its contents.
fn pad() -> f32 {
    ui_theme::palette().effective_pad()
}
fn card_pad(w: f32) -> f32 {
    if !(w.is_finite() && w > 0.0) {
        return 0.0;
    }
    pad().min(w * 0.08).max(4.0).min(w * 0.2)
}
/// Vertical breathing room between bands.
fn gap() -> f32 {
    ui_theme::palette().effective_gap()
}
fn stack_gap(panel_h: f32) -> f32 {
    let gap = gap();
    if panel_h.is_finite() && panel_h > 0.0 && panel_h < 12.0 * gap {
        gap.min(panel_h * 0.05).max(4.0)
    } else {
        gap
    }
}
/// Inset of the query text inside its field.
const QUERY_PAD: f32 = 12.0;
fn query_inset(inner_w: f32) -> f32 {
    if !(inner_w.is_finite() && inner_w > 0.0) {
        return 0.0;
    }
    (inner_w * 0.08).clamp(2.0, QUERY_PAD).min(inner_w * 0.2)
}
/// Height the query field carries over its text.
const QUERY_LEAD: f32 = 16.0;
/// Baseline offset of the query text inside its field.
const QUERY_TEXT_LEAD: f32 = 8.0;
/// Corner radius of the query field.
pub(crate) const QUERY_RADIUS: f32 = xbar_core::components::FIELD_RADIUS;
#[must_use]
pub(crate) fn query_radius(field_h: f32) -> f32 {
    if field_h.is_finite() && field_h > 0.0 && field_h < 2.0 * QUERY_RADIUS {
        QUERY_RADIUS.min(field_h * 0.4).max(2.0).min(field_h * 0.5)
    } else {
        QUERY_RADIUS
    }
}
/// Corner radius of the selection pill.
pub(crate) const SELECTION_RADIUS: f32 = xbar_core::components::ROW_RADIUS;
#[must_use]
pub(crate) fn selection_radius(row_h: f32) -> f32 {
    if row_h.is_finite() && row_h > 0.0 && row_h < 2.0 * SELECTION_RADIUS {
        SELECTION_RADIUS.min(row_h * 0.35).max(2.0).min(row_h * 0.5)
    } else {
        SELECTION_RADIUS
    }
}
/// How far the selection pill bleeds into the padding on each side, so the
/// highlight reads as a row of the card rather than a box around the text.
const SELECTION_BLEED: f32 = 8.0;
/// Padding the text rasterizer adds around every texture
/// (`compositor_font::TEXT_PAD`), which has to come back out of the item block
/// before it can be divided into rows.
pub(crate) const TEXT_PAD: f32 = 2.0;
/// Reserve the same space for the card bands when paging and rasterizing.
/// The available height includes the list's non-selectable status row.
pub(crate) struct ListBands {
    pub(crate) title: bool,
    pub(crate) query: bool,
    pub(crate) preview_actions: bool,
    pub(crate) hint: bool,
}

/// Size the guide once in logical pixels, including the split into two
/// lines on a narrow display. Paging and pointer scroll use this pitch too.
pub(crate) struct ShortcutLayout {
    pub(crate) width: f32,
    pub(crate) pitch: f32,
    pub(crate) stacked: bool,
    pub(crate) capacity: usize,
}

impl ShortcutLayout {
    pub(crate) fn new([w, h]: [f32; 2], size: f32) -> Self {
        let bands = ListBands {
            title: true,
            query: true,
            preview_actions: false,
            hint: true,
        };
        let ui = ui_theme::palette();
        let available = bands.available_height(h, size, ui);
        let width =
            (max_content_width(w) as f32).min((size * 36. / WIDTH_STEP).ceil() * WIDTH_STEP);
        let stacked = width < size * 27.;
        let row = ui.semantic_tokens().list_row_height(size, f32::MAX, 1);
        let pitch = if stacked { row + size.ceil() + 6. } else { row };
        let capacity = ((available / pitch.max(1.)).floor() as usize).clamp(1, 28);
        Self {
            width,
            pitch,
            stacked,
            capacity,
        }
    }
}

impl ListBands {
    pub(crate) fn available_height(&self, height: f32, size: f32, ui: &ui_theme::UiPalette) -> f32 {
        // Keep the header and Dock clear on a desktop. Short outputs can
        // give back part of this space before squeezing the row targets.
        let clearance = xbar_core::edge_shell::VERTICAL_CLEARANCE as f32;
        let edges = (height * 0.2).clamp(clearance * 0.5, clearance);
        let mut reserved = edges + 2.0 * ui.effective_pad() + ui.effective_gap() + 2.0 * TEXT_PAD;
        if self.title {
            reserved += (size * 1.25).ceil() + 2.0 * TEXT_PAD;
        }
        if self.query {
            reserved += ui.effective_gap() + (size * 1.5).ceil() + QUERY_LEAD;
        }
        if self.preview_actions {
            reserved += ui.effective_gap() + size.ceil() + 18.0;
        } else if self.hint {
            reserved += ui.effective_gap() + size.ceil() + 2.0 * TEXT_PAD;
        }
        (height - reserved).max(0.0)
    }

    pub(crate) fn wallpaper_capacity(height: f32, size: f32) -> usize {
        Self::search_capacity(height, size, 1.)
    }

    /// Keep normal row targets even when shortening a result list. A
    /// custom face may require more leading than the density token allows.
    pub(crate) fn search_capacity(height: f32, size: f32, natural: f32) -> usize {
        let bands = Self {
            title: true,
            query: true,
            preview_actions: false,
            hint: true,
        };
        let ui = ui_theme::palette();
        let room = bands.available_height(height, size, ui);
        let pitch = ui
            .semantic_tokens()
            .list_row_height(size, f32::MAX, 1)
            .max(natural)
            .max(1.);
        (room / pitch).floor() as usize
    }

    pub(crate) fn preview_capacity(height: f32, size: f32) -> usize {
        let bands = Self {
            title: true,
            query: true,
            preview_actions: true,
            hint: false,
        };
        let available = bands.available_height(height, size, ui_theme::palette());
        // Leave one line for status and keep the normal twelve-row extent
        // at the default 18px font when the user magnifies their text.
        let lines = (available / (size * 1.2).ceil()).floor() as usize;
        let limit = (12.0 * 18.0 / size).floor() as usize;
        lines.saturating_sub(1).min(limit).clamp(1, 12)
    }
}

/// Narrowest content column. Below this a one-word panel would be a stub.
const MIN_CONTENT_W: f32 = 360.0;
/// Closest the card may come to the screen edges.
const SCREEN_MARGIN: f32 = 64.0;
/// The content column is rounded up to this step, which divides
/// [`MIN_CONTENT_W`] exactly. Between the step and the width floor the caller
/// carries, a launcher list re-measured on every keystroke stops resizing the
/// card underneath it.
const WIDTH_STEP: f32 = 40.0;
/// Thickness of the hairline between the list and the footer hint.
pub(crate) const DIVIDER_H: f32 = 1.0;
/// Width of the scroll indicator.
const SCROLLBAR_W: f32 = 3.0;
fn scrollbar_w(pad: f32) -> f32 {
    if pad.is_finite() && pad > 0.0 && pad < 6.0 * SCROLLBAR_W {
        SCROLLBAR_W.min(pad * 0.2).max(1.5)
    } else {
        SCROLLBAR_W
    }
}
/// Shortest the scroll thumb may be drawn, so a long list still shows one.
const SCROLLBAR_MIN_THUMB: f32 = 20.0;
/// Corner radius of the scroll track and thumb: a capsule.
pub(crate) const SCROLLBAR_RADIUS: f32 = SCROLLBAR_W * 0.5;

/// Gap between the list card's right edge and the wallpaper picker's side
/// preview.
pub(crate) const PREVIEW_GAP: f32 = 24.0;
/// Largest letterbox frame the side preview may occupy. The decode bound
/// ([`super::wallpaper::PREVIEW_THUMB_EDGE`]) matches the long edge, so a
/// thumbnail lands at very nearly its drawn size.
pub(crate) const PREVIEW_MAX_W: f32 = 480.0;
pub(crate) const PREVIEW_MAX_H: f32 = 360.0;
/// A gap narrower than this draws no preview rather than a sliver.
pub(crate) const PREVIEW_MIN_W: f32 = 96.0;
/// Same rule for the height of a very short viewport.
pub(crate) const PREVIEW_MIN_H: f32 = 96.0;
/// Margin the preview keeps to the viewport's right and vertical edges.
const PREVIEW_EDGE: f32 = 32.0;
/// Corner radius of the preview's backing and of the image drawn over it.
/// Smaller than the panel's own radius, the way the query field's is.
pub(crate) const PREVIEW_RADIUS: f32 = 12.0;
#[must_use]
pub(crate) fn preview_radius(w: f32, h: f32) -> f32 {
    let m = w.min(h);
    if m.is_finite() && m > 0.0 && m < 4.0 * PREVIEW_RADIUS {
        PREVIEW_RADIUS.min(m * 0.12).max(2.0).min(m * 0.5)
    } else if m.is_finite() && m > 0.0 {
        PREVIEW_RADIUS.min(m * 0.5)
    } else {
        PREVIEW_RADIUS
    }
}

/// Edge of a row icon, matching the bar. The same texture can also
/// supply a larger icon in the selected item's detail pane.
pub(crate) const ROW_ICON_PX: f32 = 24.0;
/// Breathing room between a row's icon and its text.
pub(crate) const ROW_ICON_GAP: f32 = 8.0;
/// Width a list reserves for the icon column when — and only when — the
/// payload carries row icons. Text-only panels pass 0.0 and keep exactly the
/// geometry they had.
pub(crate) const ROW_ICON_SLOT: f32 = ROW_ICON_PX + ROW_ICON_GAP;

/// Icon column reserved on a panel this wide. Desktop 32px ate a nested card.
#[must_use]
pub(crate) fn row_icon_slot(panel_w: f32) -> f32 {
    if panel_w.is_finite() && panel_w > 0.0 && panel_w < 8.0 * ROW_ICON_SLOT {
        ROW_ICON_SLOT.min(panel_w * 0.12).max(0.0)
    } else if panel_w.is_finite() && panel_w > 0.0 {
        ROW_ICON_SLOT
    } else {
        0.0
    }
}
/// Vertical margin inside a row before the icon is clamped smaller than
/// [`ROW_ICON_PX`]; a very small font keeps the icon inside its own row.
const ROW_ICON_PAD_Y: f32 = 2.0;

/// Widest a card may be on this screen.
///
/// The ordinary margin is a total inset (half on either side). On a very
/// narrow nested output it wins over the usual content-width floor: keeping a
/// 360 px minimum on a 320 px output made the close edge and the query caret
/// unreachable.
#[must_use]
pub(crate) fn max_panel_width(screen_w: f32) -> f32 {
    if !(screen_w.is_finite() && screen_w > 0.0) {
        return 1.0;
    }
    // Grow the margin continuously. Switching to the full desktop inset
    // at 128 logical pixels used to shrink the card as the output grew.
    (screen_w - SCREEN_MARGIN.min(screen_w * 0.2)).max(1.0)
}

/// Pixel budget available to each rasterized text line inside a card.
///
/// Renderers fit before allocating CPU and GL textures; merely clipping at
/// draw time would still allow an untrusted title or a long query to allocate
/// a texture thousands of pixels wide.
#[must_use]
pub(crate) fn max_content_width(screen_w: f32) -> u32 {
    let panel = max_panel_width(screen_w);
    (panel - 2.0 * card_pad(panel)).max(0.0).floor() as u32
}

/// The query text sits inside the content column's own inset field.
#[must_use]
pub(crate) fn query_text_width(content_width: u32) -> u32 {
    let inner = content_width as f32;
    (inner - 2.0 * query_inset(inner)).max(0.0).floor() as u32
}

/// Where a windowed list currently sits, for the scroll indicator.
///
/// The window manager does the windowing — it decides how many rows fit and
/// which slice to send — so the renderer has no way to know a list is scrolled
/// unless it is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Scroll {
    /// Index of the first row being shown.
    pub(crate) first: usize,
    /// How many rows are being shown.
    pub(crate) visible: usize,
    /// How many rows there are in total.
    pub(crate) total: usize,
}

impl Scroll {
    /// Whether there is anything off-screen worth drawing an indicator for.
    #[must_use]
    pub(crate) fn overflows(&self) -> bool {
        self.total > self.visible && self.visible > 0
    }
}

/// The rasterized size of each of the card's four text sections.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct SectionSizes {
    pub(crate) title: Size,
    /// `(0.0, 0.0)` when the panel has no search field.
    pub(crate) query: Size,
    pub(crate) items: Size,
    pub(crate) hint: Size,
    /// Width the list reserves for its per-row icon column: [`ROW_ICON_SLOT`]
    /// when the payload carries row icons, 0.0 otherwise. Not a rasterized
    /// section — the icons arrive as their own textures — but the column
    /// shifts where the items block starts and how wide the card wants to be.
    pub(crate) row_icons: f32,
}

impl SectionSizes {
    fn query_field_h(&self) -> f32 {
        if self.query.1 > 0.0 {
            let lead = if self.query.1 < QUERY_LEAD {
                QUERY_LEAD.min(self.query.1 * 0.8).max(4.0)
            } else {
                QUERY_LEAD
            };
            self.query.1 + lead
        } else {
            0.0
        }
    }
}

/// Everything inside the card, in screen pixels.
///
/// Positions are text origins (top-left); rects are fills. Every field is
/// `None` when its section is absent, so a renderer is a straight walk down
/// this struct with no layout arithmetic of its own.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct PanelContents {
    pub(crate) title: [f32; 2],
    pub(crate) query_field: Option<Rect>,
    pub(crate) query_text: Option<[f32; 2]>,
    pub(crate) items: Option<[f32; 2]>,
    /// Height of one list row, i.e. the rasterizer's line height.
    pub(crate) row_height: f32,
    /// Width of the icon column the items block was shifted by; 0.0 for
    /// text-only panels. The hit test subtracts it back out of a row's text
    /// offset, and the renderer places the column's icons with it.
    pub(crate) row_icons: f32,
    pub(crate) selection: Option<Rect>,
    /// The same list edge constrains the keycaps, row decorations and hits.
    pub(crate) list_right: Option<f32>,
    pub(crate) detail_frame: Option<Rect>,
    /// Hairline between the list and the footer.
    pub(crate) divider: Option<Rect>,
    pub(crate) hint: Option<[f32; 2]>,
    /// Full travel of the scroll indicator, and the thumb inside it.
    pub(crate) scroll_track: Option<Rect>,
    pub(crate) scroll_thumb: Option<Rect>,
    pub(crate) list_viewport: Option<crate::backend::api::SystemUiListViewport>,
    pub(crate) list_clip: Option<Rect>,
    pub(crate) fixed_items_clip: Option<Rect>,
}

/// Glass geometry and the exact span whose old block-glyph ink it replaces.
pub(crate) struct ControlGlass {
    pub(crate) track: Rect,
    pub(crate) fill: Option<Rect>,
    pub(crate) thumb: Rect,
    pub(crate) ink_cutout: Rect,
}

/// Pill switch track and the `[ on ]`/`[ off ]` text cutout it replaces.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ToggleSwitchGlass {
    pub(crate) track: Rect,
    pub(crate) ink_cutout: Rect,
}

/// Keep the surrounding text and any inherited clip; only this row's rail
/// becomes native geometry. For all other rows this remains a single draw.
fn exclude_rail_ink(outer: Rect, mask: Rect) -> [Option<Rect>; 4] {
    let Some([x, y, w, h]) = clip_rect(mask, outer) else {
        return [Some(outer), None, None, None];
    };
    let [ox, oy, ow, oh] = outer;
    [
        [ox, oy, ow, y - oy],
        [ox, y + h, ow, oy + oh - y - h],
        [ox, y, x - ox, h],
        [x + w, y, ox + ow - x - w, h],
    ]
    .map(|rect| (rect[2] > 0.0 && rect[3] > 0.0).then_some(rect))
}

/// Subtract any active slider/switch text cutouts from the items pass.
/// No cutout intersecting this pass keeps a single unchanged draw.
pub(crate) fn control_text_clips(
    texture: Rect,
    clip: Option<Rect>,
    cutouts: impl IntoIterator<Item = Option<Rect>>,
) -> impl Iterator<Item = Option<Rect>> {
    let outer = clip.unwrap_or(texture);
    let active: Vec<Rect> = cutouts
        .into_iter()
        .flatten()
        .filter(|mask| clip_rect(*mask, outer).is_some())
        .collect();
    if active.is_empty() {
        return vec![clip].into_iter();
    }
    let mut visible = vec![Some(outer)];
    for mask in active {
        let mut next = Vec::with_capacity(visible.len() + 3);
        for region in visible.into_iter().flatten() {
            for rect in exclude_rail_ink(region, mask).into_iter().flatten() {
                next.push(Some(rect));
            }
        }
        visible = next;
    }
    visible.into_iter()
}

impl PanelContents {
    /// Origin/clip for a texture row; status rows follow the clipped list.
    pub(crate) fn row_origin(&self, row: usize) -> Option<([f32; 2], Option<Rect>)> {
        let mut origin = self.items?;
        let Some(view) = self.list_viewport else {
            return Some((origin, None));
        };
        if row < view.rows {
            origin[1] -= view.fraction * self.row_height;
            Some((origin, self.list_clip))
        } else {
            origin[1] -= view.rows.saturating_sub(view.visible_rows) as f32 * self.row_height;
            Some((origin, self.fixed_items_clip))
        }
    }

    /// Add a decorative switch only within a complete visible label row.
    #[cfg(test)]
    pub(crate) fn dnd_track(&self, card: Rect, row: usize, text_width: u32) -> Option<Rect> {
        let (origin, clip) = self.row_origin(row)?;
        let row_y = origin[1] + TEXT_PAD + row as f32 * self.row_height;
        const WIDTH: f32 = 34.0;
        const HEIGHT: f32 = 17.0;
        // Keep the switch with its text, rather than across a wide panel.
        let x = origin[0] + text_width as f32 + 12.0;
        let right_limit = card[0] + card[2] - 18.0;
        let track = [x, row_y + (self.row_height - HEIGHT) * 0.5, WIDTH, HEIGHT];
        if self.row_height < HEIGHT
            || x + WIDTH > right_limit
            || !track.into_iter().all(f32::is_finite)
            || clip_rect(track, card) != Some(track)
            || clip.is_some_and(|bounds| {
                let full_row = [x, row_y, WIDTH, self.row_height];
                clip_rect(full_row, bounds) != Some(full_row)
            })
        {
            return None;
        }
        Some(track)
    }

    /// Replace a binary toggle's `[ on ]`/`[ off ]` text badge with a crisp
    /// right-aligned native pill switch. Clipped or narrow rows fall back to
    /// the original text intact.
    pub(crate) fn toggle_switch_glass(
        &self,
        card: Rect,
        switch: crate::backend::api::SystemUiSwitch,
    ) -> Option<ToggleSwitchGlass> {
        let (origin, clip) = self.row_origin(switch.row)?;
        let [start, width] = switch.span;
        if !(start.is_finite() && width.is_finite() && start > 0.0 && width >= 12.0) {
            return None;
        }
        const WIDTH: f32 = 34.0;
        const HEIGHT: f32 = 17.0;
        if self.row_height < HEIGHT {
            return None;
        }
        let row_y = origin[1] + TEXT_PAD + switch.row as f32 * self.row_height;
        let badge_x = origin[0] + start;
        let left = (badge_x - 1.0).floor();
        let right = (badge_x + width + 1.0).ceil();
        let top = row_y.round() - 1.0;
        let bottom = (row_y + self.row_height).round();
        let admitted_ink = [left, top, right - left, bottom - top];
        if !admitted_ink.into_iter().all(f32::is_finite)
            || clip_rect(admitted_ink, card) != Some(admitted_ink)
            || clip.is_some_and(|bounds| clip_rect(admitted_ink, bounds) != Some(admitted_ink))
        {
            return None;
        }
        // Align all Quick Settings switches to one crisp right column inside
        // the card, leaving extra breathing room when a scrollbar is present.
        let right_inset = card_pad(card[2]).max(18.0)
            + if self.scroll_track.is_some() {
                8.0
            } else {
                0.0
            };
        let ideal_x = card[0] + card[2] - right_inset - WIDTH;
        let track_x = if ideal_x >= badge_x {
            ideal_x
        } else if width >= WIDTH {
            badge_x + (width - WIDTH) * 0.5
        } else {
            return None;
        };
        let track = [
            track_x.round(),
            (row_y + (self.row_height - HEIGHT) * 0.5).round(),
            WIDTH,
            HEIGHT,
        ];
        if !track.into_iter().all(f32::is_finite)
            || clip_rect(track, card) != Some(track)
            || clip.is_some_and(|bounds| {
                let full_row = [track[0], row_y, WIDTH, self.row_height];
                clip_rect(full_row, bounds) != Some(full_row)
            })
        {
            return None;
        }
        let compact_bleed = if self.row_height < 18.0 { 2.0 } else { 0.0 };
        let extended = [left, top, right - left, bottom - top + compact_bleed];
        let ink_cutout = clip_rect(extended, card)
            .and_then(|mask| clip.map_or(Some(mask), |bounds| clip_rect(mask, bounds)))?;
        Some(ToggleSwitchGlass { track, ink_cutout })
    }

    /// Right-aligned mini palette swatch pill for a Theme picker row.
    pub(crate) fn theme_swatch_rect(
        &self,
        card: Rect,
        row: usize,
        text_width: u32,
        metadata_width: f32,
    ) -> Option<Rect> {
        let (origin, clip) = self.row_origin(row)?;
        const WIDTH: f32 = 38.0;
        const HEIGHT: f32 = 14.0;
        if self.row_height < HEIGHT + 2.0 {
            return None;
        }
        let row_y = origin[1] + TEXT_PAD + row as f32 * self.row_height;
        let right_inset = card_pad(card[2]).max(18.0)
            + if self.scroll_track.is_some() {
                8.0
            } else {
                0.0
            };
        let right = self.list_right.unwrap_or(card[0] + card[2] - right_inset);
        let x = (right - metadata_width - WIDTH).round();
        let label_end = origin[0] + text_width as f32 + 12.0;
        if x < label_end {
            return None;
        }
        let rect = [
            x,
            (row_y + (self.row_height - HEIGHT) * 0.5).round(),
            WIDTH,
            HEIGHT,
        ];
        // Compare edges directly. Reconstructing a fractional row height
        // from clipped coordinates can round by one ULP and hide the chip.
        let inside = |[x, y, w, h]: Rect, [left, top, width, height]: Rect| {
            x >= left && y >= top && x + w <= left + width && y + h <= top + height
        };
        if !inside(rect, card)
            || clip.is_some_and(|bounds| !inside([x, row_y, WIDTH, self.row_height], bounds))
        {
            return None;
        }
        Some(rect)
    }

    /// Subtle horizontal hairline extending to the right of a section heading.
    pub(crate) fn section_rule_rect(
        &self,
        card: Rect,
        row: usize,
        label_width: u32,
    ) -> Option<Rect> {
        let (origin, clip) = self.row_origin(row)?;
        let row_y = origin[1] + TEXT_PAD + row as f32 * self.row_height;
        let right_inset = card_pad(card[2]).max(18.0)
            + if self.scroll_track.is_some() {
                8.0
            } else {
                0.0
            };
        let x = (origin[0] + label_width as f32 + 12.0).round();
        let right = (card[0] + card[2] - right_inset).round();
        let width = right - x;
        if !(width.is_finite() && width >= 24.0) || self.row_height < 10.0 {
            return None;
        }
        let y = (row_y + self.row_height * 0.5).round();
        let rect = [x, y, width, 1.0];
        if !rect.into_iter().all(f32::is_finite)
            || clip_rect(rect, card) != Some(rect)
            || clip.is_some_and(|bounds| {
                let full_row = [x, row_y, width, self.row_height];
                clip_rect(full_row, bounds) != Some(full_row)
            })
        {
            return None;
        }
        Some(rect)
    }

    /// Grouped translucent glass card rectangles wrapping each Shell Hub
    /// section's rows between consecutive headings (`rules`). Keeps headings
    /// outside the card and fits strictly inside the panel's horizontal
    /// margins and scrollbar gutter.
    pub(crate) fn section_card_rects(
        &self,
        card: Rect,
        rules: &[crate::backend::api::SystemUiSectionRule],
        row_count: usize,
    ) -> Vec<Rect> {
        if rules.is_empty() || row_count == 0 || self.row_height < 10.0 {
            return Vec::new();
        }
        let Some((origin, _)) = self.row_origin(0) else {
            return Vec::new();
        };
        let pad_x = card_pad(card[2]);
        let right_inset = pad_x.max(18.0)
            + if self.scroll_track.is_some() {
                10.0
            } else {
                0.0
            };
        let x = (origin[0] - SELECTION_BLEED.min(pad_x * 0.5)).max(card[0] + 4.0);
        let right =
            (card[0] + card[2] - right_inset + SELECTION_BLEED * 0.4).min(card[0] + card[2] - 4.0);
        let width = right - x;
        if !(width.is_finite() && width >= 40.0) {
            return Vec::new();
        }

        let mut headings: Vec<usize> = rules
            .iter()
            .map(|r| r.row)
            .filter(|&row| row < row_count)
            .collect();
        headings.sort_unstable();
        headings.dedup();

        let mut rects = Vec::with_capacity(headings.len());
        for (idx, &heading_row) in headings.iter().enumerate() {
            let start_row = heading_row + 1;
            let end_row = headings
                .get(idx + 1)
                .copied()
                .unwrap_or(row_count)
                .min(row_count);
            if start_row >= end_row {
                continue;
            }
            let y = (origin[1] + TEXT_PAD + start_row as f32 * self.row_height - 2.0).round();
            let h = ((end_row - start_row) as f32 * self.row_height + 4.0).round();
            let rect = [x.round(), y, width.round(), h];
            if rect.into_iter().all(f32::is_finite) && rect[3] >= self.row_height {
                rects.push(rect);
            }
        }
        rects
    }

    /// A guard or partially clipped row keeps its text rail. Do not replace
    /// any ink until a complete visual control can fit inside the panel.
    #[cfg(test)]
    pub(crate) fn control_glass(
        &self,
        card: Rect,
        rail: crate::backend::api::SystemUiControlRail,
        motion_enabled: bool,
    ) -> Option<ControlGlass> {
        let level = f32::from(rail.percent.min(100)) / 100.0;
        self.control_glass_at_level(card, rail, level, motion_enabled)
    }

    /// Same geometry as [`Self::control_glass`] driven by a smoothed `0..=1`
    /// spring level instead of jumping directly to `rail.percent`.
    pub(crate) fn control_glass_at_level(
        &self,
        card: Rect,
        rail: crate::backend::api::SystemUiControlRail,
        level: f32,
        motion_enabled: bool,
    ) -> Option<ControlGlass> {
        let (origin, clip) = self.row_origin(rail.row)?;
        let [start, width] = rail.span;
        let x = origin[0] + start;
        let row_y = origin[1] + TEXT_PAD + rail.row as f32 * self.row_height;
        let left = (x - 1.0).floor();
        let right = (x + width + 1.0).ceil();
        // On native Wayland, legacy Volume and Brightness block glyphs
        // both leave antialias ink one pixel above the raster row.
        let top = row_y.round() - 1.0;
        let bottom = (row_y + self.row_height).round();
        let admitted_ink = [left, top, right - left, bottom - top];
        if !admitted_ink.into_iter().all(f32::is_finite)
            || width < 14.0
            || self.row_height < 14.0
            || clip_rect(admitted_ink, card) != Some(admitted_ink)
            || clip.is_some_and(|bounds| clip_rect(admitted_ink, bounds) != Some(admitted_ink))
        {
            return None;
        }
        // At compact font sizes the rasterized legacy rail can also spill one
        // two antialias pixels below its row. Extend only the mask, not the hit
        // area or the full-row admission, and never mask outside that pass.
        let compact_bleed = if self.row_height < 18.0 { 2.0 } else { 0.0 };
        let extended = [left, top, right - left, bottom - top + compact_bleed];
        let ink_cutout = clip_rect(extended, card)
            .and_then(|mask| clip.map_or(Some(mask), |bounds| clip_rect(mask, bounds)))?;
        let level = if level.is_finite() {
            level.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let center_y = (row_y + self.row_height * 0.5).round();
        let fill = width * level;
        let size = if rail.pressed && motion_enabled {
            12.0
        } else {
            14.0
        };
        let thumb_x = (x + fill - size * 0.5).clamp(x, x + width - size);
        Some(ControlGlass {
            track: [x, center_y - 3.0, width, 6.0],
            fill: (fill >= 2.0).then_some([x, center_y - 3.0, fill, 6.0]),
            thumb: [thumb_x, center_y - size * 0.5, size, size],
            ink_cutout,
        })
    }

    pub(crate) fn texture_passes(&self) -> Vec<([f32; 2], Option<Rect>)> {
        let Some(first) = self.row_origin(0) else {
            return Vec::new();
        };
        let mut passes = vec![first];
        if let Some(view) = self.list_viewport
            && self.fixed_items_clip.is_some()
            && let Some(tail) = self.row_origin(view.rows)
        {
            passes.push(tail);
        }
        passes
    }

    /// Place the scroll thumb at fraction `t` of the track (pointer drag).
    /// `None` keeps the windowed-list position from [`contents`].
    #[must_use]
    pub(crate) fn with_scroll_drag_t(mut self, t: Option<f32>) -> Self {
        let Some(t) = t else {
            return self;
        };
        if let (Some(track), Some(thumb)) = (self.scroll_track, self.scroll_thumb) {
            self.scroll_thumb = Some(scroll_thumb_at(track, thumb, t));
        }
        self
    }
}

/// Thumb origin for a drag at fraction `t` of `track`.
#[test]
fn dnd_switch_decoration_stays_in_its_row_and_leaves_room_for_text() {
    let layout = PanelContents {
        items: Some([20.0, 20.0]),
        row_height: 18.0,
        ..PanelContents::default()
    };
    let card = [10.0, 10.0, 220.0, 80.0];
    let track = layout.dnd_track(card, 1, 140).unwrap();
    assert_eq!(track[0], 172.0);
    // Adding card width must not move a switch away from its label.
    assert_eq!(
        layout.dnd_track([10.0, 10.0, 600.0, 80.0], 1, 140),
        Some(track)
    );
    assert_eq!(track[2..], [34.0, 17.0]);
    assert!(layout.dnd_track(card, 1, 151).is_none());
    assert!(layout.dnd_track(card, 8, 140).is_none());
    let compact = PanelContents {
        items: Some([20.0, 20.0]),
        row_height: 16.0,
        ..PanelContents::default()
    };
    assert!(compact.dnd_track(card, 1, 140).is_none());
}

#[test]
fn brightness_glass_stays_in_its_rail_and_respects_reduced_motion() {
    use crate::backend::api::SystemUiControlRail;

    let layout = PanelContents {
        items: Some([10.0, 20.0]),
        row_height: 18.0,
        ..PanelContents::default()
    };
    let rail = SystemUiControlRail {
        row: 1,
        span: [60.0, 100.0],
        percent: 0,
        pressed: true,
    };
    let card = [10.0, 20.0, 200.0, 70.0];
    let left = layout.control_glass(card, rail, true).unwrap();
    assert_eq!(left.track, [70.0, 46.0, 100.0, 6.0]);
    assert_eq!(left.thumb, [70.0, 43.0, 12.0, 12.0]);
    assert_eq!(left.ink_cutout, [69.0, 39.0, 102.0, 19.0]);
    let compact = PanelContents {
        row_height: 16.0,
        ..layout
    };
    let unclipped = compact.control_glass(card, rail, true).unwrap();
    assert_eq!(unclipped.ink_cutout, [69.0, 37.0, 102.0, 19.0]);
    let bottom_edge = compact
        .control_glass([10.0, 20.0, 200.0, 34.0], rail, true)
        .unwrap();
    assert_eq!(bottom_edge.ink_cutout, [69.0, 37.0, 102.0, 17.0]);
    assert_eq!(bottom_edge.track, unclipped.track);
    assert_eq!(bottom_edge.thumb, unclipped.thumb);
    assert_eq!(left.fill, None);
    let right = layout
        .control_glass(
            card,
            SystemUiControlRail {
                percent: 100,
                ..rail
            },
            false,
        )
        .unwrap();
    assert_eq!(right.thumb, [156.0, 42.0, 14.0, 14.0]);
    assert_eq!(right.fill, Some(right.track));
    assert_eq!(right.ink_cutout, left.ink_cutout);
    assert_eq!(
        control_text_clips(card, None, [Some(left.ink_cutout), None]).collect::<Vec<_>>(),
        [
            Some([10.0, 20.0, 200.0, 19.0]),
            Some([10.0, 58.0, 200.0, 32.0]),
            Some([10.0, 39.0, 59.0, 19.0]),
            Some([171.0, 39.0, 39.0, 19.0]),
        ]
    );
    let clipped = PanelContents {
        list_viewport: Some(crate::backend::api::SystemUiListViewport {
            rows: 2,
            visible_rows: 1,
            fraction: 0.0,
        }),
        list_clip: Some([10.0, 20.0, 200.0, 20.0]),
        ..layout
    };
    assert!(clipped.control_glass(card, rail, true).is_none());
}

#[test]
fn two_control_rail_masks_respect_neighbors_and_remain_bounded() {
    let clip = [0.0, 0.0, 260.0, 80.0];
    let masks = [
        Some([60.0, 22.0, 160.0, 18.0]),
        Some([56.0, 39.0, 164.0, 19.0]),
    ];
    let passes = control_text_clips(clip, Some(clip), masks)
        .flatten()
        .collect::<Vec<_>>();
    assert!(!passes.is_empty() && passes.len() <= 16);
    for (i, rect) in passes.iter().enumerate() {
        assert_eq!(clip_rect(*rect, clip), Some(*rect));
        assert!(
            masks
                .into_iter()
                .flatten()
                .all(|mask| clip_rect(*rect, mask).is_none())
        );
        assert!(
            passes[i + 1..]
                .iter()
                .all(|other| clip_rect(*rect, *other).is_none())
        );
    }
    // Exact area goes only to the non-rail text; 160 square pixels overlap.
    let total: f32 = passes.iter().map(|rect| rect[2] * rect[3]).sum();
    assert_eq!(total, 260.0 * 80.0 - 160.0 * 18.0 - 164.0 * 19.0 + 160.0);
    assert_eq!(
        control_text_clips(clip, None, [None, None]).collect::<Vec<_>>(),
        [None]
    );
}

#[test]
fn toggle_switches_align_to_one_column_and_mask_five_controls_cleanly() {
    use crate::backend::api::SystemUiSwitch;

    let layout = PanelContents {
        items: Some([20.0, 20.0]),
        row_height: 20.0,
        ..PanelContents::default()
    };
    let card = [10.0, 10.0, 320.0, 180.0];
    let s0 = layout
        .toggle_switch_glass(
            card,
            SystemUiSwitch {
                slot: 0,
                row: 0,
                on: true,
                span: [180.0, 42.0],
            },
        )
        .unwrap();
    let s1 = layout
        .toggle_switch_glass(
            card,
            SystemUiSwitch {
                slot: 1,
                row: 1,
                on: false,
                span: [200.0, 46.0],
            },
        )
        .unwrap();
    let s2 = layout
        .toggle_switch_glass(
            card,
            SystemUiSwitch {
                slot: 2,
                row: 2,
                on: true,
                span: [170.0, 42.0],
            },
        )
        .unwrap();
    // All three switches share the exact same right-aligned track column.
    assert_eq!(s0.track[0], s1.track[0]);
    assert_eq!(s1.track[0], s2.track[0]);
    assert_eq!(s0.track[2..], [34.0, 17.0]);

    // Five simultaneous cutouts (2 rails + 3 switches) partition cleanly with exact area.
    let clip = [0.0, 0.0, 320.0, 160.0];
    let masks = [
        Some([80.0, 10.0, 120.0, 18.0]),
        Some([80.0, 34.0, 120.0, 18.0]),
        Some(s0.ink_cutout),
        Some(s1.ink_cutout),
        Some(s2.ink_cutout),
    ];
    let passes: Vec<Rect> = control_text_clips(clip, Some(clip), masks)
        .flatten()
        .collect();
    assert!(!passes.is_empty());
    for rect in &passes {
        assert_eq!(clip_rect(*rect, clip), Some(*rect));
        assert!(
            masks
                .into_iter()
                .flatten()
                .all(|mask| clip_rect(*rect, mask).is_none())
        );
    }
}

#[test]
fn theme_swatch_and_section_rule_stay_clear_of_labels_and_card_edges() {
    let layout = PanelContents {
        items: Some([20.0, 20.0]),
        row_height: 20.0,
        ..PanelContents::default()
    };
    let card = [10.0, 10.0, 320.0, 120.0];
    let swatch = layout.theme_swatch_rect(card, 0, 120, 0.).unwrap();
    assert_eq!(swatch[2..], [38.0, 14.0]);
    assert!(swatch[0] >= 20.0 + 120.0 + 12.0);
    assert!(swatch[0] + swatch[2] <= card[0] + card[2] - 18.0 + 0.5);
    assert!(layout.theme_swatch_rect(card, 0, 260, 0.).is_none());

    let rule = layout.section_rule_rect(card, 1, 90).unwrap();
    assert_eq!(rule[3], 1.0);
    assert!(rule[0] >= 20.0 + 90.0 + 12.0);
    assert!(rule[2] >= 24.0);
    assert!(layout.section_rule_rect(card, 1, 280).is_none());
}

#[must_use]
pub(crate) fn scroll_thumb_at(track: Rect, thumb: Rect, t: f32) -> Rect {
    let t = if t.is_finite() {
        t.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let tw = thumb[2].min(track[2]).max(0.0);
    let th = thumb[3].min(track[3]).max(0.0);
    let travel = (track[3] - th).max(0.0);
    let x = track[0] + (track[2] - tw) * 0.5;
    [x, track[1] + t * travel, tw, th]
}

/// Half-period of the query caret blink, in milliseconds.
pub(crate) const QUERY_CARET_MS: u128 = 530;

/// Whether the query caret is drawn. A selected (replace) field keeps it
/// on; an ordinary field blinks.
#[must_use]
pub(crate) fn query_caret_visible(now_ms: u128, selected: bool) -> bool {
    selected || (now_ms / QUERY_CARET_MS) % 2 == 0
}

/// A 2 px bar at the end of the rasterized query line, clamped into `field`.
#[must_use]
pub(crate) fn query_caret_rect(
    field: Rect,
    text_origin: [f32; 2],
    text_w: f32,
    text_h: f32,
) -> Rect {
    let w = if field[3].is_finite() && field[3] > 0.0 && field[3] < 16.0 {
        (field[3] * 0.12).max(1.0)
    } else {
        2.0
    }
    .min(field[2].max(0.0));
    let h = text_h.max(0.0).min(field[3].max(0.0));
    let max_x = (field[0] + field[2] - w).max(field[0]);
    let x = (text_origin[0] + text_w.max(0.0)).clamp(field[0], max_x);
    let max_y = (field[1] + field[3] - h).max(field[1]);
    let y = text_origin[1].clamp(field[1], max_y);
    [x, y, w, h]
}

/// Origin of a lock card of `panel_w`×`panel_h` inside `viewport`.
///
/// Centred when there is room. A desktop 16px floor used to un-centre the
/// card and, on a nested output whose leftover slack was under 32px, shove
/// it off the right or bottom edge.
#[must_use]
pub(crate) fn lock_card_origin(viewport: Rect, panel_w: f32, panel_h: f32) -> [f32; 2] {
    let [vx, vy, vw, vh] = viewport;
    let pw = if panel_w.is_finite() {
        panel_w.max(0.0)
    } else {
        0.0
    };
    let ph = if panel_h.is_finite() {
        panel_h.max(0.0)
    } else {
        0.0
    };
    [vx + (vw - pw).max(0.0) * 0.5, vy + (vh - ph).max(0.0) * 0.5]
}

// Copy, the separator strip and the two adjacent moves.
pub(crate) const CLIPBOARD_TARGETS: usize =
    1 + crate::backend::api::ClipboardSeparator::ALL.len() + 2;

/// Hit targets from the last painted clipboard preview, keyed to its copy.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ClipboardButtons {
    pub(crate) id: u64,
    pub(crate) targets: [Option<(Rect, crate::backend::api::ClipboardAction)>; CLIPBOARD_TARGETS],
}

/// The input geometry paired with one painted card frame.
///
/// This is cached by each compositor after layout. Pointer handling then asks
/// the compositor which visible row was hit, so a springing/docked card never
/// has a second, approximate hit-test layout in the window manager.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct HitGeometry {
    panel: Rect,
    /// Actual visible card rectangles of the submitted MRU page.
    switcher: Option<[Rect; super::switcher_cards::MAX_CARDS]>,
    snap_ratios: Option<[Rect; 3]>,
    switcher_app: Option<Rect>,
    switcher_group: Option<Rect>,
    items: Option<Rect>,
    row_height: f32,
    rows: usize,
    /// The icon column the items text was shifted by, subtracted back out of a
    /// row's text offset.
    row_icons: f32,
    /// The side preview's painted frame, when one is on screen. A press there
    /// applies the highlighted wallpaper (the pointer twin of Enter) rather
    /// than picking a list row or dismissing like a scrim click.
    side_preview: Option<Rect>,
    query_field: Option<Rect>,
    query_origin: Option<f32>,
    query_clear: bool,
    footer_buttons: Option<FooterButtons>,
    clipboard_buttons: Option<ClipboardButtons>,
    timeline: Option<timeline::PlacedTimeline>,
    search_tabs: Option<scopes::PlacedTabs>,
    quiet_bar: Option<notices::QuietBar>,
    calendar: Option<(calendar::CalendarGrid, [f32; 2])>,
    detail_frame: Option<Rect>,
    scroll_track: Option<Rect>,
    list_viewport: Option<crate::backend::api::SystemUiListViewport>,
    list_clip: Option<Rect>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Hit {
    Timeline(u64, timeline::TimelineAction),
    CopyClipboard(u64, crate::backend::api::ClipboardAction),
    SearchScope(scopes::SearchScope),
    Calendar(calendar::CalendarAction),
    Outside,
    Panel,
    /// The wallpaper side-preview card — apply, do not dismiss or pick a row.
    Preview,
    /// The row, plus the pointer's x inside the list's text texture: the
    /// card's left padding removed, the rasterizer's own margin kept, so
    /// `compositor_font::measure_ui_text_width` numbers (pad included) line
    /// up with it directly. Consumers that only care about the row ignore it.
    /// A visible row in the list.
    Item(usize, f32),
    /// The search field — not a row and not a dismiss.
    Query,
    QueryClear,
    SwitcherApp,
    SwitcherGroup,
    SnapRatio(u8),
    Meeting(MeetingAction),
    MovePin(crate::backend::api::PinMove),
    PreviewAction(PreviewAction),
    Prompt(PromptAction),
    Notice(notices::NoticeButton),
    /// The windowed-list scroll track; `t` is 0..=1 along its height.
    Scrollbar(f32),
}

impl HitGeometry {
    /// Map the submitted geometry and the text painted with it to one
    /// backend-neutral action, in the same logical space as the layout.
    #[cfg(any(feature = "x11-backends", feature = "wayland-backends"))]
    pub(crate) fn target(
        &self,
        x: f64,
        y: f64,
        overlay: Option<&crate::backend::api::SystemUiOverlay>,
        query: &super::panel_text::QueryLayout,
    ) -> crate::backend::api::SystemUiHitTarget {
        use crate::backend::api::SystemUiHitTarget as Target;
        match self.panel_hit(x, y, overlay) {
            Hit::Outside => Target::Outside,
            Hit::Panel => Target::Panel,
            Hit::Preview => Target::Preview,
            Hit::Item(row, x) => Target::Item(row, x),
            Hit::Query => self
                .query_origin
                .and_then(|origin| query.nearest(x as f32 - origin))
                .map_or(Target::Query, Target::QueryAt),
            Hit::SwitcherApp => Target::SwitcherApp,
            Hit::SwitcherGroup => Target::SwitcherGroup,
            Hit::SnapRatio(ratio) => Target::SnapRatio(ratio),
            Hit::Meeting(action) => Target::Meeting(action),
            Hit::MovePin(action) => Target::MovePin(action),
            Hit::QueryClear => Target::QueryClear,
            Hit::Prompt(action) => Target::Prompt(action),
            Hit::Calendar(action) => Target::Calendar(action),
            Hit::Timeline(id, action) => Target::Timeline(id, action),
            Hit::SearchScope(scope) => Target::SearchScope(scope),
            Hit::PreviewAction(action) => Target::PreviewAction(action),
            Hit::CopyClipboard(id, format) => Target::CopyClipboard(id, format),
            Hit::Notice(button) => Target::Notice(button),
            Hit::Scrollbar(t) => Target::Scrollbar(t),
        }
    }

    pub(crate) fn for_switcher(geometry: &super::switcher_cards::Geometry) -> Self {
        let mut hit = Self::new(
            geometry.panel,
            &PanelContents::default(),
            geometry.cards.len(),
        );
        hit.snap_ratios = geometry.assist.as_ref().map(|a| a.ratios);
        hit.switcher_app = geometry.app_filter;
        hit.switcher_group = geometry.group_filter;
        hit.switcher = Some(std::array::from_fn(|i| {
            geometry.cards.get(i).map_or([0.; 4], |card| card.rect)
        }));
        hit
    }

    #[must_use]
    pub(crate) fn new(panel: Rect, contents: &PanelContents, rows: usize) -> Self {
        let pad = card_pad(panel[2]);
        let bleed = SELECTION_BLEED.min(pad);
        let right = contents.list_right.unwrap_or(panel[0] + panel[2] - pad);
        let items = contents.items.and_then(|[_, y]| {
            (rows > 0 && contents.row_height > 0.0).then_some([
                panel[0] + pad - bleed,
                y,
                (right - panel[0] - pad + 2.0 * bleed).max(0.0),
                contents.row_height
                    * (rows
                        - contents
                            .list_viewport
                            .map_or(0, |view| view.rows.saturating_sub(view.visible_rows))
                            .min(rows)) as f32
                    + 2.0 * TEXT_PAD,
            ])
        });
        Self {
            panel,
            switcher: None,
            snap_ratios: None,
            switcher_app: None,
            switcher_group: None,
            items,
            row_height: contents.row_height,
            rows,
            row_icons: contents.row_icons,
            side_preview: None,
            query_field: contents.query_field,
            query_origin: contents.query_text.map(|p| p[0]),
            query_clear: false,
            footer_buttons: None,
            clipboard_buttons: None,
            timeline: None,
            search_tabs: None,
            quiet_bar: None,
            calendar: None,
            detail_frame: contents.detail_frame,
            scroll_track: contents.scroll_track,
            list_viewport: contents.list_viewport,
            list_clip: contents.list_clip,
        }
    }

    #[must_use]
    pub(crate) fn with_query_clear(mut self, visible: bool) -> Self {
        self.query_clear = visible;
        self
    }

    #[must_use]
    pub(crate) fn with_footer_buttons(mut self, buttons: Option<FooterButtons>) -> Self {
        self.footer_buttons = buttons;
        self
    }

    #[must_use]
    pub(crate) fn with_calendar(
        mut self,
        month: Option<calendar::CalendarGrid>,
        layout: &PanelContents,
    ) -> Self {
        self.calendar = month.zip(layout.items);
        self
    }

    #[must_use]
    pub(crate) fn with_clipboard_buttons(mut self, buttons: Option<ClipboardButtons>) -> Self {
        self.clipboard_buttons = buttons;
        self
    }

    pub(crate) fn with_timeline(mut self, timeline: Option<timeline::PlacedTimeline>) -> Self {
        self.timeline = timeline;
        self
    }

    pub(crate) fn with_search_tabs(mut self, tabs: Option<scopes::PlacedTabs>) -> Self {
        self.search_tabs = tabs;
        self
    }

    #[must_use]
    pub(crate) fn with_quiet_bar(mut self, quiet_bar: Option<notices::QuietBar>) -> Self {
        self.quiet_bar = quiet_bar;
        self
    }

    pub(crate) fn has_preview_buttons(self) -> bool {
        self.footer_buttons
            .is_some_and(|buttons| buttons.kind == FooterKind::Preview)
    }

    /// Attach the side preview's painted frame as a dead zone. Called with
    /// `None` on every frame the preview is not drawn, so the zone never
    /// outlives the pixels it protects.
    #[must_use]
    pub(crate) fn with_side_preview(mut self, frame: Option<Rect>) -> Self {
        self.side_preview = frame;
        self
    }

    pub(crate) fn panel_hit(
        self,
        x: f64,
        y: f64,
        overlay: Option<&crate::backend::api::SystemUiOverlay>,
    ) -> Hit {
        if let Some(bar) = self.quiet_bar
            && let Some((button, _, _)) = bar
                .buttons()
                .find(|(_, _, rect)| contains(*rect, x as f32, y as f32))
        {
            return Hit::Notice(button);
        }
        if let Some(board) = overlay.and_then(|ui| ui.notices()) {
            let (px, py) = (x as f32, y as f32);
            if !contains(self.panel, px, py) {
                return Hit::Outside;
            }
            let Some(frame) = self.detail_frame else {
                return Hit::Panel;
            };
            if let Some(button) = board.button_hit(self.panel, frame, px, py) {
                return Hit::Notice(button);
            }
            if board.confirming {
                return Hit::Panel;
            }
            let hit = self.hit_test(x, y);
            if let Hit::Item(i, _) = hit
                && let Some(row) = board.rows.get(i)
            {
                let right = frame[0] - PickerPanes::GAP;
                if let (Some(clip), Some(view)) = (self.list_clip, self.list_viewport) {
                    let local_y = py - clip[1] - (i as f32 - view.fraction) * self.row_height;
                    if local_y < 2. || local_y >= self.row_height - 2. {
                        return Hit::Panel;
                    }
                }
                if px >= right - 30. {
                    return Hit::Notice(notices::NoticeButton::Read(row.id));
                }
            }
            return hit;
        }
        let Some(grid) = overlay.and_then(|ui| ui.hub()) else {
            return self.hit_test(x, y);
        };
        if self
            .query_field
            .is_some_and(|rect| contains(rect, x as f32, y as f32))
        {
            return self.hit_test(x, y);
        }
        if !contains(self.panel, x as f32, y as f32) {
            return Hit::Outside;
        }
        let Some(items) = self.items else {
            return Hit::Panel;
        };
        let left = self.panel[0] + card_pad(self.panel[2]);
        grid.hit(x as f32 - left, y as f32 - items[1])
            .map_or(Hit::Panel, |(i, offset)| Hit::Item(i, offset))
    }

    #[must_use]
    pub(crate) fn hit_test(self, x: f64, y: f64) -> Hit {
        let x = x as f32;
        let y = y as f32;
        if !contains(self.panel, x, y) {
            return match self.side_preview {
                Some(frame) if contains(frame, x, y) => Hit::Preview,
                _ => Hit::Outside,
            };
        }
        if let Some(ratios) = self.snap_ratios
            && let Some(i) = ratios.iter().position(|&r| contains(r, x, y))
        {
            return Hit::SnapRatio(i as u8);
        }
        if self.switcher_app.is_some_and(|rect| contains(rect, x, y)) {
            return Hit::SwitcherApp;
        }
        if self.switcher_group.is_some_and(|rect| contains(rect, x, y)) {
            return Hit::SwitcherGroup;
        }
        if let Some(cards) = self.switcher {
            return cards
                .iter()
                .position(|&rect| contains(rect, x, y))
                .map_or(Hit::Panel, |i| Hit::Item(i, 0.));
        }
        if let Some((month, [left, top])) = self.calendar {
            return month
                .hit(x - left, y - top)
                .map_or(Hit::Panel, Hit::Calendar);
        }
        if let Some((id, action)) = self.timeline.and_then(|strip| strip.hit(x, y)) {
            return Hit::Timeline(id, action);
        }
        if let Some(tabs) = self.search_tabs
            && let Some(scope) = tabs.hit(x, y)
        {
            return Hit::SearchScope(scope);
        }
        if let Some(buttons) = self.clipboard_buttons
            && let Some(&(.., action)) = buttons
                .targets
                .iter()
                .flatten()
                .find(|(r, _)| contains(*r, x, y))
        {
            return Hit::CopyClipboard(buttons.id, action);
        }
        if let Some(buttons) = self.footer_buttons
            && let Some(hit) = buttons.hit(x, y)
        {
            return hit;
        }
        if self.query_clear
            && self
                .query_field
                .and_then(query_clear_rect)
                .is_some_and(|rect| contains(rect, x, y))
        {
            return Hit::QueryClear;
        }
        let Some(items) = self.items else {
            if let Some(query) = self.query_field {
                if contains(query, x, y) {
                    return Hit::Query;
                }
            }
            return Hit::Panel;
        };
        if let Some(track) = self.scroll_track {
            if contains(track, x, y) {
                let t = ((y - track[1]) / track[3].max(1.0)).clamp(0.0, 1.0);
                return Hit::Scrollbar(t);
            }
        }
        if let Some(query) = self.query_field {
            if contains(query, x, y) {
                return Hit::Query;
            }
        }
        if !contains(items, x, y) {
            return Hit::Panel;
        }
        let row = if let (Some(view), Some(clip)) = (self.list_viewport, self.list_clip) {
            if y < clip[1] {
                return Hit::Panel;
            }
            if y < clip[1] + clip[3] {
                (((y - clip[1]) / self.row_height) + view.fraction)
                    .floor()
                    .max(0.0) as usize
            } else {
                view.rows + ((y - clip[1] - clip[3]) / self.row_height).floor().max(0.0) as usize
            }
        } else {
            ((y - items[1]) / self.row_height).floor().max(0.0) as usize
        };
        // The list texture is drawn at panel_x + PAD plus the icon column; the
        // offset into it is what a row consumer (a slider bar at a known text
        // position) wants. Text-only panels reserve no column, so their offset
        // is unchanged.
        let text_x = x - self.panel[0] - card_pad(self.panel[2]) - self.row_icons;
        if self.list_viewport.is_some() && row >= self.rows {
            return Hit::Panel;
        }
        Hit::Item(row.min(self.rows.saturating_sub(1)), text_x)
    }

    /// Scroll-track fraction for `y`, clamped to `0..=1` even when the
    /// pointer has left the track vertically. `None` when this card has no
    /// overflowing list.
    #[must_use]
    pub(crate) fn scroll_t_at(self, y: f64) -> Option<f32> {
        let track = self.scroll_track?;
        if !(track[3].is_finite() && track[3] > 0.0) {
            return None;
        }
        Some(((y as f32 - track[1]) / track[3]).clamp(0.0, 1.0))
    }

    pub(crate) fn row_height(self) -> Option<f64> {
        (self.row_height.is_finite() && self.row_height > 0.0).then_some(self.row_height as f64)
    }
}

fn contains(rect: Rect, x: f32, y: f32) -> bool {
    rect[2] > 0.0
        && rect[3] > 0.0
        && x >= rect[0]
        && y >= rect[1]
        && x < rect[0] + rect[2]
        && y < rect[1] + rect[3]
}

/// Fixed decisions share the footer band with the ordinary keyboard hint.
/// Each rectangle is used for both painting and pointer dispatch. The band
/// never participates in row selection or fractional list scrolling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FooterKind {
    None,
    Preview,
    Prompt,
    Meeting,
    Pins(crate::backend::api::PinControls),
}

impl FooterKind {
    pub(crate) const GAP: f32 = xbar_core::components::CONTROL_GAP;

    pub(crate) fn for_overlay(overlay: &SystemUiOverlay) -> Self {
        if overlay.locked {
            Self::None
        } else if overlay.password_prompt.is_some() {
            Self::Prompt
        } else if overlay.preview_actions {
            Self::Preview
        } else if matches!(
            overlay.calculator_visual,
            Some(CalculatorVisual::Meeting(_))
        ) && overlay.items.len() == 1
        {
            Self::Meeting
        } else if let Some(controls) = overlay.pin_controls
            && overlay.picker == Some(crate::backend::api::SystemUiPicker::Launcher)
        {
            Self::Pins(controls)
        } else {
            Self::None
        }
    }

    pub(crate) fn count(self) -> usize {
        match self {
            Self::None => 0,
            Self::Preview => PreviewAction::ALL.len(),
            Self::Prompt | Self::Pins(_) => 2,
            Self::Meeting => MeetingAction::ALL.len(),
        }
    }

    pub(crate) fn size(self, labels: [Size; 3]) -> Option<Size> {
        let labels = &labels[..self.count()];
        if labels.is_empty()
            || labels
                .iter()
                .any(|&(w, h)| !(w > 0. && h > 0. && w.is_finite() && h.is_finite()))
        {
            return None;
        }
        let w = labels.iter().map(|s| s.0).fold(0.0, f32::max);
        let h = labels.iter().map(|s| s.1).fold(0.0, f32::max);
        let n = labels.len() as f32;
        Some((
            (n * (w + 16.0) + (n - 1.) * Self::GAP).max(n * 160.0),
            (h + 14.).max(34.),
        ))
    }

    pub(crate) fn layout(
        self,
        card: Rect,
        layout: &PanelContents,
        labels: [Size; 3],
    ) -> Option<FooterButtons> {
        let (_, height) = self.size(labels)?;
        let [left, top] = layout.hint?;
        let pad = left - card[0];
        let n = self.count() as f32;
        let width = (card[2] - 2.0 * pad - (n - 1.) * Self::GAP) / n;
        // A missing or clipped label must never leave a live target behind.
        if !width.is_finite()
            || width < 40.0
            || top + height > card[1] + card[3]
            || labels[..self.count()].iter().any(|s| s.0 + 6.0 > width)
        {
            return None;
        }
        Some(FooterButtons {
            kind: self,
            rects: std::array::from_fn(|i| {
                [left + i as f32 * (width + Self::GAP), top, width, height]
            }),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FooterButtons {
    kind: FooterKind,
    pub(crate) rects: [Rect; 3],
}

impl FooterButtons {
    pub(crate) fn positions(self, labels: [Size; 3]) -> [Option<(f32, f32)>; 3] {
        std::array::from_fn(|i| {
            let [x, y, w, h] = self.rects[i];
            (i < self.kind.count()).then(|| {
                (
                    (x + (w - labels[i].0) * 0.5).round(),
                    (y + (h - labels[i].1) * 0.5).round(),
                )
            })
        })
    }

    fn targets(self) -> impl Iterator<Item = (Rect, Hit)> {
        self.rects
            .into_iter()
            .take(self.kind.count())
            .enumerate()
            .filter_map(move |(i, rect)| {
                let hit = match self.kind {
                    FooterKind::Pins(controls) => Hit::MovePin(controls.moves[i]?),
                    FooterKind::Preview => Hit::PreviewAction(PreviewAction::ALL[i]),
                    FooterKind::Meeting => Hit::Meeting(MeetingAction::ALL[i]),
                    FooterKind::Prompt => {
                        Hit::Prompt([PromptAction::Cancel, PromptAction::Submit][i])
                    }
                    FooterKind::None => unreachable!(),
                };
                Some((rect, hit))
            })
    }

    pub(crate) fn controls(
        self,
        style: &ControlStyle<'_>,
        state: SystemUiButtonState,
    ) -> impl Iterator<Item = Control> {
        self.targets().map(move |(rect, hit)| match hit {
            Hit::PreviewAction(action) => style.preview_button(
                rect,
                action,
                state.interaction(SystemUiButton::Preview(action)),
            ),
            Hit::MovePin(action) => style.choice_button(
                rect,
                false,
                state.interaction(SystemUiButton::MovePin(action)),
            ),
            Hit::Meeting(action) => style.choice_button(
                rect,
                false,
                state.interaction(SystemUiButton::Meeting(action)),
            ),
            Hit::Prompt(action) => style.choice_button(
                rect,
                action == PromptAction::Submit,
                state.interaction(SystemUiButton::Prompt(action)),
            ),
            _ => unreachable!(),
        })
    }

    fn hit(self, x: f32, y: f32) -> Option<Hit> {
        self.targets()
            .find_map(|(rect, hit)| contains(rect, x, y).then_some(hit))
    }
}

/// A control's material is independent of the backend's GL binding.
/// A stroke is an inset one-pixel edge, never an extra input region.
pub(crate) struct Control {
    pub(crate) rect: Rect,
    pub(crate) radius: f32,
    pub(crate) fill: [f32; 4],
    pub(crate) stroke: Option<[f32; 4]>,
}

/// Inset keyboard focus stays separate from the pointer material's outer rim.
pub(crate) struct FocusRing {
    pub(crate) rect: Rect,
    pub(crate) radius: f32,
    pub(crate) width: f32,
    pub(crate) color: [f32; 4],
}

/// Source-over for straight-alpha authored colors before the panel fade.
fn over(source: [f32; 4], destination: [f32; 4]) -> [f32; 4] {
    let alpha = source[3] + destination[3] * (1.0 - source[3]);
    if alpha <= 0.0 {
        return [0.0; 4];
    }
    let mut result = [0.0; 4];
    for channel in 0..3 {
        result[channel] = (source[channel] * source[3]
            + destination[channel] * destination[3] * (1.0 - source[3]))
            / alpha;
    }
    result[3] = alpha;
    result
}

pub(crate) struct ControlStyle<'a> {
    pub(crate) ui: &'a ui_theme::UiPalette,
    pub(crate) accent: [f32; 4],
    pub(crate) opacity: f32,
}

impl ControlStyle<'_> {
    pub(crate) fn preview_button(
        &self,
        rect: Rect,
        action: PreviewAction,
        interaction: xbar_core::components::Interaction,
    ) -> Control {
        self.choice_button(rect, action == PreviewAction::Save, interaction)
    }

    /// Panel choices and preview commands share hover and press feedback.
    pub(crate) fn choice_button(
        &self,
        rect: Rect,
        primary: bool,
        interaction: xbar_core::components::Interaction,
    ) -> Control {
        let fill = query_field_fill(self.ui.field, self.accent, self.ui.selection_alpha, primary);
        let wash = self.interaction_wash(interaction);
        Control {
            rect,
            radius: selection_radius(rect[3]),
            fill: ui_theme::UiPalette::faded(
                wash.map_or(fill, |wash| over(wash, fill)),
                self.opacity,
            ),
            stroke: Some(
                if interaction == xbar_core::components::Interaction::Press {
                    ui_theme::UiPalette::faded(self.accent, self.opacity)
                } else if interaction == xbar_core::components::Interaction::Hover {
                    ui_theme::UiPalette::faded(self.accent, self.opacity * 0.80)
                } else if primary {
                    ui_theme::UiPalette::faded(self.accent, self.opacity * 0.60)
                } else {
                    ui_theme::UiPalette::ink(self.ui.hint_ink, self.opacity * 0.24)
                },
            ),
        }
    }

    pub(crate) fn preview_focus(&self, rect: Rect) -> FocusRing {
        let inset = 3.0;
        FocusRing {
            rect: [
                rect[0] + inset,
                rect[1] + inset,
                rect[2] - 2.0 * inset,
                rect[3] - 2.0 * inset,
            ],
            radius: (selection_radius(rect[3]) - inset).max(1.0),
            width: 2.0,
            color: ui_theme::UiPalette::ink(self.ui.item_ink, self.opacity * 0.95),
        }
    }

    pub(crate) fn list_selection(&self, rect: Rect, focused: bool) -> Control {
        let mut control = self.row(rect, None);
        if !focused {
            control.fill[3] *= 0.45;
            control.stroke = control.stroke.map(|mut color| {
                color[3] *= 0.4;
                color
            });
        }
        control
    }

    fn interaction_wash(
        &self,
        interaction: xbar_core::components::Interaction,
    ) -> Option<[f32; 4]> {
        let ink = self.ui.item_ink;
        let dark = u32::from(ink[0]) + u32::from(ink[1]) + u32::from(ink[2]) > 384;
        xbar_core::shell_palette::ShellPalette::for_dark(dark)
            .button(false, interaction)
            .wash
    }

    pub(crate) fn query_clear(
        &self,
        field: Rect,
        interaction: xbar_core::components::Interaction,
    ) -> Option<Control> {
        let fill = self.interaction_wash(interaction)?;
        let rect = query_clear_rect(field)?;
        Some(Control {
            rect,
            radius: selection_radius(rect[3]),
            fill: ui_theme::UiPalette::faded(fill, self.opacity),
            stroke: Some(ui_theme::UiPalette::ink(
                self.ui.hint_ink,
                self.opacity
                    * if interaction == xbar_core::components::Interaction::Press {
                        0.32
                    } else {
                        0.16
                    },
            )),
        })
    }

    pub(crate) fn field(&self, rect: Rect, selected: bool) -> Control {
        let fill = query_field_fill(
            self.ui.field,
            self.accent,
            self.ui.selection_alpha,
            selected,
        );
        let stroke = if selected {
            ui_theme::UiPalette::faded(self.accent, 0.65 * self.opacity)
        } else {
            ui_theme::UiPalette::ink(self.ui.hint_ink, 0.25 * self.opacity)
        };
        Control {
            rect,
            radius: query_radius(rect[3]),
            fill: ui_theme::UiPalette::faded(fill, self.opacity),
            stroke: Some(stroke),
        }
    }

    /// A hover preview never takes the keyboard selection's outline. Restore
    /// the text padding on roomy rows so adjacent states do not overlap.
    pub(crate) fn row(&self, mut rect: Rect, hover: Option<f32>) -> Control {
        if rect[3] >= 28.0 {
            rect[1] += TEXT_PAD;
            rect[3] -= 2.0 * TEXT_PAD;
        }
        let intensity = self.ui.selection_alpha;
        let tint = |a| {
            let [r, g, b, _] = self.accent;
            [r, g, b, self.opacity * a]
        };
        Control {
            rect,
            radius: selection_radius(rect[3]),
            fill: tint(intensity * hover.map_or(1.0, |p| 0.38 * p)),
            stroke: hover.is_none().then(|| tint((intensity * 1.45).min(0.62))),
        }
    }
}

/// Fill for the search field. A selected field (click-to-replace) wears the
/// same accent wash as the list's selection pill so the two states agree.
#[must_use]
pub(crate) fn query_field_fill(
    field: [f32; 4],
    accent: [f32; 4],
    selection_alpha: f32,
    selected: bool,
) -> [f32; 4] {
    if selected {
        [
            accent[0],
            accent[1],
            accent[2],
            selection_alpha.clamp(0.0, 1.0),
        ]
    } else {
        field
    }
}

/// The size the card wants for `sizes`, before the open/morph spring.
///
/// `width_floor` is the widest this panel has been since it opened; the result
/// never goes under it. Pass `0.0` for a panel that should hug its content —
/// the lock card, which is centred on its own backdrop and has nothing to jitter
/// against.
#[must_use]
pub(crate) fn target_size(sizes: &SectionSizes, screen_w: f32, width_floor: f32) -> Size {
    let content = sizes
        .title
        .0
        .max(sizes.query.0 + 2.0 * QUERY_PAD)
        .max(sizes.items.0 + sizes.row_icons)
        .max(sizes.hint.0)
        .max(MIN_CONTENT_W);
    // Round up to the step before the floor is applied, so a panel that grows
    // by a few pixels a keystroke crosses a step at most once.
    let content = (content / WIDTH_STEP).ceil() * WIDTH_STEP;
    let cap = max_panel_width(screen_w);
    let pad = card_pad(cap);
    let width = (content + 2.0 * pad).max(width_floor).min(cap);

    let mut height = 2.0 * pad + sizes.title.1;
    let query_field_h = sizes.query_field_h();
    if query_field_h > 0.0 {
        height += gap() + query_field_h;
    }
    if sizes.items.1 > 0.0 {
        height += gap() + sizes.items.1;
    }
    if sizes.hint.1 > 0.0 {
        height += gap() + sizes.hint.1;
    }
    (width, height)
}

/// Lay the card's contents out inside `panel`.
///
/// `panel` is the rect actually being drawn, which mid-animation is smaller
/// than [`target_size`] asked for — the contents follow the card as it opens
/// rather than being clipped by it.
#[must_use]
pub(crate) fn visible_section_sizes(
    mut sizes: SectionSizes,
    rows: usize,
    viewport: Option<crate::backend::api::SystemUiListViewport>,
) -> SectionSizes {
    if let Some(view) = viewport.filter(|view| view.rows <= rows && view.visible_rows <= view.rows)
        && rows > 0
    {
        let row_height = ((sizes.items.1 - 2.0 * TEXT_PAD) / rows as f32).max(0.0);
        sizes.items.1 -= view.rows.saturating_sub(view.visible_rows) as f32 * row_height;
    }
    sizes
}

pub(crate) fn clip_rect(rect: Rect, clip: Rect) -> Option<Rect> {
    let x = rect[0].max(clip[0]);
    let y = rect[1].max(clip[1]);
    let w = (rect[0] + rect[2]).min(clip[0] + clip[2]) - x;
    let h = (rect[1] + rect[3]).min(clip[1] + clip[3]) - y;
    (w > 0.0 && h > 0.0).then_some([x, y, w, h])
}

/// Convert the shared top-left geometry into a framebuffer scissor, preserving
/// a caller's damage scissor when one is already active.
pub(crate) fn list_scissor(
    clip: Rect,
    width: u32,
    height: u32,
    previous: Option<[i32; 4]>,
) -> [i32; 4] {
    let x0 = clip[0].floor().max(0.0).min(width as f32) as i32;
    let y0 = clip[1].floor().max(0.0).min(height as f32) as i32;
    let x1 = (clip[0] + clip[2]).ceil().max(x0 as f32).min(width as f32) as i32;
    let y1 = (clip[1] + clip[3]).ceil().max(y0 as f32).min(height as f32) as i32;
    let rect = [
        x0,
        height.min(i32::MAX as u32) as i32 - y1,
        x1 - x0,
        y1 - y0,
    ];
    let Some(prev) = previous else {
        return rect;
    };
    let x = rect[0].max(prev[0]);
    let y = rect[1].max(prev[1]);
    [
        x,
        y,
        (rect[0] + rect[2])
            .min(prev[0] + prev[2])
            .saturating_sub(x)
            .max(0),
        (rect[1] + rect[3])
            .min(prev[1] + prev[3])
            .saturating_sub(y)
            .max(0),
    ]
}

/// Resolve the split once in logical pixels. Text is fitted to these same
/// columns before uploading it. The list keeps its actual row pitch even
/// when a short result set leaves extra space below the final row.
#[derive(Clone, Copy, Default)]
pub(crate) struct PickerPanes {
    split: Option<xbar_core::components::DualPaneLayout>,
    pub(crate) min_height: f32,
}

impl PickerPanes {
    const GAP: f32 = 30.;

    pub(crate) fn new(overlay: &crate::backend::api::SystemUiOverlay, viewport: Rect) -> Self {
        use crate::backend::api::SystemUiPicker;
        if let Some(board) = overlay.notices() {
            let m = board.metrics;
            return Self {
                split: Some(xbar_core::components::DualPaneLayout {
                    list: [0., 0., m.list_width, m.height],
                    preview: Some([m.list_width + Self::GAP, 0., m.detail_width, m.height]),
                }),
                min_height: m.height,
            };
        }
        let calculation = overlay.picker == Some(SystemUiPicker::Calculator)
            && overlay.items.len() == 1
            && overlay.selected == Some(0);
        let ranked = matches!(
            overlay.picker,
            Some(SystemUiPicker::Launcher | SystemUiPicker::Clipboard)
        ) && overlay.scroll.is_some_and(|s| s.total > 0);
        if !(ranked || calculation)
            || overlay.picker_detail.is_none()
            || overlay.locked
            || overlay.preview_actions
            || overlay.query_prompt.is_none()
        {
            return Self::default();
        }
        let config = crate::config::CONFIG.load();
        let size = crate::backend::compositor_font::ui_font_pixel_size(config.system_ui_font());
        let width = (max_content_width(viewport[2]) as f32).min((size * 48.).clamp(864., 1080.));
        let min_height = if calculation {
            (13. * size).ceil().max(208.)
        } else {
            (10.5 * size).ceil().max(184.)
        };
        let available = ListBands {
            title: !overlay.title.is_empty(),
            query: overlay.query.is_some(),
            preview_actions: false,
            hint: !overlay.hint.is_empty(),
        }
        .available_height(viewport[3], size, ui_theme::palette());
        if width < (size * 36.).max(660.) || available < min_height {
            return Self::default();
        }
        // The window can use more vertical space than a launcher icon.
        // Keep the same row pitch and width even if its source disappears.
        let min_height = if overlay.launcher_preview().is_some() {
            min_height.max((22. * size).min(available).floor())
        } else if overlay.picker == Some(SystemUiPicker::Clipboard) {
            // Leave room for a short snippet above two copy actions.
            // Keep the list steady when moving to a different entry type.
            min_height.max((14. * size).min(available).floor())
        } else {
            min_height
        };
        let split = xbar_core::components::DualPaneLayout::compute(
            [0., 0., width, min_height],
            Self::GAP,
            0.54,
        );
        Self {
            split: Some(split),
            min_height,
        }
    }

    pub(crate) fn list_width(self, full: u32) -> u32 {
        self.split.map_or(full, |split| split.list[2] as u32)
    }

    pub(crate) fn detail_width(self) -> Option<f32> {
        self.split?.preview.map(|rect| rect[2])
    }

    pub(crate) fn target_size(self, sizes: &SectionSizes, screen_w: f32, floor: f32) -> Size {
        let Some(width) = self.detail_width() else {
            return target_size(sizes, screen_w, floor);
        };
        let mut target = *sizes;
        target.items.1 = target.items.1.max(self.min_height);
        let width = self.list_width(0) as f32
            + Self::GAP
            + width
            + 2. * card_pad(max_panel_width(screen_w));
        target_size(&target, screen_w, floor.max(width))
    }

    pub(crate) fn layout(
        self,
        card: Rect,
        sizes: &SectionSizes,
        overlay: &crate::backend::api::SystemUiOverlay,
        selected: Option<usize>,
    ) -> PanelContents {
        let mut layout = contents_scrolled(
            card,
            sizes,
            overlay.items.len(),
            selected,
            overlay.scroll.map(|s| Scroll {
                first: s.first,
                visible: s.visible,
                total: s.total,
            }),
            overlay.list_viewport,
        )
        .with_scroll_drag_t(overlay.scroll_drag_t);
        if let Some(month) = overlay.calendar
            && let Some([x, y]) = layout.items
            && (x + month.width > card[0] + card[2] || y + month.height() > card[1] + card[3])
        {
            layout.items = None;
            layout.hint = None;
            layout.divider = None;
        }
        if let Some(grid) = overlay.hub()
            && let Some(origin) = layout.items
        {
            // Suppress pixels and hits together while the opening spring is
            // still smaller than the pre-fitted grid.
            if origin[0] + grid.size[0] > card[0] + card[2]
                || origin[1] + grid.size[1] > card[1] + card[3]
            {
                layout.items = None;
                layout.selection = None;
                layout.divider = None;
                layout.hint = None;
            } else {
                layout.selection = selected
                    .and_then(|index| grid.tiles.get(index))
                    .map(|tile| tile.position(origin));
            }
            return layout;
        }
        let (Some(width), Some([_, top])) = (self.detail_width(), layout.items) else {
            return layout;
        };
        let visible = visible_section_sizes(*sizes, overlay.items.len(), overlay.list_viewport);
        let height = visible.items.1.max(self.min_height);
        let extra = height - visible.items.1;
        if let Some(hint) = &mut layout.hint {
            hint[1] += extra;
        }
        if let Some(divider) = &mut layout.divider {
            divider[1] += extra;
        }

        // During the opening spring the frame can be smaller than its
        // target. Never paint the preview over a row or the footer.
        let [x, y, w, h] = card;
        let pad = card_pad(w);
        // A wide query can grow the card's retained width. Give any
        // surplus to the list so the detail stays against the right inset.
        let list_w = (w - 2. * pad - width - Self::GAP).max(self.list_width(0) as f32);
        let right = (x + pad + list_w).min(x + w - pad);
        layout.list_right = Some(right);
        let edge = right + SELECTION_BLEED.min(pad);
        for rect in [
            &mut layout.selection,
            &mut layout.list_clip,
            &mut layout.fixed_items_clip,
        ]
        .into_iter()
        .flatten()
        {
            rect[2] = rect[2].min((edge - rect[0]).max(0.));
        }
        for track in [&mut layout.scroll_track, &mut layout.scroll_thumb]
            .into_iter()
            .flatten()
        {
            track[0] = track[0].min(edge + 6.);
        }
        let left = right + Self::GAP;
        if left + width <= x + w - pad + 1. && top + height <= y + h {
            layout.detail_frame = Some([left, top, width, height]);
        }
        layout
    }
}

pub(crate) fn contents_scrolled(
    panel: Rect,
    sizes: &SectionSizes,
    rows: usize,
    selected: Option<usize>,
    scroll: Option<Scroll>,
    viewport: Option<crate::backend::api::SystemUiListViewport>,
) -> PanelContents {
    let Some(mut view) =
        viewport.filter(|view| view.rows <= rows && view.visible_rows <= view.rows && rows > 0)
    else {
        return contents(panel, sizes, rows, selected, scroll);
    };
    view.fraction = if view.fraction.is_finite() {
        view.fraction.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let visible_sizes = visible_section_sizes(*sizes, rows, Some(view));
    let physical_rows = rows - view.rows.saturating_sub(view.visible_rows);
    let mut out = contents(panel, &visible_sizes, physical_rows, None, scroll);
    let Some(origin) = out.items else {
        return out;
    };
    let row_h = ((sizes.items.1 - 2.0 * TEXT_PAD) / rows as f32).max(0.0);
    out.row_height = row_h;
    out.list_viewport = Some(view);
    let pad = card_pad(panel[2]);
    let bleed = SELECTION_BLEED.min(pad);
    let list_clip = [
        panel[0] + pad - bleed,
        origin[1] + TEXT_PAD,
        (panel[2] - 2.0 * pad + 2.0 * bleed).max(0.0),
        view.visible_rows as f32 * row_h,
    ];
    out.list_clip = Some(clip_rect(list_clip, panel).unwrap_or([0.0; 4]));
    let fixed_rows = rows - view.rows;
    if fixed_rows > 0 {
        out.fixed_items_clip = Some(
            clip_rect(
                [
                    list_clip[0],
                    list_clip[1] + list_clip[3],
                    list_clip[2],
                    fixed_rows as f32 * row_h + TEXT_PAD,
                ],
                panel,
            )
            .unwrap_or([0.0; 4]),
        );
    }
    if let Some(row) = selected.filter(|row| *row < rows)
        && let Some((item_origin, clip)) = out.row_origin(row)
    {
        let rect = [
            list_clip[0],
            item_origin[1] + row as f32 * row_h,
            list_clip[2],
            row_h + 2.0 * TEXT_PAD,
        ];
        out.selection = clip.and_then(|clip| clip_rect(rect, clip));
    }
    if let (Some(scroll), Some(mut track)) = (scroll, out.scroll_track) {
        track[1] = list_clip[1];
        track[3] = list_clip[3];
        let thumb_h = ((scroll.visible as f32 / scroll.total.max(1) as f32) * track[3])
            .max(SCROLLBAR_MIN_THUMB.min(track[3]))
            .min(track[3]);
        let last = scroll.total.saturating_sub(scroll.visible).max(1) as f32;
        let position = (scroll.first as f32 + view.fraction) / last;
        out.scroll_track = Some(track);
        out.scroll_thumb = Some(scroll_thumb_at(
            track,
            [track[0], track[1], track[2], thumb_h],
            position,
        ));
    }
    out
}

pub(crate) fn contents(
    panel: Rect,
    sizes: &SectionSizes,
    rows: usize,
    selected: Option<usize>,
    scroll: Option<Scroll>,
) -> PanelContents {
    let [x, y, panel_w, panel_h] = panel;
    let pad = card_pad(panel_w);
    let gap = stack_gap(panel_h);
    let bleed = SELECTION_BLEED.min(pad);
    let inner_w = (panel_w - 2.0 * pad).max(0.0);
    let qpad = query_inset(inner_w);
    let mut out = PanelContents {
        title: [x + pad, y + pad],
        ..PanelContents::default()
    };

    let mut cy = y + pad + sizes.title.1;

    let query_field_h = sizes.query_field_h();
    if query_field_h > 0.0 {
        cy += gap;
        out.query_field = Some([x + pad, cy, inner_w, query_field_h]);
        out.query_text = Some([
            x + pad + qpad,
            cy + QUERY_TEXT_LEAD.min(query_field_h * 0.35).max(1.0),
        ]);
        cy += query_field_h;
    }

    let items_h = sizes.items.1;
    if items_h > 0.0 {
        cy += gap;
        let items_y = cy;
        // The icon column sits between the card's padding and the text; the
        // whole block moves right by the reserved slot, so a panel without
        // icons (slot 0.0) lays out exactly as before.
        out.items = Some([x + pad + sizes.row_icons, items_y]);
        out.row_icons = sizes.row_icons;
        if rows > 0 {
            // The list is one texture, so a row's height is only recoverable
            // from the block: the rasterizer padded it once, top and bottom.
            let row_h = (items_h - 2.0 * TEXT_PAD) / rows as f32;
            out.row_height = row_h;
            if let Some(sel) = selected.filter(|sel| *sel < rows) {
                out.selection = Some([
                    x + pad - bleed,
                    items_y + sel as f32 * row_h,
                    inner_w + 2.0 * bleed,
                    row_h + 2.0 * TEXT_PAD,
                ]);
            }
        }
        if let Some(scroll) = scroll.filter(Scroll::overflows) {
            // Centred in the right-hand padding, clear of the selection pill's
            // bleed, so the list itself keeps its full width.
            let sbw = scrollbar_w(pad);
            let track_x = x + panel_w - pad * 0.5 - sbw * 0.5;
            let track = [track_x, items_y, sbw, items_h];
            let span = (scroll.visible as f32 / scroll.total as f32) * items_h;
            let min_thumb = if items_h < 2.0 * SCROLLBAR_MIN_THUMB {
                SCROLLBAR_MIN_THUMB.min(items_h * 0.4).max(6.0).min(items_h)
            } else {
                SCROLLBAR_MIN_THUMB.min(items_h)
            };
            let thumb_h = span.clamp(min_thumb, items_h);
            let last = scroll.total.saturating_sub(scroll.visible).max(1) as f32;
            let progress = (scroll.first as f32 / last).clamp(0.0, 1.0);
            out.scroll_track = Some(track);
            out.scroll_thumb = Some([
                track_x,
                items_y + progress * (items_h - thumb_h),
                sbw,
                thumb_h,
            ]);
        }
        cy += items_h;
    }

    if sizes.hint.1 > 0.0 {
        cy += gap;
        out.hint = Some([x + pad, cy]);
        // A rule only where there is a list to separate the footer *from*.
        // On a card that is title-and-hint alone it would just be a line.
        if items_h > 0.0 {
            out.divider = Some([x + pad, cy - gap * 0.5, inner_w, DIVIDER_H]);
        }
    }

    out
}

fn preview_edge(vw: f32, vh: f32) -> f32 {
    let cap = vw.min(vh);
    if cap.is_finite() && cap > 0.0 && cap < 8.0 * PREVIEW_EDGE {
        PREVIEW_EDGE.min(cap * 0.04).max(4.0)
    } else {
        PREVIEW_EDGE
    }
}

fn preview_gap(remain: f32) -> f32 {
    if remain.is_finite() && remain > 0.0 && remain < PREVIEW_GAP + PREVIEW_MIN_W + PREVIEW_EDGE {
        PREVIEW_GAP.min(remain * 0.08).max(4.0)
    } else {
        PREVIEW_GAP
    }
}

fn preview_min_w(vw: f32) -> f32 {
    if vw.is_finite() && vw > 0.0 && vw < 4.0 * PREVIEW_MIN_W {
        PREVIEW_MIN_W.min(vw * 0.25).max(8.0)
    } else {
        PREVIEW_MIN_W
    }
}

fn preview_min_h(vh: f32) -> f32 {
    if vh.is_finite() && vh > 0.0 && vh < 4.0 * PREVIEW_MIN_H {
        PREVIEW_MIN_H.min(vh * 0.25).max(8.0)
    } else {
        PREVIEW_MIN_H
    }
}

/// The frame the wallpaper picker's side preview occupies, if it fits.
///
/// The card is content-sized and docked under the bar, so the open desktop
/// beside it — never below it, where the footer's height depends on the list
/// — is where the preview goes: right of the card by [`PREVIEW_GAP`], or left
/// when a right-edge bar leaves more usable space there,
/// vertically centered on the card, capped at [`PREVIEW_MAX_W`] ×
/// [`PREVIEW_MAX_H`] and clamped inside the viewport. The frame does not
/// depend on the highlighted image's aspect, so browsing a mixed directory
/// never resizes the surface under the user — only the letterboxed image
/// inside it moves. `None` when the remaining gap would be a sliver, which
/// is how a narrow output simply keeps the text-only picker.
///
/// Everything the preview needs follows from the card rect actually being
/// painted this frame, so mid-spring the preview tracks the card exactly the
/// way its contents do — and the same rect is the hit-test dead zone.
#[must_use]
pub(crate) fn side_preview_frame(panel: Rect, viewport: [f32; 4]) -> Option<Rect> {
    let [vx, vy, vw, vh] = viewport;
    let edge = preview_edge(vw, vh);
    let right_space = (vx + vw - (panel[0] + panel[2])).max(0.0);
    let right_gap = preview_gap(right_space);
    let right_width = (right_space - edge - right_gap).min(PREVIEW_MAX_W);
    let (x, w) = if right_width >= preview_min_w(vw) {
        (panel[0] + panel[2] + right_gap, right_width)
    } else {
        // A right-edge bar opens its picker toward the left. Put the image
        // preview on the roomy side too, without covering either the bar or
        // the list's click targets.
        let left_space = (panel[0] - vx).max(0.0);
        let left_gap = preview_gap(left_space);
        let width = (left_space - edge - left_gap).min(PREVIEW_MAX_W);
        (panel[0] - left_gap - width, width)
    };
    // Shrink both dimensions with the available strip. A narrow side
    // preview should keep the desktop frame's stable 4:3 proportions.
    let h = (vh - 2.0 * edge).min((w * PREVIEW_MAX_H / PREVIEW_MAX_W).max(preview_min_h(vh)));
    if w < preview_min_w(vw) || h < preview_min_h(vh) {
        return None;
    }
    let centered_y = panel[1] + (panel[3] - h) * 0.5;
    let lo = vy + edge;
    let hi = (vy + vh - edge - h).max(lo);
    let y = centered_y.clamp(lo, hi);
    Some([x, y, w, h])
}

/// The square one row's icon letterboxes into: left of the (already shifted)
/// items text by the actual icon slot, vertically centred in its row. The row
/// height comes from the painted layout, so the column tracks the same rows
/// the selection pill covers. A row shorter than the slot — a very small
/// panel font — shrinks the frame rather than bleeding into the next row.
#[must_use]
pub(crate) fn row_icon_frame(items: [f32; 2], row_height: f32, row: usize, slot: f32) -> Rect {
    // The layout's actual icon slot can shrink on a narrow output. Origins
    // remain in global coordinates, including monitors left of the origin.
    let slot = if slot.is_finite() { slot.max(0.0) } else { 0.0 };
    let edge = ROW_ICON_PX
        .min((row_height - 2.0 * ROW_ICON_PAD_Y).max(0.0))
        .min(slot);
    [
        items[0] - slot,
        items[1] + row as f32 * row_height + (row_height - edge) * 0.5,
        edge,
        edge,
    ]
}

/// The image inside `frame`: aspect-preserved, centered, never upscaled past
/// the decoded size (a tiny source stays tiny rather than blurring up).
/// `None` for a degenerate frame or image, which is how a zero-sized decode
/// draws nothing.
#[must_use]
pub(crate) fn letterbox(frame: Rect, img_w: f32, img_h: f32) -> Option<Rect> {
    if ![frame[2], frame[3], img_w, img_h]
        .into_iter()
        .all(|v| v.is_finite() && v > 0.0)
    {
        return None;
    }
    let scale = (frame[2] / img_w).min(frame[3] / img_h).min(1.0);
    let w = (img_w * scale).min(frame[2]).max(0.0);
    let h = (img_h * scale).min(frame[3]).max(0.0);
    Some([
        frame[0] + (frame[2] - w) * 0.5,
        frame[1] + (frame[3] - h) * 0.5,
        w,
        h,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_lists_clip_guard_rows_and_keep_status_rows_fixed() {
        let view = crate::backend::api::SystemUiListViewport {
            rows: 4,
            visible_rows: 3,
            fraction: 0.25,
        };
        let sizes = sizes((160.0, 30.0), (100.0, 20.0), (220.0, 124.0), (150.0, 20.0));
        let visible = visible_section_sizes(sizes, 6, Some(view));
        assert_eq!(visible.items.1, 104.0);
        let rect = [100.0, 100.0, 400.0, 500.0];
        let layout = contents_scrolled(
            rect,
            &sizes,
            6,
            Some(0),
            Some(Scroll {
                first: 5,
                visible: 3,
                total: 20,
            }),
            Some(view),
        );
        assert_eq!(layout.row_height, 20.0);
        let base = layout.items.unwrap();
        let clip = layout.list_clip.unwrap();
        let passes = layout.texture_passes();
        assert_eq!(passes.len(), 2);
        assert_eq!(passes[0].0[1], base[1] - 5.0);
        assert_eq!(passes[1].0[1], base[1] - 20.0);
        assert_eq!(clip[3], 60.0);
        assert_eq!(layout.fixed_items_clip.unwrap()[1], clip[1] + clip[3]);
        let selection = layout.selection.unwrap();
        assert!(selection[1] >= clip[1] && selection[1] + selection[3] <= clip[1] + clip[3]);
        let hit = HitGeometry::new(rect, &layout, 6);
        let x = (base[0] + 8.0) as f64;
        assert!(matches!(
            hit.hit_test(x, (clip[1] + 1.0) as f64),
            Hit::Item(0, _)
        ));
        assert!(matches!(
            hit.hit_test(x, (clip[1] + 16.0) as f64),
            Hit::Item(1, _)
        ));
        assert!(matches!(
            hit.hit_test(x, (clip[1] + 59.0) as f64),
            Hit::Item(3, _)
        ));
        assert!(matches!(
            hit.hit_test(x, (clip[1] + 61.0) as f64),
            Hit::Item(4, _)
        ));
        assert_eq!(hit.row_height(), Some(20.0));
    }

    #[test]
    fn fractional_list_scissor_preserves_the_existing_damage_clip() {
        assert_eq!(
            list_scissor([10.0, 20.0, 100.0, 40.0], 200, 100, None),
            [10, 40, 100, 40]
        );
        assert_eq!(
            list_scissor([10.0, 20.0, 100.0, 40.0], 200, 100, Some([20, 45, 60, 20])),
            [20, 45, 60, 20]
        );
        let outside = list_scissor([-100.0, -100.0, 20.0, 20.0], 200, 100, None);
        assert_eq!(outside[2] * outside[3], 0);
    }

    fn sizes(title: Size, query: Size, items: Size, hint: Size) -> SectionSizes {
        SectionSizes {
            title,
            query,
            items,
            hint,
            row_icons: 0.0,
        }
    }

    const SCREEN_W: f32 = 2560.0;

    #[test]
    fn a_narrow_panel_still_gets_a_usable_column() {
        let (w, _) = target_size(
            &sizes((40.0, 24.0), (0.0, 0.0), (0.0, 0.0), (0.0, 0.0)),
            SCREEN_W,
            0.0,
        );
        assert_eq!(w, MIN_CONTENT_W + 2.0 * pad());
    }

    #[test]
    fn the_card_never_narrows_while_a_panel_is_open() {
        // The launcher re-measures its list on every keystroke. Tracking that
        // width would resize the card under the user's typing, so the caller's
        // floor wins and the step absorbs what is left.
        let wide = sizes((40.0, 24.0), (200.0, 22.0), (980.0, 300.0), (300.0, 20.0));
        let (opened, _) = target_size(&wide, SCREEN_W, 0.0);

        let narrowed = sizes((40.0, 24.0), (200.0, 22.0), (120.0, 26.0), (300.0, 20.0));
        let (after, _) = target_size(&narrowed, SCREEN_W, opened);
        assert_eq!(after, opened, "the card shrank under the typing");
    }

    #[test]
    fn the_content_column_moves_in_steps_rather_than_pixels() {
        // Quantisation cannot stop a width change, only make it rare: the
        // column is a whole number of steps, so a step's worth of growth
        // crosses at most one boundary. The no-shrink floor is what keeps a
        // live launcher still; this is what keeps its first frames still.
        let widths: Vec<f32> = (0..=WIDTH_STEP as usize)
            .map(|i| {
                let s = sizes(
                    (40.0, 24.0),
                    (0.0, 0.0),
                    (700.0 + i as f32, 300.0),
                    (0.0, 0.0),
                );
                target_size(&s, SCREEN_W, 0.0).0
            })
            .collect();
        for w in &widths {
            assert_eq!(
                (w - 2.0 * pad()) % WIDTH_STEP,
                0.0,
                "{w} is not a whole step"
            );
        }
        let changes = widths.windows(2).filter(|pair| pair[0] != pair[1]).count();
        assert!(
            changes <= 1,
            "a step of growth resized the card {changes} times"
        );
    }

    #[test]
    fn the_card_stays_off_the_screen_edges() {
        let huge = sizes((4000.0, 24.0), (0.0, 0.0), (4000.0, 300.0), (0.0, 0.0));
        let (w, _) = target_size(&huge, 1280.0, 0.0);
        assert_eq!(w, 1280.0 - SCREEN_MARGIN);

        // ... and a floor from a wider panel cannot push it back over them.
        let (w, _) = target_size(&huge, 1280.0, 5000.0);
        assert_eq!(w, 1280.0 - SCREEN_MARGIN);
    }

    #[test]
    fn a_narrow_output_wins_over_the_desktop_width_floor() {
        let huge = sizes(
            (4000.0, 24.0),
            (4000.0, 22.0),
            (4000.0, 300.0),
            (4000.0, 20.0),
        );
        for screen_w in [240.0, 320.0, 800.0] {
            let (w, _) = target_size(&huge, screen_w, 5000.0);
            assert_eq!(w, max_panel_width(screen_w));
            assert!(w <= screen_w, "{w} overflowed a {screen_w} px output");
            assert_eq!(
                max_content_width(screen_w),
                (w - 2.0 * card_pad(w)).max(0.0).floor() as u32
            );
        }
    }

    #[test]
    fn the_query_budget_accounts_for_both_field_insets() {
        for screen_w in [240.0, 320.0, 800.0, SCREEN_W] {
            assert_eq!(
                query_text_width(max_content_width(screen_w)),
                max_content_width(screen_w).saturating_sub(24)
            );
        }
    }

    #[test]
    fn widening_a_compact_output_never_shrinks_the_card_or_query_budget() {
        let s = sizes((40., 24.), (400., 22.), (0., 0.), (0., 0.));
        let mut previous = (0., 0);
        for quarter in 4..=1600 {
            let screen = quarter as f32 * 0.25;
            let (width, height) = target_size(&s, screen, 0.);
            let budget = query_text_width(max_content_width(screen));
            assert!(width >= previous.0 && budget >= previous.1, "{screen}");
            assert!(width <= screen);
            if screen >= 320. {
                assert_eq!(width, screen - SCREEN_MARGIN);
            }
            let layout = contents([0., 0., width, height], &s, 0, None, None);
            let [x, _, w, _] = layout.query_field.unwrap();
            let left = layout.query_text.unwrap()[0];
            assert!(left >= x && left + budget as f32 <= x + w - (left - x) + 0.001);
            previous = (width, budget);
        }
    }

    #[test]
    fn absent_sections_cost_no_height() {
        let full = sizes((40.0, 24.0), (200.0, 22.0), (300.0, 260.0), (300.0, 20.0));
        let (_, tall) = target_size(&full, SCREEN_W, 0.0);
        let bare = sizes((40.0, 24.0), (0.0, 0.0), (0.0, 0.0), (0.0, 0.0));
        let (_, short) = target_size(&bare, SCREEN_W, 0.0);

        assert_eq!(short, 2.0 * pad() + 24.0);
        assert_eq!(
            tall,
            short + gap() + (22.0 + QUERY_LEAD) + gap() + 260.0 + gap() + 20.0
        );
    }

    #[test]
    fn the_bands_stack_in_order_and_end_inside_the_card() {
        let s = sizes((40.0, 24.0), (200.0, 22.0), (300.0, 260.0), (300.0, 20.0));
        let (w, h) = target_size(&s, SCREEN_W, 0.0);
        let panel = [100.0, 50.0, w, h];
        let c = contents(panel, &s, 10, Some(3), None);

        assert_eq!(c.title, [100.0 + pad(), 50.0 + pad()]);
        let field = c.query_field.unwrap();
        let items = c.items.unwrap();
        let hint = c.hint.unwrap();
        assert!(field[1] > c.title[1] + s.title.1);
        assert!(items[1] > field[1] + field[3]);
        assert!(hint[1] > items[1] + s.items.1);
        // The footer's own text must still sit inside the card, with the
        // bottom padding under it.
        assert!(hint[1] + s.hint.1 <= 50.0 + h);

        // Everything is inset by the same padding.
        for left in [c.title[0], field[0], items[0], hint[0]] {
            assert_eq!(left, 100.0 + pad());
        }
        assert_eq!(field[2], w - 2.0 * pad());
    }

    #[test]
    fn the_selection_pill_covers_exactly_one_row() {
        let s = sizes((40.0, 24.0), (0.0, 0.0), (300.0, 204.0), (0.0, 0.0));
        let panel = [0.0, 0.0, 600.0, 400.0];
        let rows = 10;
        let items_y = contents(panel, &s, rows, None, None).items.unwrap()[1];
        let row_h = (204.0 - 2.0 * TEXT_PAD) / rows as f32;

        for sel in 0..rows {
            let pill = contents(panel, &s, rows, Some(sel), None)
                .selection
                .unwrap();
            assert!(
                (pill[1] - (items_y + sel as f32 * row_h)).abs() < 0.001,
                "row {sel}"
            );
            assert!((pill[3] - (row_h + 2.0 * TEXT_PAD)).abs() < 0.001);
            // Wider than the text block on both sides, so the highlight reads
            // as a row of the card.
            assert_eq!(pill[0], pad() - SELECTION_BLEED);
            assert_eq!(pill[2], 600.0 - 2.0 * pad() + 2.0 * SELECTION_BLEED);
        }
    }

    #[test]
    fn a_selection_past_the_end_draws_no_pill() {
        let s = sizes((40.0, 24.0), (0.0, 0.0), (300.0, 204.0), (0.0, 0.0));
        let panel = [0.0, 0.0, 600.0, 400.0];
        assert!(contents(panel, &s, 4, Some(4), None).selection.is_none());
        assert!(contents(panel, &s, 0, Some(0), None).selection.is_none());
        assert!(contents(panel, &s, 4, None, None).selection.is_none());
    }

    #[test]
    fn the_footer_rule_only_appears_between_a_list_and_a_hint() {
        let panel = [0.0, 0.0, 600.0, 400.0];
        let both = sizes((40.0, 24.0), (0.0, 0.0), (300.0, 204.0), (300.0, 20.0));
        let rule = contents(panel, &both, 8, None, None).divider.unwrap();
        let hint = contents(panel, &both, 8, None, None).hint.unwrap();
        assert!(rule[1] < hint[1] && rule[1] > hint[1] - gap());
        assert_eq!(rule[2], 600.0 - 2.0 * pad());
        assert_eq!(rule[3], DIVIDER_H);

        let hint_only = sizes((40.0, 24.0), (0.0, 0.0), (0.0, 0.0), (300.0, 20.0));
        assert!(contents(panel, &hint_only, 0, None, None).divider.is_none());
        let list_only = sizes((40.0, 24.0), (0.0, 0.0), (300.0, 204.0), (0.0, 0.0));
        assert!(contents(panel, &list_only, 8, None, None).divider.is_none());
    }

    #[test]
    fn a_list_that_fits_shows_no_scroll_indicator() {
        let s = sizes((40.0, 24.0), (0.0, 0.0), (300.0, 204.0), (0.0, 0.0));
        let panel = [0.0, 0.0, 600.0, 400.0];
        for scroll in [
            Scroll {
                first: 0,
                visible: 12,
                total: 12,
            },
            Scroll {
                first: 0,
                visible: 12,
                total: 3,
            },
            Scroll {
                first: 0,
                visible: 0,
                total: 40,
            },
        ] {
            let c = contents(panel, &s, 12, None, Some(scroll));
            assert!(c.scroll_track.is_none(), "{scroll:?}");
            assert!(c.scroll_thumb.is_none());
        }
    }

    #[test]
    fn the_scroll_thumb_travels_the_track_and_stays_on_it() {
        let s = sizes((40.0, 24.0), (0.0, 0.0), (300.0, 240.0), (0.0, 0.0));
        let panel = [0.0, 0.0, 600.0, 400.0];
        let at = |first| {
            contents(
                panel,
                &s,
                12,
                None,
                Some(Scroll {
                    first,
                    visible: 12,
                    total: 60,
                }),
            )
        };

        let track = at(0).scroll_track.unwrap();
        assert_eq!(track[2], SCROLLBAR_W);
        // In the right-hand padding, clear of the pill that bleeds into it.
        assert!(track[0] > 600.0 - pad() + SELECTION_BLEED);
        assert!(track[0] + SCROLLBAR_W < 600.0);

        let top = at(0).scroll_thumb.unwrap();
        let bottom = at(48).scroll_thumb.unwrap();
        assert_eq!(top[1], track[1], "thumb does not start at the top");
        assert!(
            (bottom[1] + bottom[3] - (track[1] + track[3])).abs() < 0.001,
            "thumb does not reach the bottom"
        );
        assert!(top[3] < track[3] && top[3] >= SCROLLBAR_MIN_THUMB);

        // Monotonic, and never off the end of the track.
        let mut previous = f32::MIN;
        for first in 0..=48 {
            let thumb = at(first).scroll_thumb.unwrap();
            assert!(thumb[1] >= previous - 0.001, "went backwards at {first}");
            assert!(thumb[1] >= track[1] - 0.001);
            assert!(thumb[1] + thumb[3] <= track[1] + track[3] + 0.001);
            previous = thumb[1];
        }
    }

    #[test]
    fn a_very_long_list_keeps_a_grabbable_thumb() {
        let s = sizes((40.0, 24.0), (0.0, 0.0), (300.0, 240.0), (0.0, 0.0));
        let panel = [0.0, 0.0, 600.0, 400.0];
        let thumb = contents(
            panel,
            &s,
            12,
            None,
            Some(Scroll {
                first: 0,
                visible: 2,
                total: 4000,
            }),
        )
        .scroll_thumb
        .unwrap();
        assert_eq!(thumb[3], SCROLLBAR_MIN_THUMB);
    }

    #[test]
    fn a_short_list_keeps_a_thumb_that_fits_the_track() {
        let s = sizes((40.0, 24.0), (0.0, 0.0), (300.0, 24.0), (0.0, 0.0));
        let panel = [0.0, 0.0, 600.0, 80.0];
        let layout = contents(
            panel,
            &s,
            2,
            None,
            Some(Scroll {
                first: 0,
                visible: 1,
                total: 20,
            }),
        );
        let track = layout.scroll_track.unwrap();
        let thumb = layout.scroll_thumb.unwrap();
        assert!(thumb[3] < SCROLLBAR_MIN_THUMB);
        assert!(thumb[3] >= 6.0);
        assert!(thumb[3] <= track[3] + 0.001);
    }

    #[test]
    fn a_tiny_query_texture_tightens_the_field_lead() {
        let tight = sizes((40.0, 24.0), (80.0, 10.0), (0.0, 0.0), (0.0, 0.0));
        let (_, h) = target_size(&tight, SCREEN_W, 0.0);
        let natural = sizes((40.0, 24.0), (80.0, 22.0), (0.0, 0.0), (0.0, 0.0));
        let (_, natural_h) = target_size(&natural, SCREEN_W, 0.0);
        assert!(h < natural_h);
        assert!(h > 2.0 * pad() + 24.0);
        let (w, _) = target_size(&tight, SCREEN_W, 0.0);
        let c = contents([0.0, 0.0, w, h], &tight, 0, None, None);
        let field = c.query_field.unwrap();
        let text = c.query_text.unwrap();
        assert!(text[1] > field[1]);
        assert!(text[1] < field[1] + field[3]);
        assert!(text[1] - field[1] < QUERY_TEXT_LEAD);
    }

    #[test]
    fn query_and_selection_radii_shrink_on_short_rows() {
        assert_eq!(query_radius(38.0), QUERY_RADIUS);
        assert!(query_radius(12.0) < QUERY_RADIUS);
        assert!(query_radius(12.0) >= 2.0);
        assert_eq!(selection_radius(28.0), SELECTION_RADIUS);
        assert!(selection_radius(10.0) < SELECTION_RADIUS);
        assert_eq!(scrollbar_w(30.0), SCROLLBAR_W);
        assert!(scrollbar_w(8.0) < SCROLLBAR_W);
        assert_eq!(preview_radius(200.0, 160.0), PREVIEW_RADIUS);
        assert!(preview_radius(24.0, 24.0) < PREVIEW_RADIUS);
        assert!(preview_radius(24.0, 24.0) >= 2.0);
    }

    #[test]
    fn a_card_still_springing_open_lays_its_contents_out_inside_itself() {
        // Mid-open the card is narrower than its target. The contents follow
        // it, so nothing is drawn where the card is not yet.
        let s = sizes((40.0, 24.0), (200.0, 22.0), (300.0, 204.0), (300.0, 20.0));
        let (w, h) = target_size(&s, SCREEN_W, 0.0);
        let seed = [0.0, 0.0, w * 0.3, h * 0.3];
        let c = contents(seed, &s, 8, Some(0), None);
        let field = c.query_field.unwrap();
        assert!(field[0] + field[2] <= seed[2]);
        assert_eq!(field[2], (seed[2] - 2.0 * card_pad(seed[2])).max(0.0));
    }

    #[test]
    fn a_card_narrower_than_its_own_padding_produces_no_negative_widths() {
        let s = sizes((40.0, 24.0), (200.0, 22.0), (300.0, 204.0), (300.0, 20.0));
        let c = contents(
            [0.0, 0.0, 4.0, 4.0],
            &s,
            8,
            Some(1),
            Some(Scroll {
                first: 1,
                visible: 4,
                total: 40,
            }),
        );
        assert_eq!(
            c.query_field.unwrap()[2],
            (4.0 - 2.0 * card_pad(4.0)).max(0.0)
        );
        assert!(c.selection.unwrap()[2] >= 0.0);
        assert!(c.divider.unwrap()[2] >= 0.0);
    }

    #[test]
    fn hit_testing_uses_the_rows_that_were_actually_painted() {
        let s = sizes((40.0, 24.0), (0.0, 0.0), (300.0, 204.0), (0.0, 0.0));
        let panel = [100.0, 50.0, 600.0, 400.0];
        let contents = contents(panel, &s, 10, Some(3), None);
        let hit = HitGeometry::new(panel, &contents, 10);
        let items_y = contents.items.unwrap()[1];

        assert_eq!(
            hit.hit_test((100.0 + pad()) as f64, items_y as f64 + 1.0),
            Hit::Item(0, 0.0)
        );
        assert_eq!(
            hit.hit_test(
                (100.0 + pad()) as f64,
                items_y as f64 + contents.row_height as f64 * 6.5
            ),
            Hit::Item(6, 0.0)
        );
        assert_eq!(hit.hit_test(101.0, items_y as f64), Hit::Panel);
        assert_eq!(hit.hit_test(99.0, 100.0), Hit::Outside);
        assert_eq!(hit.hit_test(700.0, 100.0), Hit::Outside);
    }

    #[test]
    fn hit_testing_names_the_query_field_and_scrollbar() {
        let s = sizes((40.0, 24.0), (200.0, 22.0), (300.0, 204.0), (40.0, 18.0));
        let panel = [100.0, 50.0, 600.0, 500.0];
        let contents = contents(
            panel,
            &s,
            4,
            Some(0),
            Some(Scroll {
                first: 0,
                visible: 4,
                total: 20,
            }),
        );
        let hit = HitGeometry::new(panel, &contents, 4);
        let query = contents.query_field.expect("query field");
        assert_eq!(
            hit.hit_test((query[0] + 4.0) as f64, (query[1] + 4.0) as f64),
            Hit::Query
        );
        let track = contents.scroll_track.expect("overflowing list");
        match hit.hit_test((track[0] + 1.0) as f64, (track[1] + track[3] * 0.5) as f64) {
            Hit::Scrollbar(t) => assert!((t - 0.5).abs() < 0.15),
            other => panic!("expected scrollbar, got {other:?}"),
        }
        let items_y = contents.items.unwrap()[1];
        assert_eq!(
            hit.hit_test((panel[0] + pad() + 42.0) as f64, items_y as f64 + 1.0),
            Hit::Item(0, 42.0)
        );
        assert_eq!(hit.scroll_t_at(track[1] as f64), Some(0.0));
        assert_eq!(hit.scroll_t_at((track[1] + track[3]) as f64), Some(1.0));
        assert_eq!(
            hit.scroll_t_at((track[1] - 80.0) as f64),
            Some(0.0),
            "above the track still seeks the start"
        );
        assert_eq!(
            hit.scroll_t_at((track[1] + track[3] + 80.0) as f64),
            Some(1.0),
            "below the track still seeks the end"
        );
    }

    #[test]
    fn hit_testing_treats_the_bottom_text_padding_as_the_last_row() {
        let s = sizes((40.0, 24.0), (0.0, 0.0), (300.0, 204.0), (0.0, 0.0));
        let panel = [0.0, 0.0, 600.0, 400.0];
        let contents = contents(panel, &s, 10, None, None);
        let hit = HitGeometry::new(panel, &contents, 10);
        let items_y = contents.items.unwrap()[1];

        assert_eq!(
            hit.hit_test(
                (panel[0] + pad() + 270.0) as f64,
                (items_y + s.items.1 - 0.5) as f64
            ),
            Hit::Item(9, 270.0)
        );
    }

    #[test]
    fn hit_testing_carries_the_offset_into_the_rows_text() {
        let s = sizes((40.0, 24.0), (0.0, 0.0), (300.0, 204.0), (0.0, 0.0));
        let panel = [100.0, 50.0, 600.0, 400.0];
        let contents = contents(panel, &s, 10, None, None);
        let hit = HitGeometry::new(panel, &contents, 10);
        let items_y = contents.items.unwrap()[1];

        // The list texture is drawn at panel_x + the theme padding; the carried x is the
        // pointer's offset into that texture, so a row can tell its slider
        // bar from its label. A press in the pill's bleed lands at a small
        // negative offset, left of the text.
        assert_eq!(
            hit.hit_test((panel[0] + pad() + 42.0) as f64, items_y as f64 + 1.0),
            Hit::Item(0, 42.0)
        );
        assert_eq!(
            hit.hit_test((panel[0] + pad() - 8.0) as f64, items_y as f64 + 1.0),
            Hit::Item(0, -8.0)
        );
    }

    #[test]
    fn the_side_preview_sits_right_of_the_card_centered_on_it() {
        let viewport = [0.0, 0.0, 1920.0, 1080.0];
        let panel = [660.0, 100.0, 600.0, 520.0];
        let frame = side_preview_frame(panel, viewport).expect("room beside the card");

        assert_eq!(frame[0], 660.0 + 600.0 + PREVIEW_GAP);
        assert_eq!(frame[2], PREVIEW_MAX_W, "capped, not gap-filling");
        assert_eq!(frame[3], PREVIEW_MAX_H);
        // Vertically centered on the card.
        assert_eq!(frame[1], 100.0 + (520.0 - PREVIEW_MAX_H) * 0.5);
        // Fully inside the viewport.
        assert!(frame[0] + frame[2] <= 1920.0 - PREVIEW_EDGE + 0.001);
    }

    #[test]
    fn the_side_preview_frame_is_clamped_into_the_viewport() {
        let viewport = [0.0, 0.0, 1920.0, 1080.0];
        // A card hugging the bottom: centering would push the preview off the
        // bottom edge, so the clamp wins.
        let low = side_preview_frame([660.0, 900.0, 600.0, 160.0], viewport).unwrap();
        assert_eq!(low[1] + low[3], 1080.0 - PREVIEW_EDGE);

        // A narrow remaining gap shrinks the frame until the minimum vetoes it.
        let tight = side_preview_frame([0.0, 100.0, 1472.0, 400.0], viewport).unwrap();
        assert_eq!(tight[2], 1920.0 - PREVIEW_EDGE - 1472.0 - PREVIEW_GAP);
        assert_eq!(tight[3], tight[2] * 0.75);
        assert!(side_preview_frame([0.0, 100.0, 1800.0, 400.0], viewport).is_none());
        // A very short viewport vetoes the frame on height instead.
        assert!(side_preview_frame([0.0, 10.0, 400.0, 100.0], [0.0, 0.0, 1920.0, 12.0]).is_none());
        // A nested output still keeps a preview if the remaining strip is
        // usable; desktop 96px / 32px floors used to drop it entirely.
        let nested = side_preview_frame([8.0, 8.0, 160.0, 200.0], [0.0, 0.0, 320.0, 240.0]);
        let nested = nested.expect("nested wallpaper picker keeps a preview");
        assert!(nested[2] >= 24.0);
        assert!(nested[0] + nested[2] <= 320.0);
    }

    #[test]
    fn a_monitor_local_viewport_offsets_the_side_preview() {
        let viewport = [-1920.0, 0.0, 1920.0, 1080.0];
        let panel = [-1260.0, 100.0, 600.0, 520.0];
        let frame = side_preview_frame(panel, viewport).unwrap();
        assert_eq!(frame[0], -1260.0 + 600.0 + PREVIEW_GAP);
        assert!(frame[0] + frame[2] <= viewport[0] + viewport[2] - PREVIEW_EDGE + 0.001);
    }

    #[test]
    fn a_right_bar_picker_places_its_wallpaper_preview_on_the_left() {
        let viewport = [-1920.0, 100.0, 1920.0, 1080.0];
        let panel = [-642.0, 105.0, 600.0, 520.0];
        let frame = side_preview_frame(panel, viewport).expect("space inside a right-edge picker");
        assert_eq!(frame[0] + frame[2] + PREVIEW_GAP, panel[0]);
        assert_eq!(frame[2], PREVIEW_MAX_W);
        assert!(frame[0] >= viewport[0]);
        assert!(frame[1] >= viewport[1]);
        assert!(frame[1] + frame[3] <= viewport[1] + viewport[3]);
    }

    #[test]
    fn the_letterbox_preserves_aspect_and_never_upscales() {
        let frame = [100.0, 50.0, 480.0, 360.0];
        // Landscape fits the width; portrait fits the height; both centered.
        assert_eq!(
            letterbox(frame, 480.0, 270.0),
            Some([100.0, 50.0 + (360.0 - 270.0) * 0.5, 480.0, 270.0])
        );
        assert_eq!(
            letterbox(frame, 360.0, 480.0),
            Some([100.0 + (480.0 - 270.0) * 0.5, 50.0, 270.0, 360.0])
        );
        // A source smaller than the frame draws at native size, not blurred up.
        assert_eq!(
            letterbox(frame, 100.0, 80.0),
            Some([290.0, 190.0, 100.0, 80.0])
        );
        // Degenerate inputs draw nothing.
        assert_eq!(letterbox(frame, 0.0, 80.0), None);
        assert_eq!(letterbox([100.0, 50.0, 0.0, 360.0], 100.0, 80.0), None);
        assert_eq!(letterbox(frame, f32::NAN, 80.0), None);
        let tiny = letterbox([0.0, 0.0, 0.5, 0.5], 100.0, 80.0).unwrap();
        assert!(tiny[2] <= 0.5 + 1e-6 && tiny[3] <= 0.5 + 1e-6);
    }

    #[test]
    fn the_side_preview_applies_without_picking_a_row_or_dismissing() {
        let s = sizes((40.0, 24.0), (0.0, 0.0), (300.0, 204.0), (0.0, 0.0));
        let panel = [100.0, 50.0, 600.0, 400.0];
        let contents = contents(panel, &s, 10, Some(3), None);
        let items_y = contents.items.unwrap()[1];
        let viewport = [0.0, 0.0, 1920.0, 1080.0];
        let frame = side_preview_frame(panel, viewport).unwrap();

        let bare = HitGeometry::new(panel, &contents, 10);
        let guarded = bare.with_side_preview(Some(frame));

        // Inside the frame a press reads as Preview — apply the highlight —
        // instead of the scrim's dismiss or a list row.
        let cx = f64::from(frame[0] + frame[2] * 0.5);
        let cy = f64::from(frame[1] + frame[3] * 0.5);
        assert_eq!(bare.hit_test(cx, cy), Hit::Outside);
        assert_eq!(guarded.hit_test(cx, cy), Hit::Preview);

        // Every existing region is byte-identical with the zone attached.
        for (x, y) in [
            ((100.0 + pad()) as f64, items_y as f64 + 1.0),
            (101.0, items_y as f64),
            (99.0, 100.0),
            (10.0, 10.0),
        ] {
            assert_eq!(bare.hit_test(x, y), guarded.hit_test(x, y), "at ({x}, {y})");
        }

        // And a frame that was not painted protects nothing.
        assert_eq!(bare.with_side_preview(None).hit_test(cx, cy), Hit::Outside);
    }

    #[test]
    fn a_zero_icon_column_is_byte_identical_to_no_icon_column() {
        // The text-only path must not move a single pixel: same target size,
        // same contents, same hit geometry whether the field is absent from
        // the caller's mind or explicitly zero.
        let s = sizes((40.0, 24.0), (200.0, 22.0), (300.0, 204.0), (300.0, 20.0));
        let panel = [100.0, 50.0, 600.0, 400.0];
        let contents = contents(panel, &s, 10, Some(3), None);
        assert_eq!(contents.row_icons, 0.0);
        assert_eq!(contents.items.unwrap()[0], 100.0 + pad());
        let hit = HitGeometry::new(panel, &contents, 10);
        let items_y = contents.items.unwrap()[1];
        assert_eq!(
            hit.hit_test((panel[0] + pad() + 42.0) as f64, items_y as f64 + 1.0),
            Hit::Item(0, 42.0)
        );
    }

    #[test]
    fn the_icon_column_shifts_only_the_items_block_and_the_card_width() {
        let bare = sizes((40.0, 24.0), (0.0, 0.0), (400.0, 204.0), (300.0, 20.0));
        let with_icons = SectionSizes {
            row_icons: ROW_ICON_SLOT,
            ..bare
        };
        let (w_bare, h) = target_size(&bare, SCREEN_W, 0.0);
        let (w_icons, h_icons) = target_size(&with_icons, SCREEN_W, 0.0);
        assert_eq!(h, h_icons, "the column never changes the card's height");
        // The width is quantized to WIDTH_STEP; here the slot tips the content
        // (400 vs 432) across exactly one step boundary.
        assert_eq!(w_bare, 400.0 + 2.0 * pad());
        assert_eq!(w_icons, 440.0 + 2.0 * pad());

        let panel = [100.0, 50.0, w_icons, h_icons];
        let rows = 10;
        let c = contents(panel, &with_icons, rows, Some(3), None);
        let items = c.items.unwrap();
        assert_eq!(items[0], 100.0 + pad() + ROW_ICON_SLOT);
        assert_eq!(c.row_icons, ROW_ICON_SLOT);
        // Title, pill and row metrics are untouched by the column.
        assert_eq!(c.title, [100.0 + pad(), 50.0 + pad()]);
        let row_h = (204.0 - 2.0 * TEXT_PAD) / rows as f32;
        assert_eq!(c.row_height, row_h);
        let pill = c.selection.unwrap();
        assert_eq!(pill[0], 100.0 + pad() - SELECTION_BLEED);

        // The hit test hands out offsets into the text texture, so the column
        // comes back out of the x it reports.
        let hit = HitGeometry::new(panel, &c, rows);
        let text_x = f64::from(100.0 + pad() + ROW_ICON_SLOT + 42.0);
        assert_eq!(
            hit.hit_test(text_x, items[1] as f64 + 1.0),
            Hit::Item(0, 42.0)
        );
    }

    #[test]
    fn the_row_icon_frame_sits_left_of_the_text_centered_in_its_row() {
        let items = [130.0 + ROW_ICON_SLOT, 200.0];
        let row_h = 28.0;
        let frame = row_icon_frame(items, row_h, 3, ROW_ICON_SLOT);
        assert_eq!(frame[0], 130.0, "the column starts at the content edge");
        assert_eq!(frame[2], ROW_ICON_PX);
        assert_eq!(frame[3], ROW_ICON_PX);
        // Row 3 starts at 200 + 3*28; the 24 px icon is centred in it.
        assert_eq!(frame[1], 200.0 + 3.0 * row_h + (row_h - ROW_ICON_PX) * 0.5);

        // A row shorter than the slot shrinks the frame instead of bleeding.
        let tiny = row_icon_frame(items, 12.0, 0, ROW_ICON_SLOT);
        assert_eq!(tiny[2], 12.0 - 2.0 * ROW_ICON_PAD_Y);
        assert_eq!(tiny[1], 200.0 + ROW_ICON_PAD_Y);
        let flush = row_icon_frame([10.0, 0.0], 28.0, 0, 10.0);
        assert!(flush[0] >= 0.0);
        assert!(flush[0] + flush[2] <= 10.0 + ROW_ICON_PX);
        assert_eq!(row_icon_slot(1920.0), ROW_ICON_SLOT);
        assert!(row_icon_slot(80.0) < ROW_ICON_SLOT);
        assert!(row_icon_slot(80.0) >= 0.0);
    }

    #[test]
    fn row_icon_columns_follow_actual_slot_and_global_coordinates() {
        for slot in [0.0, 8.0, 12.0, ROW_ICON_SLOT] {
            let base = row_icon_frame([164.0, 200.0], 28.0, 2, slot);
            let shifted = row_icon_frame([-836.0, 200.0], 28.0, 2, slot);
            assert_eq!(base[0], 164.0 - slot);
            assert_eq!(shifted[0], base[0] - 1000.0);
            assert_eq!(&shifted[1..], &base[1..]);
            assert!(base[2] <= slot);
            assert!(base[0] + base[2] <= 164.0);
        }
    }

    #[test]
    fn a_selected_query_field_wears_the_accent_wash() {
        let field = [0.1, 0.1, 0.1, 0.4];
        let accent = [0.2, 0.5, 1.0, 1.0];
        assert_eq!(query_field_fill(field, accent, 0.3, false), field);
        assert_eq!(
            query_field_fill(field, accent, 0.3, true),
            [0.2, 0.5, 1.0, 0.3]
        );
    }

    #[test]
    fn a_scroll_drag_parks_the_thumb_on_the_pointer() {
        let s = sizes((40.0, 24.0), (0.0, 0.0), (300.0, 240.0), (0.0, 0.0));
        let panel = [0.0, 0.0, 600.0, 400.0];
        let layout = contents(
            panel,
            &s,
            12,
            None,
            Some(Scroll {
                first: 0,
                visible: 12,
                total: 60,
            }),
        );
        let track = layout.scroll_track.unwrap();
        let top = layout.scroll_thumb.unwrap();
        let dragged = layout.with_scroll_drag_t(Some(1.0)).scroll_thumb.unwrap();
        assert!(
            (dragged[1] + dragged[3] - (track[1] + track[3])).abs() < 0.001,
            "t=1 sits on the bottom of the track"
        );
        assert_eq!(
            layout.with_scroll_drag_t(Some(0.0)).scroll_thumb.unwrap()[1],
            top[1]
        );
        let mid = scroll_thumb_at(track, top, 0.5);
        assert!((mid[1] - (track[1] + (track[3] - top[3]) * 0.5)).abs() < 0.001);
    }

    #[test]
    fn the_query_caret_blinks_unless_the_field_is_selected() {
        assert!(query_caret_visible(0, false));
        assert!(!query_caret_visible(QUERY_CARET_MS, false));
        assert!(query_caret_visible(QUERY_CARET_MS, true));
        let field = [10.0, 20.0, 200.0, 30.0];
        let caret = query_caret_rect(field, [20.0, 24.0], 40.0, 16.0);
        assert_eq!(caret[0], 60.0);
        assert_eq!(caret[2], 2.0);
        assert!(caret[0] + caret[2] <= field[0] + field[2]);
        let empty = query_caret_rect([10.0, 20.0, 0.0, 0.0], [20.0, 24.0], 40.0, 16.0);
        assert_eq!(empty[2], 0.0);
        assert_eq!(empty[3], 0.0);
        let short = query_caret_rect([10.0, 20.0, 80.0, 10.0], [20.0, 22.0], 20.0, 8.0);
        assert!(short[2] < 2.0);
        assert!(short[2] >= 1.0);
        assert!(short[0] + short[2] <= 90.0);
        let sliver = query_caret_rect([10., 20., 0.25, 10.], [10., 22.], 20., 8.);
        assert!(sliver[0] + sliver[2] <= 10.25);
    }

    #[test]
    fn a_lock_card_stays_inside_a_nested_output() {
        let [x, y] = lock_card_origin([0.0, 0.0, 1920.0, 1080.0], 400.0, 300.0);
        assert!((x - (1920.0 - 400.0) * 0.5).abs() < 0.01);
        assert!((y - (1080.0 - 300.0) * 0.5).abs() < 0.01);
        let [x, y] = lock_card_origin([10.0, 20.0, 80.0, 60.0], 70.0, 50.0);
        assert_eq!(x, 10.0 + 5.0);
        assert_eq!(y, 20.0 + 5.0);
        assert!(x + 70.0 <= 10.0 + 80.0 + 0.01);
        assert!(y + 50.0 <= 20.0 + 60.0 + 0.01);
        let [x, y] = lock_card_origin([0.0, 0.0, 64.0, 48.0], 80.0, 60.0);
        assert_eq!((x, y), (0.0, 0.0));
    }

    #[test]
    fn a_tiny_output_keeps_a_content_column() {
        for screen_w in [80.0, 120.0, 200.0] {
            let inner = max_content_width(screen_w);
            assert!(inner > 0, "{screen_w}px left no column");
            let panel = max_panel_width(screen_w);
            assert!(panel <= screen_w);
            assert!(2.0 * card_pad(panel) < panel);
        }
        let field_w = max_content_width(80.0) as f32;
        assert!(query_inset(field_w) * 2.0 < field_w);
    }

    #[test]
    fn a_short_card_tightens_the_stack_gap() {
        let s = sizes((40.0, 24.0), (200.0, 22.0), (300.0, 80.0), (80.0, 16.0));
        let squat = contents([0.0, 0.0, 400.0, 120.0], &s, 4, Some(0), None);
        let tall = contents([0.0, 0.0, 400.0, 600.0], &s, 4, Some(0), None);
        let squat_items = squat.items.unwrap()[1];
        let tall_items = tall.items.unwrap()[1];
        assert!(
            squat_items < tall_items,
            "bands should pack on a short card"
        );
        assert!(squat.query_field.unwrap()[1] < tall.query_field.unwrap()[1]);
    }
}

#[cfg(test)]
mod query_clear_tests {
    use super::*;

    #[test]
    fn clear_target_stays_inside_field_and_rejects_narrow_or_invalid_fields() {
        assert_eq!(
            query_clear_rect([10.0, 20.0, 100.0, 40.0]),
            Some([78.0, 24.0, 32.0, 32.0])
        );
        assert_eq!(
            query_clear_rect([10.0, 20.0, 100.0, 20.0]),
            Some([84.0, 20.0, 20.0, 20.0])
        );
        for field in [
            [0.0, 0.0, 63.0, 30.0],
            [0.0, 0.0, 90.0, 0.0],
            [f32::NAN, 0.0, 100.0, 32.0],
        ] {
            assert!(query_clear_rect(field).is_none());
        }
    }

    #[test]
    fn switcher_hit_follows_painted_cards_and_never_activates_the_gutters() {
        use crate::backend::compositor_common::switcher_cards;
        for viewport in [
            [-1280., 0., 1280., 800.],
            [0., 0., 740., 650.],
            [0., 0., 380., 650.],
        ] {
            let count = switcher_cards::capacity(viewport[2]);
            let geometry = switcher_cards::geometry(viewport, count).unwrap();
            let hit = HitGeometry::for_switcher(&geometry);
            for card in &geometry.cards {
                let [x, y, w, h] = card.rect;
                assert_eq!(
                    hit.hit_test(f64::from(x + w * 0.5), f64::from(y + h * 0.5)),
                    Hit::Item(card.index, 0.)
                );
                assert_eq!(
                    hit.hit_test(f64::from(x + w + 1.), f64::from(y + h * 0.5)),
                    Hit::Panel
                );
            }
            assert_eq!(
                hit.hit_test(f64::from(viewport[0]), f64::from(viewport[1])),
                Hit::Outside
            );
        }
    }

    #[test]
    fn clear_target_is_opt_in_and_works_without_results() {
        let geometry = HitGeometry {
            panel: [0.0, 0.0, 200.0, 100.0],
            switcher: None,
            snap_ratios: None,
            switcher_app: None,
            switcher_group: None,
            items: None,
            row_height: 0.0,
            rows: 0,
            row_icons: 0.0,
            side_preview: None,
            query_field: Some([10.0, 10.0, 180.0, 32.0]),
            query_origin: Some(22.),
            query_clear: false,
            footer_buttons: None,
            clipboard_buttons: None,
            timeline: None,
            search_tabs: None,
            quiet_bar: None,
            calendar: None,
            detail_frame: None,
            scroll_track: None,
            list_viewport: None,
            list_clip: None,
        };
        assert_eq!(geometry.hit_test(175.0, 25.0), Hit::Query);
        assert_eq!(
            geometry.with_query_clear(true).hit_test(175.0, 25.0),
            Hit::QueryClear
        );
        assert_eq!(
            geometry.with_query_clear(true).hit_test(25.0, 25.0),
            Hit::Query
        );
        assert_eq!(
            geometry.with_query_clear(true).hit_test(220.0, 25.0),
            Hit::Outside
        );
    }
}

#[cfg(test)]
mod preview_button_tests {
    use super::*;
    use crate::backend::api::SystemUiListViewport;

    #[test]
    fn preview_actions_are_fixed_across_fractional_scroll_and_use_painted_bounds() {
        let labels = [(94., 22.), (100., 22.), (120., 22.)];
        let footer = FooterKind::Preview.size(labels).unwrap();
        let raw = SectionSizes {
            title: (130., 22.),
            query: (240., 24.),
            items: (200., 6. * 32. + 4.),
            hint: footer,
            row_icons: 0.,
        };
        let card = [-830., 40., 570., 480.];
        let mut previous = None;
        for fraction in [0., 0.45, 0.95] {
            let view = SystemUiListViewport {
                rows: 5,
                visible_rows: 4,
                fraction,
            };
            let layout = contents_scrolled(
                card,
                &raw,
                6,
                Some(1),
                Some(Scroll {
                    first: 3,
                    visible: 4,
                    total: 18,
                }),
                Some(view),
            );
            let buttons = FooterKind::Preview.layout(card, &layout, labels).unwrap();
            if let Some(previous) = previous {
                assert_eq!(buttons, previous);
            }
            previous = Some(buttons);
            let bare = HitGeometry::new(card, &layout, 6);
            assert!(!bare.has_preview_buttons());
            let geometry = bare.with_footer_buttons(Some(buttons));
            assert!(geometry.has_preview_buttons());
            assert!(!geometry.with_footer_buttons(None).has_preview_buttons());
            let track = layout.scroll_track.unwrap();
            assert!(track[1] + track[3] < buttons.rects[0][1]);
            for (rect, action) in buttons.rects.into_iter().zip(PreviewAction::ALL) {
                let [x, y, w, h] = rect;
                assert_eq!(
                    geometry.hit_test((x + w / 2.).into(), (y + h / 2.).into()),
                    Hit::PreviewAction(action)
                );
                assert_eq!(
                    geometry.hit_test((x + w).into(), (y + h / 2.).into()),
                    Hit::Panel
                );
                assert_eq!(geometry.hit_test(x.into(), (y + h).into()), Hit::Panel);
            }
        }
    }

    #[test]
    fn incomplete_footer_cannot_leave_live_buttons_behind() {
        let layout = PanelContents {
            hint: Some([18., 110.]),
            ..Default::default()
        };
        let labels = [(62., 18.); 3];
        assert!(
            FooterKind::Preview
                .layout([0., 0., 480., 120.], &layout, labels)
                .is_none()
        );
        assert!(
            FooterKind::Preview
                .layout([0., 0., 140., 160.], &layout, labels)
                .is_none()
        );
        assert!(
            FooterKind::Preview
                .size([(0., 0.), labels[1], labels[2]])
                .is_none()
        );
        let geometry = HitGeometry::new([0., 0., 480., 160.], &layout, 0);
        assert_eq!(geometry.hit_test(430., 120.), Hit::Panel);
    }
}

#[cfg(test)]
mod button_feedback_tests {
    use super::*;
    use xbar_core::components::Interaction::{Hover, Press, Rest};

    #[test]
    fn keyboard_ring_is_inset_and_list_retains_a_quiet_selection() {
        let rect = [-100.0, 20.0, 130.0, 36.0];
        for theme in [
            ui_theme::UiTheme::Glass,
            ui_theme::UiTheme::GlassDark,
            ui_theme::UiTheme::Paper,
            ui_theme::UiTheme::Nord,
        ] {
            let style = ControlStyle {
                ui: theme.palette(),
                accent: [0.08, 0.43, 0.94, 1.0],
                opacity: 0.8,
            };
            let ring = style.preview_focus(rect);
            assert!(ring.width >= 2.0);
            assert!(ring.radius > 0.0);
            assert!(ring.color[3] >= 0.7);
            assert!(ring.rect[0] > rect[0] && ring.rect[1] > rect[1]);
            assert!(ring.rect[0] + ring.rect[2] < rect[0] + rect[2]);
            assert!(ring.rect[1] + ring.rect[3] < rect[1] + rect[3]);
            let active = style.list_selection(rect, true);
            let inactive = style.list_selection(rect, false);
            assert_eq!(active.rect, inactive.rect);
            assert_eq!(active.radius, inactive.radius);
            assert!(inactive.fill[3] > 0.0 && inactive.fill[3] < active.fill[3]);
            assert!(inactive.stroke.unwrap()[3] < active.stroke.unwrap()[3]);
            for action in PreviewAction::ALL {
                for interaction in [Rest, Hover, Press] {
                    assert_eq!(style.preview_button(rect, action, interaction).rect, rect);
                }
            }
        }
    }

    #[test]
    fn preview_feedback_changes_material_without_moving_any_action() {
        for theme in [
            ui_theme::UiTheme::Glass,
            ui_theme::UiTheme::GlassDark,
            ui_theme::UiTheme::Paper,
            ui_theme::UiTheme::Nord,
        ] {
            let style = ControlStyle {
                ui: theme.palette(),
                accent: [0.08, 0.43, 0.94, 1.0],
                opacity: 0.7,
            };
            let rect = [-100.0, 20.0, 130.0, 36.0];
            for action in PreviewAction::ALL {
                let rest = style.preview_button(rect, action, Rest);
                let hover = style.preview_button(rect, action, Hover);
                let press = style.preview_button(rect, action, Press);
                for control in [&rest, &hover, &press] {
                    assert_eq!(control.rect, rect);
                    assert_eq!(control.radius, rest.radius);
                    assert!(
                        control
                            .fill
                            .iter()
                            .all(|value| value.is_finite() && (0.0..=1.0).contains(value))
                    );
                    assert!(control.fill[3] <= style.opacity);
                }
                assert_ne!(rest.fill, hover.fill);
                assert_ne!(hover.fill, press.fill);
                assert_ne!(rest.stroke, hover.stroke);
                assert_ne!(hover.stroke, press.stroke);
            }
        }
    }

    #[test]
    fn clear_hover_uses_the_existing_target_and_fades_with_the_field() {
        for theme in [ui_theme::UiTheme::Glass, ui_theme::UiTheme::GlassDark] {
            let style = ControlStyle {
                ui: theme.palette(),
                accent: [0.08, 0.43, 0.94, 1.0],
                opacity: 0.5,
            };
            let field = [20.0, 30.0, 400.0, 40.0];
            assert!(style.query_clear(field, Rest).is_none());
            let hover = style.query_clear(field, Hover).unwrap();
            let press = style.query_clear(field, Press).unwrap();
            assert_eq!(Some(hover.rect), query_clear_rect(field));
            assert_eq!(hover.rect, press.rect);
            assert_eq!(hover.radius, press.radius);
            assert!(hover.radius > 0.0);
            assert!(hover.fill[3] > 0.0 && press.fill[3] > hover.fill[3]);
            assert!(press.fill[3] <= style.opacity);
            assert_ne!(hover.stroke, press.stroke);
            assert!(style.query_clear([0.0, 0.0, 20.0, 40.0], Hover).is_none());
        }
    }

    #[test]
    fn section_card_rects_group_rows_between_headings_without_overlap() {
        let sizes = SectionSizes {
            title: (120.0, 24.0),
            query: (0.0, 0.0),
            items: (360.0, 8.0 * 32.0 + 2.0 * TEXT_PAD),
            hint: (200.0, 18.0),
            row_icons: 0.0,
        };
        let card = [40.0, 42.0, 440.0, 380.0];
        let layout = contents(card, &sizes, 8, Some(1), None);
        let rules = [
            crate::backend::api::SystemUiSectionRule {
                row: 0,
                label_width: 60,
            },
            crate::backend::api::SystemUiSectionRule {
                row: 4,
                label_width: 80,
            },
        ];
        let cards = layout.section_card_rects(card, &rules, 8);
        assert_eq!(cards.len(), 2);
        assert!(cards[0][0] >= card[0] && cards[0][0] + cards[0][2] <= card[0] + card[2]);
        assert!(cards[0][1] + cards[0][3] < cards[1][1]);
        assert!((cards[0][3] - cards[1][3]).abs() <= 1.0);
    }
}
