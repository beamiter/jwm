//! The screenshot toolbar: its model, its geometry and its iconography.
//!
//! Once a region is committed the capture stops being a drag and becomes an
//! editor, and an editor needs a visible set of tools rather than a keymap you
//! have to already know. This module is that toolbar — a rounded track of round
//! buttons that floats just outside the selection, in the manner of Flameshot.
//!
//! It follows the same split that [`window_tabs`](super::window_tabs) uses, and
//! for the same reason: the window manager builds the model and hit-tests
//! clicks against it, the two compositors paint it, and *all three* derive every
//! rectangle from the functions here. A button therefore does what it looks
//! like it does, because the rectangle the click resolves against is literally
//! the rectangle that was painted.
//!
//! The toolbar carries its own `button_size`. Sizing is a fitting problem —
//! twenty buttons do not fit beside a selection on a small screen — and solving
//! it once on the window manager side, then shipping the answer, is what keeps
//! the painted strip and the hit-tested strip from disagreeing whenever the
//! monitor is narrow.
//!
//! Icons are rasterised here too, from signed distance fields, rather than
//! taken from a font. An icon font would make every glyph a bet on what the
//! user happens to have installed; a distance field is exact at any size, is
//! anti-aliased for free, and is the same handful of shapes on both backends.

#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
mod glyphs;
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub(crate) use glyphs::Glyphs;

use super::dynamic_island::HoverEase;
use super::effects::{clamp_effect_dt, finite_clamp};
use super::window_tabs::APPEAR_DURATION;
use std::time::Instant;

/// A rectangle in screen pixels: `[x, y, w, h]`.
pub type Rect = [f32; 4];

/// What a button shows. Both the compositors' painters and the window
/// manager's layout switch on this, so a button that reads as text is a button
/// that is *measured* as text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ToolbarIcon {
    /// Freehand drawing.
    Pencil,
    /// Straight line.
    Line,
    /// Straight line with a head.
    Arrow,
    /// Hollow rectangle.
    RectOutline,
    /// Solid rectangle.
    RectFilled,
    /// Hollow ellipse.
    Ellipse,
    /// Translucent highlighter.
    Marker,
    /// Typed label.
    Text,
    /// Auto-incrementing numbered bubble.
    Counter,
    /// Mosaic over a region.
    Pixelate,
    /// Inverted colors over a region.
    Invert,
    /// Thinner stroke.
    Thinner,
    /// Thicker stroke.
    Thicker,
    /// The current ink, drawn in that ink.
    Color,
    /// Drop the last annotation.
    Undo,
    /// Put back the last dropped annotation.
    Redo,
    /// Stitch a scrolling page into a long image.
    Scroll,
    /// Finish, to the clipboard.
    Copy,
    /// Finish, to a file.
    Save,
    /// Abandon the capture.
    Close,
}

/// What one button draws inside itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ButtonFace {
    Icon(ToolbarIcon),
    /// A short readout or text button. Wider than an icon button, so measurement goes through
    /// [`face_units`] rather than assuming every button is square.
    Label(String),
}

/// One button of the toolbar.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolbarButton {
    pub face: ButtonFace,
    /// This button's tool is the current one; painted as a filled chip.
    pub active: bool,
    /// The pointer is over this button. The compositors ease its wash in
    /// from this flag ([`hovered_key`]) rather than flipping it on, so the
    /// flag is the envelope's key, not its strength.
    pub hovered: bool,
    /// A disabled button is dimmed and hit-tests as a miss, so an undo with
    /// nothing to undo cannot swallow a click that was meant for the canvas.
    pub enabled: bool,
    /// Ink for [`ToolbarIcon::Color`]; ignored by every other face. Carrying
    /// the swatch on the button rather than on the toolbar keeps the
    /// compositors from having to know what the current annotation color is.
    pub tint: Option<[u8; 4]>,
}

impl ToolbarButton {
    /// An enabled, unselected icon button — what most buttons are.
    #[must_use]
    pub fn icon(icon: ToolbarIcon) -> Self {
        Self {
            face: ButtonFace::Icon(icon),
            active: false,
            hovered: false,
            enabled: true,
            tint: None,
        }
    }

    /// An initially read-only text cell. Use `available(true)` for a text button.
    #[must_use]
    pub fn label(text: impl Into<String>) -> Self {
        Self {
            face: ButtonFace::Label(text.into()),
            active: false,
            hovered: false,
            enabled: false,
            tint: None,
        }
    }

    #[must_use]
    pub fn selected(mut self, active: bool) -> Self {
        self.active = active;
        self
    }

    #[must_use]
    pub fn available(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    #[must_use]
    pub fn tinted(mut self, tint: [u8; 4]) -> Self {
        self.tint = Some(tint);
        self
    }
}

/// The exact crop sent by the editor. Its ink clip is independent of
/// transient preview opacity and of the floating strip's placement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EditorCrop {
    pub rect: crate::core::types::Rect,
    pub adjustable: bool,
}

/// The whole strip: where it goes, how big its buttons are, and what is in it.
///
/// `button_size` travels with the model because it is the output of a fit that
/// only the window manager can perform — it is the one side that knows the
/// monitor. Every geometry function here takes it rather than re-deriving it.
#[derive(Clone, Debug)]
pub struct ScreenshotToolbar {
    /// Only screenshot edits clip annotations. Recording reuses the strip.
    pub crop: Option<EditorCrop>,
    /// The painted track, in screen pixels.
    pub bar: Rect,
    /// Diameter of a round button, already fitted to the monitor.
    pub button_size: f32,
    pub buttons: Vec<ToolbarButton>,
    /// The hover cue's fade-in envelope, keyed on the hovered button's index
    /// ([`hovered_key`]): the wash eases in over the shared 120 ms ease-out,
    /// is gone the frame the hover leaves, and draws at full strength on the
    /// first frame when motion is disabled. This is compositor draw state
    /// riding the published strip — the compositor structs have no slot for
    /// it — advanced on the frame clock while the strip is drawn. The window
    /// manager always publishes a fresh envelope, so a republished strip
    /// restarts the cue the way a new exposé grid does; the settled strength
    /// is byte-identical to the flag-driven wash it replaced.
    pub(crate) hover_ease: HoverEase<usize>,
}

/// Two strips are the same model when everything *drawn or hit-tested*
/// matches. The hover envelope is deliberately excluded: an ease in flight
/// is not a model change, so it must neither suppress the early-out in
/// `set_screenshot_toolbar` nor re-rasterise the button glyphs.
impl PartialEq for ScreenshotToolbar {
    fn eq(&self, other: &Self) -> bool {
        self.crop == other.crop
            && self.bar == other.bar
            && self.button_size == other.button_size
            && self.buttons == other.buttons
    }
}

/// The button the hover cue eases on: the one the window manager marked
/// [`ToolbarButton::hovered`], by index. The window manager sets that flag
/// from [`button_at`], so the index the wash eases in on is the very index a
/// click resolves against — both compositors key their envelope on this, and
/// the hit geometry, which never sees the envelope, cannot drift from the
/// drawn cue.
#[must_use]
pub(crate) fn hovered_key(buttons: &[ToolbarButton]) -> Option<usize> {
    buttons.iter().position(|button| button.hovered)
}

// ---------------------------------------------------------------------------
// Appear ease
// ---------------------------------------------------------------------------

/// Fade-in envelope for the strip as a whole, keyed on its *presence*.
///
/// The toolbar used to pop in at full alpha the frame the capture became an
/// editor. This is the alpha half of that fix, shared by both compositors so
/// the backends cannot drift: a published strip eases in over
/// [`APPEAR_DURATION`] — the tab strips' own 120 ms ease-out quad — drawing
/// one blank frame after publish and then carrying every layer's alpha to
/// full. Withdrawing is not eased — JWM draws no fade-outs — it clears the
/// envelope on the spot.
///
/// The envelope lives on the compositor side, never on the model — this is
/// the round-16 rejection, and it is worth spelling out: the window manager
/// republishes the strip on every hover move, so an envelope riding the
/// model would restart on every republish and the fade would stutter under
/// the pointer. Presence is the only key that survives a republish:
/// `None → Some` starts the ease, `Some → None` clears it, and
/// `Some → Some` keeps whatever it has. The setter sides detect the
/// transitions; this type only keeps the clock.
///
/// The frame an ease starts on consumes no time — the discipline the hover
/// cues keep — so a long idle gap before it cannot finish the fade before
/// it is drawn, and a stalled frame catches up only a capped step. With
/// motion off a present strip reports full strength on its first frame and
/// [`Self::animating`] stays false: one frame and no more. Pure alpha:
/// geometry and hit-testing never see it.
#[derive(Clone, Copy, Debug, Default)]
pub struct AppearEase {
    progress: f32,
    last_tick: Option<Instant>,
}

impl AppearEase {
    /// Advance to `now` against whether the strip is currently published and
    /// return the eased `0.0..=1.0` alpha it should draw with.
    ///
    /// `present: false` — the strip was withdrawn — clears the envelope
    /// outright: the strip disappears on the very frame that reports it,
    /// and a later re-publish eases in from nothing.
    pub fn advance(&mut self, now: Instant, present: bool, motion_enabled: bool) -> f32 {
        if !present {
            self.clear();
            return 0.0;
        }
        let Some(last) = self.last_tick.replace(now) else {
            // A fresh ease starts here, on the first frame that asks. That
            // frame consumes no time, so a long idle gap before it cannot
            // finish the fade before it is drawn.
            self.progress = if motion_enabled { 0.0 } else { 1.0 };
            return appear_ease_out(self.progress);
        };
        if !motion_enabled {
            // Snap the stored envelope as well as the returned value, so
            // `animating` is false and no invisible follow-up frames tick.
            self.progress = 1.0;
            return 1.0;
        }
        let dt = clamp_effect_dt(now.saturating_duration_since(last).as_secs_f32());
        self.progress = finite_clamp(
            self.progress + dt / APPEAR_DURATION.as_secs_f32(),
            0.0,
            1.0,
            1.0,
        );
        appear_ease_out(self.progress)
    }

    /// Whether the envelope is still easing toward full strength. While this
    /// holds the compositor keeps `needs_render` armed: the ease runs on a
    /// clock, not on events, so an otherwise idle screen must keep drawing
    /// frames or the strip would hang half-faded until something else woke
    /// the renderer.
    #[must_use]
    pub fn animating(&self) -> bool {
        self.last_tick.is_some() && self.progress < 1.0
    }

    /// Forget the envelope, so a strip that appears again eases in from
    /// nothing instead of resuming where a withdrawn one left off.
    pub fn clear(&mut self) {
        self.progress = 0.0;
        self.last_tick = None;
    }
}

/// Ease-out quad for the appear envelope, the hover cues' curve: the strip
/// reads almost immediately and then settles. The timeline is clamped, not
/// sprung — an alpha multiplier must never overshoot.
fn appear_ease_out(t: f32) -> f32 {
    let t = finite_clamp(t, 0.0, 1.0, 0.0);
    1.0 - (1.0 - t) * (1.0 - t)
}

// ---------------------------------------------------------------------------
// Metrics
// ---------------------------------------------------------------------------

/// Diameter of a button at full size.
pub const BUTTON_SIZE: f32 = 30.0;
/// Below this the icons stop being legible, so a strip that still would not fit
/// is allowed to overhang instead of shrinking into mush.
pub const MIN_BUTTON_SIZE: f32 = 15.0;
/// Gap between neighbouring buttons, at full size.
pub const BUTTON_GAP: f32 = 5.0;
/// Track padding around the buttons, at full size.
pub const PAD_X: f32 = 8.0;
pub const PAD_Y: f32 = 6.0;
/// Air between the selection's edge and the track.
pub const SELECTION_GAP: f32 = 11.0;
/// Air the track keeps from the edge of the screen.
pub const SCREEN_MARGIN: f32 = 6.0;
#[must_use]
pub fn screen_margin(screen_w: f32, screen_h: f32) -> f32 {
    let m = screen_w.min(screen_h);
    if m.is_finite() && m > 0.0 && m < 12.0 * SCREEN_MARGIN {
        SCREEN_MARGIN.min(m * 0.08).max(1.0)
    } else if m.is_finite() && m > 0.0 {
        SCREEN_MARGIN
    } else {
        SCREEN_MARGIN
    }
}
/// How many buttons wide a text cell is.
pub const LABEL_UNITS: f32 = 2.6;
/// Short recording controls leave room for the longer dimensions. Width
/// must stay constant when the crop gains or loses a digit during a drag.
const SHORT_LABEL_UNITS: f32 = 1.6;
/// Fraction of a button the icon inside it occupies.
pub const ICON_SCALE: f32 = 0.54;
/// Point size for a label, as a fraction of the button.
pub const LABEL_FONT_SCALE: f32 = 0.44;

/// Width of one face in *button units*, so every metric scales together when
/// the strip is fitted to a narrow monitor.
#[must_use]
pub fn face_units(face: &ButtonFace) -> f32 {
    match face {
        ButtonFace::Icon(_) => 1.0,
        ButtonFace::Label(s) if s.len() <= 3 && s.is_ascii() => SHORT_LABEL_UNITS,
        ButtonFace::Label(_) => LABEL_UNITS,
    }
}

/// Total width of the track in button units, padding and gaps included.
#[must_use]
pub fn track_units(buttons: &[ToolbarButton]) -> f32 {
    if buttons.is_empty() {
        return 0.0;
    }
    let faces: f32 = buttons.iter().map(|b| face_units(&b.face)).sum();
    let gaps = BUTTON_GAP / BUTTON_SIZE * (buttons.len() - 1) as f32;
    faces + gaps + 2.0 * PAD_X / BUTTON_SIZE
}

/// Height of a one-row track in button units.
#[must_use]
pub fn track_height_units() -> f32 {
    track_height_units_n(1)
}

fn track_height_units_n(rows: usize) -> f32 {
    let rows = rows.max(1) as f32;
    rows + 2.0 * PAD_Y / BUTTON_SIZE + (rows - 1.0) * BUTTON_GAP / BUTTON_SIZE
}

/// Units of one contiguous row (padding and gaps included).
fn row_units(buttons: &[ToolbarButton]) -> f32 {
    track_units(buttons)
}

/// Split into two rows when a single row at [`MIN_BUTTON_SIZE`] is still
/// wider than `max_width`. Returns the first index of the second row.
#[must_use]
pub fn wrap_at(buttons: &[ToolbarButton], max_width: f32) -> Option<usize> {
    if buttons.len() < 4 || !max_width.is_finite() || max_width <= 0.0 {
        return None;
    }
    let one = row_units(buttons);
    if one <= 0.0 || one * MIN_BUTTON_SIZE <= max_width {
        return None;
    }
    let mut best_i = buttons.len() / 2;
    let mut best = f32::MAX;
    for i in 1..buttons.len() {
        let m = row_units(&buttons[..i]).max(row_units(&buttons[i..]));
        if m < best {
            best = m;
            best_i = i;
        }
    }
    Some(best_i)
}

/// A strip has at most three rows. Keep their boundaries on the stack
/// since pointer hit testing and compositing need the same calculation.
#[derive(Clone, Copy)]
struct Rows {
    starts: [usize; 3],
    count: usize,
}

impl Rows {
    fn starts(&self) -> &[usize] {
        &self.starts[..self.count]
    }
}

/// How many rows the strip uses at `max_width`. Two when a single row at
/// [`MIN_BUTTON_SIZE`] still overflows, three when two rows still overflow.
#[must_use]
pub fn wrap_row_count(buttons: &[ToolbarButton], max_width: f32) -> usize {
    row_starts(buttons, max_width).count
}

fn row_starts(buttons: &[ToolbarButton], max_width: f32) -> Rows {
    let Some(i) = wrap_at(buttons, max_width) else {
        return Rows {
            starts: [0; 3],
            count: 1,
        };
    };
    if buttons.len() >= 6 && max_row_units(buttons, Some(i)) * MIN_BUTTON_SIZE > max_width {
        Rows {
            starts: [0, buttons.len() / 3, 2 * buttons.len() / 3],
            count: 3,
        }
    } else {
        Rows {
            starts: [0, i, 0],
            count: 2,
        }
    }
}

fn max_units_for_starts(buttons: &[ToolbarButton], starts: &[usize]) -> f32 {
    if starts.is_empty() {
        return row_units(buttons);
    }
    let mut best = 0.0_f32;
    for (i, &start) in starts.iter().enumerate() {
        let end = starts.get(i + 1).copied().unwrap_or(buttons.len());
        best = best.max(row_units(&buttons[start..end]));
    }
    best
}

fn max_row_units(buttons: &[ToolbarButton], split: Option<usize>) -> f32 {
    match split {
        Some(i) if i > 0 && i < buttons.len() => {
            row_units(&buttons[..i]).max(row_units(&buttons[i..]))
        }
        _ => row_units(buttons),
    }
}

/// The largest button size whose (possibly wrapped) track still fits
/// `max_width`, never above the nominal size and never below the
/// legibility floor. A strip that cannot fit even wrapped at the floor
/// keeps the floor and is clamped into the screen by [`place`].
#[must_use]
pub fn fit_button_size(buttons: &[ToolbarButton], max_width: f32) -> f32 {
    let units = max_units_for_starts(buttons, row_starts(buttons, max_width).starts());
    if !max_width.is_finite() || max_width <= 0.0 || units <= 0.0 {
        return BUTTON_SIZE;
    }
    let fitted = max_width / units;
    if fitted < MIN_BUTTON_SIZE {
        // Three rows at the floor still overflow: drop below the desktop
        // 15px floor rather than painting off the pick.
        fitted.max(8.0).min(BUTTON_SIZE)
    } else {
        fitted.clamp(MIN_BUTTON_SIZE, BUTTON_SIZE)
    }
}

/// The track's pixel size for a given button size, as a single row.
#[must_use]
pub fn track_extent(buttons: &[ToolbarButton], button_size: f32) -> (f32, f32) {
    (
        track_units(buttons) * button_size,
        track_height_units() * button_size,
    )
}

/// As [`track_extent`], wrapping to two or three rows when a single row at
/// the legibility floor would still overflow `max_width`.
#[must_use]
pub fn track_extent_for(buttons: &[ToolbarButton], button_size: f32, max_width: f32) -> (f32, f32) {
    let starts = row_starts(buttons, max_width);
    let n = starts.count;
    if n == 1 {
        return track_extent(buttons, button_size);
    }
    (
        max_units_for_starts(buttons, starts.starts()) * button_size,
        track_height_units_n(n) * button_size,
    )
}

/// Where the track goes: centred on the selection, below it by preference,
/// above it when there is no room below, and tucked inside its bottom edge when
/// there is room in neither — always clamped into `screen`.
///
/// Preferring *below* matches where the eye already is after a downward drag,
/// and matches Flameshot, so the muscle memory transfers.
#[must_use]
pub fn place(selection: Rect, screen: Rect, extent: (f32, f32)) -> Rect {
    place_avoiding(selection, screen, extent, None)
}

/// As [`place`], but reject a candidate that intersects `avoid` (the capture
/// hint chip) so the strip does not sit on the instruction pill.
#[must_use]
pub fn place_avoiding(
    selection: Rect,
    screen: Rect,
    extent: (f32, f32),
    avoid: Option<Rect>,
) -> Rect {
    let (w, h) = extent;
    let [sx, sy, sw, sh] = selection;
    let [scx, scy, scw, sch] = screen;
    let margin = screen_margin(scw, sch);
    let w = if w.is_finite() {
        w.min((scw - 2.0 * margin).max(0.0)).max(0.0)
    } else {
        0.0
    };
    let h = if h.is_finite() {
        h.min((sch - 2.0 * margin).max(0.0)).max(0.0)
    } else {
        0.0
    };

    let min_x = scx + margin;
    let max_x = (scx + scw - margin - w).max(min_x);
    let x = (sx + sw * 0.5 - w * 0.5).clamp(min_x, max_x);

    let min_y = scy + margin;
    let max_y = (scy + sch - margin - h).max(min_y);
    let sel_gap = if sh.is_finite() && sh > 0.0 && sh < 8.0 * SELECTION_GAP {
        SELECTION_GAP.min(sh * 0.2).max(2.0)
    } else {
        SELECTION_GAP
    };
    let below = sy + sh + sel_gap;
    let above = sy - sel_gap - h;
    let inside = (sy + sh - h - sel_gap).clamp(min_y, max_y);
    let candidates = [below, above, inside];
    let y = candidates
        .into_iter()
        .find(|&y| {
            let in_bounds = y >= min_y && y <= max_y;
            let overlaps = avoid.is_some_and(|a| rects_overlap([x, y, w, h], a));
            in_bounds && !overlaps
        })
        .unwrap_or(inside);

    [x.round(), y.round(), w, h]
}

fn rects_overlap(a: Rect, b: Rect) -> bool {
    a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
}

fn bar_row_starts(bar: Rect, buttons: &[ToolbarButton], button_size: f32) -> Rows {
    let mut rows = row_starts(buttons, bar[2]);
    while rows.count > 1 {
        if bar[3] + 0.5 >= track_height_units_n(rows.count) * button_size {
            break;
        }
        rows.count -= 1;
        if rows.count == 2 {
            rows.starts[1] = wrap_at(buttons, bar[2]).unwrap_or(buttons.len() / 2);
        }
    }
    rows
}

#[derive(Default)]
struct Cell {
    slot: Option<Rect>,
    face: Option<Rect>,
}

/// Walk each row once. A hit slot takes half of the neighbouring gap and
/// the outer slots absorb the track padding. Both compositors can replay
/// this iterator for the icon pass without fitting the rows again.
fn cells(
    bar: Rect,
    buttons: &[ToolbarButton],
    button_size: f32,
) -> impl Iterator<Item = Cell> + Clone + '_ {
    let valid = is_drawable(bar) && is_positive(button_size);
    let rows = bar_row_starts(bar, buttons, button_size);
    let [bx, by, bw, bh] = bar;
    let gap = BUTTON_GAP / BUTTON_SIZE * button_size;
    let pad = PAD_X / BUTTON_SIZE * button_size;
    let row_h = bh / rows.count as f32;
    let mut row = 0;
    let mut cursor = bx + pad;
    buttons.iter().enumerate().map(move |(index, button)| {
        if !valid {
            return Cell::default();
        }
        if rows.starts().get(row + 1) == Some(&index) {
            row += 1;
            cursor = bx + pad;
        }
        let x = cursor;
        let y = by + row as f32 * row_h;
        let width = face_units(&button.face) * button_size;
        cursor += width + gap;
        let end = rows.starts().get(row + 1).copied().unwrap_or(buttons.len());
        let left = if index == rows.starts[row] {
            pad
        } else {
            gap * 0.5
        };
        let right = if index + 1 == end { pad } else { gap * 0.5 };
        let slot_x = x - left;
        let slot_width = (width + left + right).min(bx + bw - slot_x);
        let slot = [slot_x, y, slot_width, row_h];
        if !is_drawable(slot) {
            return Cell::default();
        }
        let h = button_size.min(row_h);
        let face = [x, y + (row_h - h) * 0.5, width.min(bx + bw - x), h];
        Cell {
            slot: Some(slot),
            face: is_drawable(face).then_some(face),
        }
    })
}

/// The hit region for a button, including its share of the surrounding gap.
#[must_use]
pub fn slot_rect(
    bar: Rect,
    buttons: &[ToolbarButton],
    button_size: f32,
    index: usize,
) -> Option<Rect> {
    cells(bar, buttons, button_size).nth(index)?.slot
}

pub(crate) fn button_rects(
    bar: Rect,
    buttons: &[ToolbarButton],
    button_size: f32,
) -> impl Iterator<Item = Option<Rect>> + Clone + '_ {
    cells(bar, buttons, button_size).map(|cell| cell.face)
}

/// The painted button for `index`.
#[must_use]
pub fn button_rect(
    bar: Rect,
    buttons: &[ToolbarButton],
    button_size: f32,
    index: usize,
) -> Option<Rect> {
    button_rects(bar, buttons, button_size).nth(index)?
}

/// Which button `(px, py)` lands on, if any. Disabled buttons are misses.
#[must_use]
pub fn button_at(
    bar: Rect,
    buttons: &[ToolbarButton],
    button_size: f32,
    px: f32,
    py: f32,
) -> Option<usize> {
    if !contains(bar, px, py) {
        return None;
    }
    cells(bar, buttons, button_size)
        .zip(buttons)
        .position(|(cell, button)| button.enabled && cell.slot.is_some_and(|s| contains(s, px, py)))
}

/// Centre a texture within its cell. An unusually wide font or a small
/// display can require a proportional reduction to avoid spilling ink over
/// the button next to it.
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev", test))]
pub(crate) fn glyph_rect([x, y, w, h]: Rect, gw: u32, gh: u32) -> Rect {
    let (gw, gh) = (gw.max(1) as f32, gh.max(1) as f32);
    let factor = (w / gw).min(h / gh).min(1.0);
    let (gw, gh) = (gw * factor, gh * factor);
    let centre = |start: f32, span: f32, extent: f32| {
        let inset = (span - extent).max(0.0);
        (start + inset * 0.5).round().clamp(start, start + inset)
    };
    [centre(x, w, gw), centre(y, h, gh), gw, gh]
}

/// Whether `(px, py)` is anywhere on the track — used to decide that a press
/// belongs to the toolbar and must not start an annotation, even when it landed
/// in the padding between two buttons.
#[must_use]
pub fn hits_toolbar(bar: Rect, px: f32, py: f32) -> bool {
    contains(bar, px, py)
}

/// Corner radius that turns a rectangle this tall into a pill.
#[must_use]
pub fn pill_radius(height: f32) -> f32 {
    if height.is_finite() {
        (height * 0.5).max(0.0)
    } else {
        0.0
    }
}

/// Side of the icon drawn inside a button of this size.
#[must_use]
pub fn icon_extent(button_size: f32) -> u32 {
    if !button_size.is_finite() {
        return 0;
    }
    (button_size * ICON_SCALE).round().max(1.0) as u32
}

/// Point size for a [`ButtonFace::Label`] in a button of this size.
#[must_use]
pub fn label_font_size(button_size: f32) -> f32 {
    if button_size.is_finite() {
        (button_size * LABEL_FONT_SCALE).clamp(7.0, 14.0)
    } else {
        BUTTON_SIZE * LABEL_FONT_SCALE
    }
}

/// A finite, strictly positive size. Spelled out rather than written as
/// `!(size > 0.0)` so the NaN case — which must also be rejected — is visible.
fn is_positive(value: f32) -> bool {
    value.is_finite() && value > 0.0
}

fn is_drawable(rect: Rect) -> bool {
    let [x, y, w, h] = rect;
    x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0
}

fn contains(rect: Rect, px: f32, py: f32) -> bool {
    let [x, y, w, h] = rect;
    is_drawable(rect) && px >= x && px <= x + w && py >= y && py <= y + h
}

// ---------------------------------------------------------------------------
// Icon rasterization
// ---------------------------------------------------------------------------

/// One primitive of an icon, in a unit square with `y` growing downwards.
///
/// Every icon is a union of these, evaluated as a signed distance field. Union
/// is `min`, which is why nothing here needs a painter's algorithm: the whole
/// glyph is one distance, and one distance anti-aliases in one step.
#[derive(Clone, Copy, Debug)]
enum Shape {
    /// A round-capped stroke from `a` to `b` of half-width `r`.
    Capsule { a: [f32; 2], b: [f32; 2], r: f32 },
    /// A circle outline of radius `rad`, half-width `r`.
    Ring { c: [f32; 2], rad: f32, r: f32 },
    /// A solid disc.
    Disc { c: [f32; 2], rad: f32 },
    /// The right half of a solid disc — the "invert" glyph's filled side.
    HalfDisc { c: [f32; 2], rad: f32 },
    /// A rectangle outline of half-width `r`.
    Frame {
        min: [f32; 2],
        max: [f32; 2],
        r: f32,
    },
    /// A solid rectangle.
    Fill { min: [f32; 2], max: [f32; 2] },
}

impl Shape {
    /// Widen any stroke thinner than `min_r` (in unit coordinates) up to it.
    ///
    /// Strokes are specified as a fraction of the icon, so at the small end of
    /// the size range a hairline lands between two pixel centres and rasterises
    /// to a smear of half-lit pixels — the "thinner stroke" button in
    /// particular disappeared entirely at the 15px floor. Holding every stroke
    /// to a little under a pixel of half-width keeps each glyph solid at every
    /// size the toolbar is ever drawn at, while leaving the *relative* weights
    /// (thin bar versus fat bar) intact.
    fn with_min_stroke(self, min_r: f32) -> Self {
        match self {
            Self::Capsule { a, b, r } => Self::Capsule {
                a,
                b,
                r: r.max(min_r),
            },
            Self::Ring { c, rad, r } => Self::Ring {
                c,
                rad,
                r: r.max(min_r),
            },
            Self::Frame { min, max, r } => Self::Frame {
                min,
                max,
                r: r.max(min_r),
            },
            other => other,
        }
    }

    /// Signed distance from `p`, negative inside.
    fn distance(&self, p: [f32; 2]) -> f32 {
        match *self {
            Self::Capsule { a, b, r } => sd_segment(p, a, b) - r,
            Self::Ring { c, rad, r } => (length(sub(p, c)) - rad).abs() - r,
            Self::Disc { c, rad } => length(sub(p, c)) - rad,
            Self::HalfDisc { c, rad } => (length(sub(p, c)) - rad).max(c[0] - p[0]),
            Self::Frame { min, max, r } => sd_box(p, min, max).abs() - r,
            Self::Fill { min, max } => sd_box(p, min, max),
        }
    }
}

fn sub(a: [f32; 2], b: [f32; 2]) -> [f32; 2] {
    [a[0] - b[0], a[1] - b[1]]
}

fn length(v: [f32; 2]) -> f32 {
    (v[0] * v[0] + v[1] * v[1]).sqrt()
}

fn sd_segment(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let pa = sub(p, a);
    let ba = sub(b, a);
    let denom = ba[0] * ba[0] + ba[1] * ba[1];
    let t = if denom > f32::EPSILON {
        ((pa[0] * ba[0] + pa[1] * ba[1]) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    length([pa[0] - ba[0] * t, pa[1] - ba[1] * t])
}

fn sd_box(p: [f32; 2], min: [f32; 2], max: [f32; 2]) -> f32 {
    let c = [(min[0] + max[0]) * 0.5, (min[1] + max[1]) * 0.5];
    let half = [(max[0] - min[0]) * 0.5, (max[1] - min[1]) * 0.5];
    let q = [(p[0] - c[0]).abs() - half[0], (p[1] - c[1]).abs() - half[1]];
    let outside = length([q[0].max(0.0), q[1].max(0.0)]);
    outside + q[0].max(q[1]).min(0.0)
}

/// Half-width of an ordinary icon stroke, in unit coordinates.
const STROKE: f32 = 0.048;

/// Half-width, in *pixels*, below which a stroke stops rasterising to anything
/// solid. See [`Shape::with_min_stroke`].
const MIN_STROKE_PX: f32 = 0.85;

/// Sample an arc into capsules. `from`/`to` are radians in the icon's
/// y-down frame, where `-PI/2` points at the top of the square.
fn arc(out: &mut Vec<Shape>, c: [f32; 2], rad: f32, from: f32, to: f32, r: f32) {
    const STEPS: usize = 12;
    let mut previous = [c[0] + rad * from.cos(), c[1] + rad * from.sin()];
    for i in 1..=STEPS {
        let t = from + (to - from) * i as f32 / STEPS as f32;
        let next = [c[0] + rad * t.cos(), c[1] + rad * t.sin()];
        out.push(Shape::Capsule {
            a: previous,
            b: next,
            r,
        });
        previous = next;
    }
}

fn shapes_for(icon: ToolbarIcon) -> Vec<Shape> {
    use std::f32::consts::PI;
    let s = STROKE;
    match icon {
        ToolbarIcon::Pencil => vec![
            // Barrel, then the exposed nib at its lower-left end.
            Shape::Capsule {
                a: [0.34, 0.66],
                b: [0.74, 0.26],
                r: 0.085,
            },
            Shape::Capsule {
                a: [0.22, 0.78],
                b: [0.33, 0.67],
                r: 0.035,
            },
        ],
        ToolbarIcon::Scroll => vec![
            Shape::Frame {
                min: [0.24, 0.14],
                max: [0.76, 0.86],
                r: s,
            },
            Shape::Capsule {
                a: [0.5, 0.34],
                b: [0.5, 0.68],
                r: s,
            },
            Shape::Capsule {
                a: [0.36, 0.54],
                b: [0.5, 0.68],
                r: s,
            },
            Shape::Capsule {
                a: [0.64, 0.54],
                b: [0.5, 0.68],
                r: s,
            },
        ],
        ToolbarIcon::Line => vec![Shape::Capsule {
            a: [0.22, 0.78],
            b: [0.78, 0.22],
            r: s,
        }],
        ToolbarIcon::Arrow => vec![
            Shape::Capsule {
                a: [0.78, 0.22],
                b: [0.26, 0.74],
                r: s,
            },
            Shape::Capsule {
                a: [0.26, 0.74],
                b: [0.26, 0.50],
                r: s,
            },
            Shape::Capsule {
                a: [0.26, 0.74],
                b: [0.50, 0.74],
                r: s,
            },
        ],
        ToolbarIcon::RectOutline => vec![Shape::Frame {
            min: [0.22, 0.28],
            max: [0.78, 0.72],
            r: s,
        }],
        ToolbarIcon::RectFilled => vec![Shape::Fill {
            min: [0.22, 0.28],
            max: [0.78, 0.72],
        }],
        ToolbarIcon::Ellipse => vec![Shape::Ring {
            c: [0.5, 0.5],
            rad: 0.28,
            r: s,
        }],
        ToolbarIcon::Marker => vec![
            // A fat barrel and a square chisel nib, so it never reads as the
            // pencil next to it.
            Shape::Capsule {
                a: [0.38, 0.62],
                b: [0.74, 0.26],
                r: 0.115,
            },
            Shape::Fill {
                min: [0.17, 0.66],
                max: [0.36, 0.85],
            },
        ],
        ToolbarIcon::Text => vec![
            Shape::Capsule {
                a: [0.24, 0.27],
                b: [0.76, 0.27],
                r: s,
            },
            Shape::Capsule {
                a: [0.50, 0.27],
                b: [0.50, 0.76],
                r: s,
            },
        ],
        ToolbarIcon::Counter => vec![
            Shape::Ring {
                c: [0.5, 0.5],
                rad: 0.31,
                r: s,
            },
            // A numeral one inside the bubble.
            Shape::Capsule {
                a: [0.52, 0.32],
                b: [0.52, 0.68],
                r: 0.04,
            },
            Shape::Capsule {
                a: [0.40, 0.42],
                b: [0.52, 0.32],
                r: 0.035,
            },
        ],
        ToolbarIcon::Pixelate => {
            // A 4x4 board of tiles: the one icon that has to read as
            // "resolution thrown away".
            let mut shapes = Vec::with_capacity(16);
            let cell = 0.145;
            let gap = 0.035;
            let start = 0.5 - (4.0 * cell + 3.0 * gap) * 0.5;
            for row in 0..4 {
                for col in 0..4 {
                    if (row + col) % 2 == 1 {
                        continue;
                    }
                    let x = start + col as f32 * (cell + gap);
                    let y = start + row as f32 * (cell + gap);
                    shapes.push(Shape::Fill {
                        min: [x, y],
                        max: [x + cell, y + cell],
                    });
                }
            }
            // The empty squares still need a board to sit on.
            for row in 0..4 {
                for col in 0..4 {
                    if (row + col) % 2 == 0 {
                        continue;
                    }
                    let x = start + col as f32 * (cell + gap);
                    let y = start + row as f32 * (cell + gap);
                    shapes.push(Shape::Frame {
                        min: [x + 0.012, y + 0.012],
                        max: [x + cell - 0.012, y + cell - 0.012],
                        r: 0.012,
                    });
                }
            }
            shapes
        }
        ToolbarIcon::Invert => vec![
            Shape::Ring {
                c: [0.5, 0.5],
                rad: 0.30,
                r: s,
            },
            Shape::HalfDisc {
                c: [0.5, 0.5],
                rad: 0.30,
            },
        ],
        ToolbarIcon::Thinner => vec![Shape::Capsule {
            a: [0.24, 0.5],
            b: [0.76, 0.5],
            r: 0.028,
        }],
        ToolbarIcon::Thicker => vec![Shape::Capsule {
            a: [0.24, 0.5],
            b: [0.76, 0.5],
            r: 0.105,
        }],
        ToolbarIcon::Color => vec![Shape::Disc {
            c: [0.5, 0.5],
            rad: 0.30,
        }],
        ToolbarIcon::Undo => {
            // An arc over the top, from right to left, with the head on the
            // left end pointing down — the direction of travel.
            let mut shapes = Vec::new();
            arc(&mut shapes, [0.5, 0.58], 0.26, PI, 2.0 * PI, s);
            shapes.push(Shape::Capsule {
                a: [0.24, 0.58],
                b: [0.15, 0.44],
                r: s,
            });
            shapes.push(Shape::Capsule {
                a: [0.24, 0.58],
                b: [0.36, 0.47],
                r: s,
            });
            shapes
        }
        ToolbarIcon::Redo => {
            let mut shapes = Vec::new();
            arc(&mut shapes, [0.5, 0.58], 0.26, PI, 2.0 * PI, s);
            shapes.push(Shape::Capsule {
                a: [0.76, 0.58],
                b: [0.85, 0.44],
                r: s,
            });
            shapes.push(Shape::Capsule {
                a: [0.76, 0.58],
                b: [0.64, 0.47],
                r: s,
            });
            shapes
        }
        ToolbarIcon::Copy => vec![
            Shape::Frame {
                min: [0.19, 0.19],
                max: [0.62, 0.62],
                r: s * 0.85,
            },
            Shape::Frame {
                min: [0.38, 0.38],
                max: [0.81, 0.81],
                r: s * 0.85,
            },
        ],
        ToolbarIcon::Save => vec![
            // A floppy: body, shutter, label.
            Shape::Frame {
                min: [0.20, 0.20],
                max: [0.80, 0.80],
                r: s * 0.85,
            },
            Shape::Fill {
                min: [0.34, 0.20],
                max: [0.66, 0.40],
            },
            Shape::Frame {
                min: [0.32, 0.56],
                max: [0.68, 0.80],
                r: s * 0.7,
            },
        ],
        ToolbarIcon::Close => vec![
            Shape::Capsule {
                a: [0.28, 0.28],
                b: [0.72, 0.72],
                r: s,
            },
            Shape::Capsule {
                a: [0.72, 0.28],
                b: [0.28, 0.72],
                r: s,
            },
        ],
    }
}

/// Rasterise `icon` into a straight-alpha RGBA square of `px` on a side,
/// tinted `ink`.
///
/// The coverage comes from the distance field directly — a pixel one unit
/// inside the shape is opaque, one unit outside is clear, and the band between
/// is the anti-aliasing. That is why the icons stay crisp at the 15px floor and
/// at the 30px nominal size without a single hand-tuned bitmap.
#[must_use]
pub fn icon_rgba(icon: ToolbarIcon, px: u32, ink: [u8; 4]) -> (Vec<u8>, u32, u32) {
    if px == 0 {
        return (Vec::new(), 0, 0);
    }
    let side = px as f32;
    let shapes: Vec<Shape> = shapes_for(icon)
        .into_iter()
        .map(|shape| shape.with_min_stroke(MIN_STROKE_PX / side))
        .collect();
    let mut pixels = vec![0u8; (px * px * 4) as usize];
    for y in 0..px {
        for x in 0..px {
            let p = [(x as f32 + 0.5) / side, (y as f32 + 0.5) / side];
            let mut distance = f32::MAX;
            for shape in &shapes {
                distance = distance.min(shape.distance(p));
            }
            // Distances are in unit space; one pixel is `1.0 / side` of it.
            let coverage = (0.5 - distance * side).clamp(0.0, 1.0);
            if coverage <= 0.0 {
                continue;
            }
            let alpha = (f32::from(ink[3]) * coverage).round().clamp(0.0, 255.0) as u8;
            let offset = ((y * px + x) * 4) as usize;
            pixels[offset] = ink[0];
            pixels[offset + 1] = ink[1];
            pixels[offset + 2] = ink[2];
            pixels[offset + 3] = alpha;
        }
    }
    if icon == ToolbarIcon::Color {
        overlay_swatch_ring(&mut pixels, px, swatch_ring_ink(ink));
    }
    (pixels, px, px)
}

/// Hairline around a color swatch so a fill close to the track still reads.
#[must_use]
pub fn swatch_ring_ink(fill: [u8; 4]) -> [u8; 4] {
    let y = 0.2126 * f32::from(fill[0]) + 0.7152 * f32::from(fill[1]) + 0.0722 * f32::from(fill[2]);
    let a = fill[3];
    if y >= 128.0 {
        [28, 28, 32, a]
    } else {
        [245, 245, 248, a]
    }
}

fn overlay_swatch_ring(pixels: &mut [u8], px: u32, ink: [u8; 4]) {
    let side = px as f32;
    let r = 0.30;
    for y in 0..px {
        for x in 0..px {
            let dx = (x as f32 + 0.5) / side - 0.5;
            let dy = (y as f32 + 0.5) / side - 0.5;
            let d = (dx * dx + dy * dy).sqrt() - r;
            let coverage = (0.5 - d.abs() * side).clamp(0.0, 1.0);
            if coverage <= 0.0 {
                continue;
            }
            let alpha = (f32::from(ink[3]) * coverage).round().clamp(0.0, 255.0) as u8;
            if alpha == 0 {
                continue;
            }
            let offset = ((y * px + x) * 4) as usize;
            pixels[offset] = ink[0];
            pixels[offset + 1] = ink[1];
            pixels[offset + 2] = ink[2];
            pixels[offset + 3] = alpha.max(pixels[offset + 3]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn row(count: usize) -> Vec<ToolbarButton> {
        (0..count)
            .map(|_| ToolbarButton::icon(ToolbarIcon::Line))
            .collect()
    }

    const SCREEN: Rect = [0.0, 0.0, 1920.0, 1080.0];

    #[test]
    fn resizing_a_crop_keeps_wrapping_paint_and_pointer_targets_in_sync() {
        let mut buttons = row(23);
        let size_chip = 11;
        buttons[size_chip] = ToolbarButton::label("3×3").available(true);
        let mut enlarged = buttons.clone();
        enlarged[size_chip] = ToolbarButton::label("3840×2160").available(true);
        assert!(
            face_units(&ToolbarButton::label("GIF").face) < face_units(&buttons[size_chip].face)
        );

        for (width, rows) in [(1120.0, 1), (340.0, 2), (187.0, 3)] {
            let size = fit_button_size(&buttons, width);
            assert_eq!(wrap_row_count(&buttons, width), rows);
            assert_eq!(size, fit_button_size(&enlarged, width));
            let extent = track_extent_for(&buttons, size, width);
            assert!(extent.0 <= width + 1e-3);
            let bar = place([0.0, 0.0, 40.0, 40.0], SCREEN, extent);
            for (index, rect) in button_rects(bar, &buttons, size).enumerate() {
                let cell @ [x, y, w, h] = rect.unwrap();
                assert_eq!(rect, button_rect(bar, &enlarged, size, index));
                let slot = slot_rect(bar, &buttons, size, index).unwrap();
                let (px, py) = (x + w * 0.5, y + h * 0.5);
                assert!(contains(slot, px, py));
                assert_eq!(button_at(bar, &enlarged, size, px, py), Some(index));
                let [gx, gy, gw, gh] = glyph_rect(cell, 162, 34);
                assert!(gx >= x && gy >= y);
                assert!(gx + gw <= x + w + 1e-3 && gy + gh <= y + h + 1e-3);
            }
        }
    }

    #[test]
    fn a_full_size_strip_is_as_wide_as_its_parts() {
        let buttons = row(4);
        let (w, h) = track_extent(&buttons, BUTTON_SIZE);
        assert!((w - (4.0 * BUTTON_SIZE + 3.0 * BUTTON_GAP + 2.0 * PAD_X)).abs() < 1e-3);
        assert!((h - (BUTTON_SIZE + 2.0 * PAD_Y)).abs() < 1e-3);
    }

    #[test]
    fn a_label_cell_is_wider_than_an_icon_cell() {
        let mut buttons = row(2);
        buttons.push(ToolbarButton::label("1920x1080"));
        let icon = button_rect(
            place(
                [100.0, 100.0, 400.0, 300.0],
                SCREEN,
                track_extent(&buttons, BUTTON_SIZE),
            ),
            &buttons,
            BUTTON_SIZE,
            0,
        )
        .unwrap();
        let label = button_rect(
            place(
                [100.0, 100.0, 400.0, 300.0],
                SCREEN,
                track_extent(&buttons, BUTTON_SIZE),
            ),
            &buttons,
            BUTTON_SIZE,
            2,
        )
        .unwrap();
        assert!(label[2] > icon[2]);
        assert!((label[2] - icon[2] * LABEL_UNITS).abs() < 1e-3);
    }

    #[test]
    fn buttons_never_leave_the_track() {
        let buttons = row(20);
        let size = fit_button_size(&buttons, SCREEN[2] - 2.0 * SCREEN_MARGIN);
        let bar = place(
            [200.0, 200.0, 800.0, 400.0],
            SCREEN,
            track_extent(&buttons, size),
        );
        for index in 0..buttons.len() {
            let [x, y, w, h] = button_rect(bar, &buttons, size, index).expect("button in range");
            assert!(
                x >= bar[0] - 1e-3,
                "button {index} starts left of the track"
            );
            assert!(
                x + w <= bar[0] + bar[2] + 1e-3,
                "button {index} runs past the track"
            );
            assert!(y >= bar[1] - 1e-3 && y + h <= bar[1] + bar[3] + 1e-3);
        }
        assert_eq!(button_rect(bar, &buttons, size, buttons.len()), None);
    }

    #[test]
    fn slots_tile_the_track_without_seams() {
        let buttons = {
            let mut b = row(3);
            b.insert(1, ToolbarButton::label("640x480"));
            b
        };
        let bar = place(
            [0.0, 0.0, 600.0, 400.0],
            SCREEN,
            track_extent(&buttons, BUTTON_SIZE),
        );
        let mut previous_right = bar[0];
        for index in 0..buttons.len() {
            let [x, _, w, _] = slot_rect(bar, &buttons, BUTTON_SIZE, index).expect("slot in range");
            assert!(
                (x - previous_right).abs() < 1e-3,
                "seam before slot {index}: {x} vs {previous_right}"
            );
            previous_right = x + w;
        }
        assert!((previous_right - (bar[0] + bar[2])).abs() < 1e-3);
    }

    /// The hover cue eases in on a button index, and that index must be the
    /// one the hit test names for the same pixels — the envelope is draw
    /// strength only, so no rectangle the pointer resolves against may move
    /// when a button is marked hovered.
    #[test]
    fn the_hover_key_is_the_hit_tested_button_and_hover_never_moves_geometry() {
        let mut buttons = row(6);
        buttons[2] = ToolbarButton::label("640x480");
        buttons[4].enabled = false;
        let bar = place(
            [0.0, 0.0, 600.0, 400.0],
            SCREEN,
            track_extent(&buttons, BUTTON_SIZE),
        );
        assert_eq!(hovered_key(&buttons), None, "no flag, no key");

        for index in [0, 1, 3, 5] {
            let mut hovered = buttons.clone();
            hovered[index].hovered = true;
            assert_eq!(hovered_key(&hovered), Some(index));

            // The key the wash eases in on is the button `button_at` names
            // for a point over the painted rect.
            let [x, y, w, h] = button_rect(bar, &hovered, BUTTON_SIZE, index).unwrap();
            assert_eq!(
                button_at(bar, &hovered, BUTTON_SIZE, x + w * 0.5, y + h * 0.5),
                Some(index)
            );

            // Hover state is invisible to geometry: every rectangle the hit
            // test resolves is byte-identical with the flag on or off, so
            // eased alpha can never move the click target.
            for other in 0..buttons.len() {
                assert_eq!(
                    slot_rect(bar, &hovered, BUTTON_SIZE, other),
                    slot_rect(bar, &buttons, BUTTON_SIZE, other)
                );
                assert_eq!(
                    button_rect(bar, &hovered, BUTTON_SIZE, other),
                    button_rect(bar, &buttons, BUTTON_SIZE, other)
                );
            }
            assert_eq!(
                track_extent(&hovered, BUTTON_SIZE),
                track_extent(&buttons, BUTTON_SIZE)
            );
        }

        // Even a (never published) hovered flag on a disabled cell cannot
        // make the hit test swallow the click that belongs behind it.
        let mut hovered = buttons.clone();
        hovered[4].hovered = true;
        assert_eq!(hovered_key(&hovered), Some(4));
        let [x, y, w, h] = button_rect(bar, &hovered, BUTTON_SIZE, 4).unwrap();
        assert_eq!(
            button_at(bar, &hovered, BUTTON_SIZE, x + w * 0.5, y + h * 0.5),
            None
        );

        // The appear ease keeps the identical discipline, and by
        // construction: the envelope lives on the compositors, never on this
        // model — a model-side envelope would restart on every hover
        // republish (the round-16 rejection) — so no alpha it computes can
        // reach a rectangle the hit test resolves. Pin the absence; the
        // needles are runtime-assembled so this test cannot match its own
        // source.
        let model = include_str!("screenshot_toolbar.rs")
            .split(concat!("pub struct Screenshot", "Toolbar {"))
            .nth(1)
            .expect("the toolbar model")
            .split('}')
            .next()
            .expect("the toolbar model's body");
        assert!(
            model.contains(concat!("hover", "_ease")),
            "the slice must be the model's body"
        );
        assert!(
            !model.contains(concat!("Appear", "Ease")),
            "the appear ease is compositor draw state; the model must not carry it"
        );
    }

    #[test]
    fn an_appearing_strip_eases_in_over_the_appear_duration() {
        let mut ease = AppearEase::default();
        let t0 = Instant::now();

        // The frame the strip appears on consumes no time: it draws fully
        // transparent, and the pump must stay armed or an idle screen would
        // sleep through the whole ease.
        assert_eq!(ease.advance(t0, true, true), 0.0);
        assert!(ease.animating());

        // Mid-travel: half the duration in, ease-out quad reads 0.75.
        ease.advance(t0 + Duration::from_millis(30), true, true);
        let mid = ease.advance(t0 + Duration::from_millis(60), true, true);
        assert!((mid - 0.75).abs() < 1e-3, "half-way alpha {mid}");
        assert!(ease.animating());

        // Completion: full strength, and nothing left to pump.
        ease.advance(t0 + Duration::from_millis(90), true, true);
        assert_eq!(
            ease.advance(t0 + Duration::from_millis(120), true, true),
            1.0
        );
        assert!(!ease.animating());

        // The multiplier is clamped, not sprung: however much time passes,
        // it settles at exactly full strength and never overshoots.
        assert_eq!(ease.advance(t0 + Duration::from_secs(5), true, true), 1.0);
        assert!(!ease.animating());
    }

    #[test]
    fn motion_off_draws_the_strip_full_on_its_first_frame() {
        let mut ease = AppearEase::default();
        let t0 = Instant::now();

        assert_eq!(ease.advance(t0, true, false), 1.0);
        // One frame and no more: reduced motion must not keep the pump
        // armed for an ease nothing performs.
        assert!(!ease.animating());

        // Toggling motion on afterwards does not replay the ease.
        assert_eq!(
            ease.advance(t0 + Duration::from_millis(16), true, true),
            1.0
        );
        assert!(!ease.animating());
    }

    #[test]
    fn a_withdrawn_strip_eases_in_fresh_when_it_returns() {
        let t0 = Instant::now();

        // Mid-flight: the strip is withdrawn, and it is gone on the spot,
        // envelope and all — disappearing is not eased.
        let mut ease = AppearEase::default();
        ease.advance(t0, true, true);
        ease.advance(t0 + Duration::from_millis(30), true, true);
        assert_eq!(
            ease.advance(t0 + Duration::from_millis(46), false, true),
            0.0
        );
        assert!(!ease.animating());

        // Coming back it starts over from transparent rather than resuming
        // where the withdrawn strip left off.
        assert_eq!(
            ease.advance(t0 + Duration::from_millis(62), true, true),
            0.0
        );
        assert!(ease.animating());

        // The same holds for a strip that had fully settled: the withdraw
        // clears the settled envelope, so the returning strip eases in
        // instead of popping back at full alpha.
        let mut ease = AppearEase::default();
        ease.advance(t0, true, true);
        for step in 1..=4 {
            ease.advance(t0 + Duration::from_millis(30 * step), true, true);
        }
        assert_eq!(
            ease.advance(t0 + Duration::from_millis(150), true, true),
            1.0
        );
        ease.advance(t0 + Duration::from_millis(166), false, true);
        assert_eq!(
            ease.advance(t0 + Duration::from_millis(182), true, true),
            0.0
        );
        assert!(ease.animating());
    }

    #[test]
    fn a_republished_strip_keeps_its_envelope() {
        // Presence is the only key: the window manager republishes the strip
        // on every hover move, and as long as it stays published the ease
        // must ride through every one of them — a restart per republish is
        // the stutter the compositor-side keying exists to prevent.
        let mut ease = AppearEase::default();
        let t0 = Instant::now();
        assert_eq!(ease.advance(t0, true, true), 0.0);
        let mut previous = 0.0;
        for step in 1..=4u64 {
            // Each advance stands in for a frame drawn against a republished
            // strip: same presence, new content.
            let alpha = ease.advance(t0 + Duration::from_millis(30 * step), true, true);
            assert!(alpha > previous, "frame {step} must not restart the ease");
            previous = alpha;
        }
        assert_eq!(previous, 1.0);
        assert!(!ease.animating());
    }

    #[test]
    fn a_stalled_frame_catches_up_only_a_capped_step() {
        let mut ease = AppearEase::default();
        let t0 = Instant::now();
        assert_eq!(ease.advance(t0, true, true), 0.0);

        // Five idle seconds — a screen asleep behind the render gate — must
        // not finish the ease in one jump: the capped step fast-forwards
        // one 50ms frame's worth.
        let alpha = ease.advance(t0 + Duration::from_secs(5), true, true);
        let expected = appear_ease_out(0.05 / APPEAR_DURATION.as_secs_f32());
        assert!((alpha - expected).abs() < 1e-3, "capped alpha {alpha}");
        assert!(ease.animating());
    }

    #[test]
    fn a_painted_button_sits_inside_the_slot_that_hit_tests_it() {
        let buttons = row(6);
        let bar = place(
            [0.0, 0.0, 600.0, 400.0],
            SCREEN,
            track_extent(&buttons, BUTTON_SIZE),
        );
        for index in 0..buttons.len() {
            let [sx, sy, sw, sh] = slot_rect(bar, &buttons, BUTTON_SIZE, index).unwrap();
            let [bx, by, bw, bh] = button_rect(bar, &buttons, BUTTON_SIZE, index).unwrap();
            assert!(
                bx >= sx - 1e-3 && bx + bw <= sx + sw + 1e-3,
                "button {index}"
            );
            assert!(
                by >= sy - 1e-3 && by + bh <= sy + sh + 1e-3,
                "button {index}"
            );
            assert_eq!(
                button_at(bar, &buttons, BUTTON_SIZE, bx + bw * 0.5, by + bh * 0.5),
                Some(index)
            );
        }
    }

    #[test]
    fn clicks_outside_the_track_and_on_disabled_cells_hit_nothing() {
        let mut buttons = row(3);
        buttons[1].enabled = false;
        let bar = place(
            [0.0, 0.0, 600.0, 400.0],
            SCREEN,
            track_extent(&buttons, BUTTON_SIZE),
        );
        let [x, y, w, h] = bar;
        assert_eq!(
            button_at(bar, &buttons, BUTTON_SIZE, x - 2.0, y + 2.0),
            None
        );
        assert_eq!(
            button_at(bar, &buttons, BUTTON_SIZE, x + w + 2.0, y + 2.0),
            None
        );
        assert_eq!(
            button_at(bar, &buttons, BUTTON_SIZE, x + 2.0, y - 2.0),
            None
        );
        assert_eq!(
            button_at(bar, &buttons, BUTTON_SIZE, x + 2.0, y + h + 2.0),
            None
        );

        let disabled = button_rect(bar, &buttons, BUTTON_SIZE, 1).unwrap();
        assert_eq!(
            button_at(
                bar,
                &buttons,
                BUTTON_SIZE,
                disabled[0] + disabled[2] * 0.5,
                disabled[1] + disabled[3] * 0.5
            ),
            None,
            "a disabled cell must let the click through"
        );
        // …but it is still part of the strip, so a press there is the
        // toolbar's and must not start drawing on the canvas.
        assert!(hits_toolbar(
            bar,
            disabled[0] + disabled[2] * 0.5,
            disabled[1] + disabled[3] * 0.5
        ));
    }

    #[test]
    fn the_strip_prefers_the_space_under_the_selection() {
        let buttons = row(5);
        let extent = track_extent(&buttons, BUTTON_SIZE);
        let selection = [500.0, 300.0, 400.0, 200.0];
        let bar = place(selection, SCREEN, extent);
        assert!(
            bar[1] >= selection[1] + selection[3],
            "strip must sit below"
        );
        // Centred on the selection.
        assert!(
            ((bar[0] + bar[2] * 0.5) - (selection[0] + selection[2] * 0.5)).abs() <= 1.0,
            "strip must be centred on the selection"
        );
    }

    #[test]
    fn the_strip_gives_way_to_a_bottom_hint_chip() {
        let buttons = row(5);
        let extent = track_extent(&buttons, BUTTON_SIZE);
        let selection = [700.0, 900.0, 400.0, 80.0];
        let hint = [760.0, 1000.0, 400.0, 28.0];
        let below = place(selection, SCREEN, extent);
        let avoided = place_avoiding(selection, SCREEN, extent, Some(hint));
        assert!(
            below[1] >= selection[1] + selection[3] || below[1] + below[3] <= hint[1] + hint[3]
        );
        assert!(
            avoided[1] + avoided[3] <= hint[1] || avoided[1] >= hint[1] + hint[3],
            "avoided strip {avoided:?} still overlaps hint {hint:?}"
        );
    }

    #[test]
    fn a_selection_against_the_bottom_pushes_the_strip_above_it() {
        let buttons = row(5);
        let extent = track_extent(&buttons, BUTTON_SIZE);
        let selection = [500.0, 900.0, 400.0, 175.0];
        let bar = place(selection, SCREEN, extent);
        assert!(
            bar[1] + bar[3] <= selection[1],
            "strip must sit above the selection, got y={} h={}",
            bar[1],
            bar[3]
        );
    }

    #[test]
    fn a_fullscreen_selection_keeps_the_strip_on_screen() {
        let buttons = row(20);
        let size = fit_button_size(&buttons, SCREEN[2] - 2.0 * SCREEN_MARGIN);
        let extent = track_extent(&buttons, size);
        let bar = place([0.0, 0.0, 1920.0, 1080.0], SCREEN, extent);
        assert!(bar[0] >= SCREEN_MARGIN - 1e-3);
        assert!(bar[1] >= SCREEN_MARGIN - 1e-3);
        assert!(bar[0] + bar[2] <= SCREEN[2] - SCREEN_MARGIN + 1e-3);
        assert!(bar[1] + bar[3] <= SCREEN[3] - SCREEN_MARGIN + 1e-3);
    }

    #[test]
    fn a_selection_at_the_left_edge_does_not_push_the_strip_off_screen() {
        let buttons = row(20);
        let size = fit_button_size(&buttons, SCREEN[2] - 2.0 * SCREEN_MARGIN);
        let extent = track_extent(&buttons, size);
        let bar = place([0.0, 100.0, 40.0, 40.0], SCREEN, extent);
        assert!(bar[0] >= SCREEN_MARGIN - 1e-3);
        assert!(bar[0] + bar[2] <= SCREEN[2] - SCREEN_MARGIN + 1e-3);
    }

    #[test]
    fn buttons_shrink_only_as_far_as_they_stay_legible() {
        let buttons = row(20);
        assert_eq!(fit_button_size(&buttons, 10_000.0), BUTTON_SIZE);
        let narrow = fit_button_size(&buttons, 300.0);
        assert!(narrow > MIN_BUTTON_SIZE);
        assert!(wrap_at(&buttons, 300.0).is_some());
        let wrapped = track_extent_for(&buttons, narrow, 300.0);
        assert!(wrapped.0 <= 300.0 + 1e-3);
        assert!(wrapped.1 > track_height_units() * narrow);
        let middling = fit_button_size(&buttons, 600.0);
        assert!(middling > MIN_BUTTON_SIZE && middling < BUTTON_SIZE);
        assert!(wrap_at(&buttons, 600.0).is_none());
        assert!(track_extent(&buttons, middling).0 <= 600.0 + 1e-3);
        let cramped = fit_button_size(&buttons, 80.0);
        assert!(cramped < MIN_BUTTON_SIZE);
        assert!(cramped >= 8.0);
    }

    #[test]
    fn a_strip_that_cannot_fit_one_row_wraps_and_still_hits() {
        let buttons = row(20);
        let max_w = 280.0;
        let size = fit_button_size(&buttons, max_w);
        let extent = track_extent_for(&buttons, size, max_w);
        let bar = place([100.0, 100.0, 80.0, 80.0], [0.0, 0.0, 320.0, 400.0], extent);
        let split = wrap_at(&buttons, bar[2]).expect("two rows");
        let top = button_rect(bar, &buttons, size, 0).unwrap();
        let bottom = button_rect(bar, &buttons, size, split).unwrap();
        assert!(bottom[1] > top[1] + top[3] * 0.5, "second row sits below");
        assert_eq!(
            button_at(
                bar,
                &buttons,
                size,
                top[0] + top[2] * 0.5,
                top[1] + top[3] * 0.5
            ),
            Some(0)
        );
        assert_eq!(
            button_at(
                bar,
                &buttons,
                size,
                bottom[0] + bottom[2] * 0.5,
                bottom[1] + bottom[3] * 0.5
            ),
            Some(split)
        );
    }

    #[test]
    fn a_very_narrow_strip_wraps_to_three_rows() {
        let buttons = row(18);
        let max_w = 90.0;
        assert_eq!(wrap_row_count(&buttons, max_w), 3);
        let size = fit_button_size(&buttons, max_w);
        let extent = track_extent_for(&buttons, size, max_w);
        assert!(extent.1 > track_height_units_n(2) * size);
        let bar = place([10.0, 10.0, 40.0, 40.0], [0.0, 0.0, 200.0, 400.0], extent);
        let top = button_rect(bar, &buttons, size, 0).unwrap();
        let mid = button_rect(bar, &buttons, size, 6).unwrap();
        let bot = button_rect(bar, &buttons, size, 12).unwrap();
        assert!(mid[1] > top[1] + top[3] * 0.4);
        assert!(bot[1] > mid[1] + mid[3] * 0.4);
        assert_eq!(
            button_at(
                bar,
                &buttons,
                size,
                bot[0] + bot[2] * 0.5,
                bot[1] + bot[3] * 0.5
            ),
            Some(12)
        );
    }

    #[test]
    fn a_track_taller_than_the_output_is_clamped_into_it() {
        let bar = place(
            [10.0, 10.0, 20.0, 20.0],
            [0.0, 0.0, 80.0, 50.0],
            (200.0, 90.0),
        );
        assert!(bar[2] <= 80.0 - 2.0 * screen_margin(80.0, 50.0) + 1e-3);
        assert!(bar[3] <= 50.0 - 2.0 * screen_margin(80.0, 50.0) + 1e-3);
        assert!(bar[0] >= 0.0 && bar[1] >= 0.0);
        assert!(bar[0] + bar[2] <= 80.0 + 1e-3);
        assert!(bar[1] + bar[3] <= 50.0 + 1e-3);
    }

    #[test]
    fn degenerate_geometry_yields_no_rectangles_instead_of_inverted_ones() {
        let buttons = row(3);
        assert_eq!(
            button_rect([0.0, 0.0, 0.0, 0.0], &buttons, BUTTON_SIZE, 0),
            None
        );
        assert_eq!(
            button_rect([f32::NAN, 0.0, 100.0, 40.0], &buttons, BUTTON_SIZE, 0),
            None
        );
        assert_eq!(slot_rect([0.0, 0.0, 100.0, 40.0], &buttons, 0.0, 0), None);
        assert_eq!(
            button_at([0.0, 0.0, 100.0, 40.0], &[], BUTTON_SIZE, 5.0, 5.0),
            None
        );
        assert_eq!(fit_button_size(&buttons, f32::NAN), BUTTON_SIZE);
        assert_eq!(fit_button_size(&[], 500.0), BUTTON_SIZE);
    }

    #[test]
    fn a_color_swatch_wears_a_contrasting_ring() {
        let light = swatch_ring_ink([240, 240, 240, 255]);
        let dark = swatch_ring_ink([20, 20, 20, 255]);
        assert!(light[0] < 80, "light fill needs a dark ring");
        assert!(dark[0] > 200, "dark fill needs a light ring");
        let (pixels, ..) = icon_rgba(ToolbarIcon::Color, 32, [240, 240, 240, 255]);
        let ringed = pixels
            .chunks_exact(4)
            .filter(|p| p[3] > 200 && p[0] < 80)
            .count();
        assert!(ringed > 0, "the hairline must land on the swatch");
    }

    #[test]
    fn every_icon_rasterises_to_something_visible_and_correctly_tinted() {
        const ICONS: [ToolbarIcon; 20] = [
            ToolbarIcon::Scroll,
            ToolbarIcon::Pencil,
            ToolbarIcon::Line,
            ToolbarIcon::Arrow,
            ToolbarIcon::RectOutline,
            ToolbarIcon::RectFilled,
            ToolbarIcon::Ellipse,
            ToolbarIcon::Marker,
            ToolbarIcon::Text,
            ToolbarIcon::Counter,
            ToolbarIcon::Pixelate,
            ToolbarIcon::Invert,
            ToolbarIcon::Thinner,
            ToolbarIcon::Thicker,
            ToolbarIcon::Color,
            ToolbarIcon::Undo,
            ToolbarIcon::Redo,
            ToolbarIcon::Copy,
            ToolbarIcon::Save,
            ToolbarIcon::Close,
        ];
        for icon in ICONS {
            for px in [MIN_BUTTON_SIZE as u32, 16, 24, 64] {
                let (pixels, w, h) = icon_rgba(icon, px, [200, 40, 90, 255]);
                assert_eq!((w, h), (px, px), "{icon:?} at {px}px");
                assert_eq!(pixels.len(), (px * px * 4) as usize);
                let opaque = pixels.chunks_exact(4).filter(|p| p[3] > 200).count();
                assert!(opaque > 0, "{icon:?} at {px}px rasterised to nothing");
                // Ink is never written into a fully transparent pixel's color,
                // and every covered pixel carries exactly the requested ink.
                for p in pixels.chunks_exact(4).filter(|p| p[3] > 0) {
                    if icon == ToolbarIcon::Color {
                        let rgb = [p[0], p[1], p[2]];
                        let ring = swatch_ring_ink([200, 40, 90, 255]);
                        assert!(
                            rgb == [200, 40, 90] || rgb == [ring[0], ring[1], ring[2]],
                            "{icon:?} tint"
                        );
                    } else {
                        assert_eq!([p[0], p[1], p[2]], [200, 40, 90], "{icon:?} tint");
                    }
                }
            }
        }
    }

    #[test]
    fn an_icon_stays_inside_its_square() {
        // A glyph that bled to the edge would touch the button's rim.
        for icon in [
            ToolbarIcon::Ellipse,
            ToolbarIcon::Close,
            ToolbarIcon::Save,
            ToolbarIcon::Counter,
        ] {
            let px = 64;
            let (pixels, ..) = icon_rgba(icon, px, [255, 255, 255, 255]);
            for i in 0..px {
                for (x, y) in [(0, i), (px - 1, i), (i, 0), (i, px - 1)] {
                    let alpha = pixels[((y * px + x) * 4 + 3) as usize];
                    assert_eq!(alpha, 0, "{icon:?} touches its border at {x},{y}");
                }
            }
        }
    }

    /// Exercise the contact-sheet compositor on every icon and size entirely
    /// in memory, keeping ordinary test runs deterministic and side-effect free.
    #[test]
    fn icon_contact_sheet_composites_every_icon_at_every_size() {
        const ICONS: [ToolbarIcon; 20] = [
            ToolbarIcon::Scroll,
            ToolbarIcon::Pencil,
            ToolbarIcon::Line,
            ToolbarIcon::Arrow,
            ToolbarIcon::RectOutline,
            ToolbarIcon::RectFilled,
            ToolbarIcon::Ellipse,
            ToolbarIcon::Marker,
            ToolbarIcon::Text,
            ToolbarIcon::Counter,
            ToolbarIcon::Pixelate,
            ToolbarIcon::Invert,
            ToolbarIcon::Thinner,
            ToolbarIcon::Thicker,
            ToolbarIcon::Color,
            ToolbarIcon::Undo,
            ToolbarIcon::Redo,
            ToolbarIcon::Copy,
            ToolbarIcon::Save,
            ToolbarIcon::Close,
        ];
        let sizes = [16u32, 24, 48];
        let cell = 56u32;
        let width = cell * ICONS.len() as u32;
        let height = cell * sizes.len() as u32;
        let mut sheet = image::RgbaImage::from_pixel(width, height, image::Rgba([32, 30, 40, 255]));
        let mut covered_pixels = 0usize;
        for (row, px) in sizes.iter().enumerate() {
            for (col, icon) in ICONS.iter().enumerate() {
                let (pixels, w, h) = icon_rgba(*icon, *px, [235, 235, 245, 255]);
                let ox = col as u32 * cell + (cell - w) / 2;
                let oy = row as u32 * cell + (cell - h) / 2;
                let mut cell_covered_pixels = 0usize;
                for y in 0..h {
                    for x in 0..w {
                        let o = ((y * w + x) * 4) as usize;
                        let a = f32::from(pixels[o + 3]) / 255.0;
                        if a > 0.0 {
                            cell_covered_pixels += 1;
                        }
                        let dst = sheet.get_pixel_mut(ox + x, oy + y);
                        for c in 0..3 {
                            dst[c] = (f32::from(dst[c]) * (1.0 - a) + f32::from(pixels[o + c]) * a)
                                as u8;
                        }
                    }
                }
                assert!(
                    cell_covered_pixels > 0,
                    "{icon:?} at {px}px contributed no contact-sheet pixels"
                );
                assert!(
                    (0..h).any(|y| (0..w).any(|x| {
                        let pixel = sheet.get_pixel(ox + x, oy + y);
                        [pixel[0], pixel[1], pixel[2]] != [32, 30, 40]
                    })),
                    "{icon:?} at {px}px did not alter its contact-sheet cell"
                );
                covered_pixels += cell_covered_pixels;
            }
        }
        assert_eq!(sheet.dimensions(), (width, height));
        assert!(covered_pixels > ICONS.len() * sizes.len());
    }

    #[test]
    fn a_zero_size_icon_is_empty_rather_than_a_panic() {
        let (pixels, w, h) = icon_rgba(ToolbarIcon::Line, 0, [255, 255, 255, 255]);
        assert!(pixels.is_empty());
        assert_eq!((w, h), (0, 0));
    }

    #[test]
    fn icon_and_label_metrics_survive_nonsense_sizes() {
        assert_eq!(icon_extent(f32::NAN), 0);
        assert!(icon_extent(BUTTON_SIZE) > 0);
        assert!(label_font_size(f32::NAN) > 0.0);
        assert!(label_font_size(MIN_BUTTON_SIZE) >= 7.0);
        assert_eq!(pill_radius(30.0), 15.0);
        assert_eq!(pill_radius(f32::NAN), 0.0);
        assert_eq!(screen_margin(1920.0, 1080.0), SCREEN_MARGIN);
        assert!(screen_margin(80.0, 50.0) < SCREEN_MARGIN);
        assert!(screen_margin(80.0, 50.0) >= 1.0);
    }

    #[test]
    fn a_tiny_selection_pulls_the_toolbar_closer() {
        let buttons = row(3);
        let extent = track_extent(&buttons, BUTTON_SIZE);
        let large = place([100.0, 100.0, 400.0, 300.0], SCREEN, extent);
        let tiny = place([100.0, 100.0, 80.0, 40.0], SCREEN, extent);
        let large_gap = large[1] - 400.0;
        let tiny_gap = tiny[1] - 140.0;
        assert!(tiny_gap < large_gap);
        assert!(tiny_gap < SELECTION_GAP);
        assert!(tiny_gap >= 2.0);
        assert_eq!(large_gap, SELECTION_GAP);
    }
}
