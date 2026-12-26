//! Geometry for the layout picker's film strip.
//!
//! The picker is drawn as a strip of 35mm film: one cell per layout, each cell
//! holding a line-drawn thumbnail of what that layout does with a screenful of
//! windows, with sprocket holes running along the top and bottom edges.
//!
//! Everything here is pure arithmetic on a screen size and a cell count, which
//! is what lets the two compositors draw the same strip and the window manager
//! hit-test clicks against it without any of them exchanging coordinates.

use crate::backend::{api::LayoutStripButton, compositor_common::ui_theme};

/// A rectangle in screen pixels: `[x, y, w, h]`.
pub type Rect = [f32; 4];

/// One film cell.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cell {
    /// The cell itself, i.e. the piece of film.
    pub cell: Rect,
    /// The exposed frame inside it, which the thumbnail is drawn in.
    pub frame: Rect,
}

/// Where every part of the picker panel goes.
#[derive(Clone, Debug, PartialEq)]
pub struct StripGeometry {
    /// The card the whole picker sits on.
    pub panel: Rect,
    /// Text origin (top-left) of the panel title.
    pub title: [f32; 2],
    /// Per-cell labels when space allows, otherwise zero height.
    pub labels: Rect,
    /// Centre of the combined labels and selection caption.
    pub caption_center: [f32; 2],
    /// Text origin (top-left) of the footer hint.
    pub hint: [f32; 2],
    /// The film base the cells are punched out of.
    pub strip: Rect,
    pub cells: Vec<Cell>,
    /// Catalog index of the first visible frame. Only the active page is drawn.
    first: usize,
    /// Catalog indices of the adjacent pages' first frames, if paged.
    pub(crate) page_starts: Option<[usize; 2]>,
    /// Sprocket holes along the film's top and bottom edges.
    pub sprockets: Vec<Rect>,
    /// Full auto-confirm countdown track; the renderer fills a fraction of it.
    pub countdown: Rect,
}

impl StripGeometry {
    pub(crate) fn visible_cells(&self) -> impl DoubleEndedIterator<Item = (usize, &Cell)> {
        (self.first..self.first + self.cells.len()).zip(&self.cells)
    }

    /// Reuse the caption row, keeping its centre free for the selected name.
    pub(crate) fn page_buttons(&self) -> Option<[(LayoutStripButton, Rect); 2]> {
        let [prev, next] = self.page_starts?;
        let [x, y, width, label_h] = self.labels;
        let top = y + label_h;
        let h = self.countdown[1] - top;
        if label_h <= 0. || width < 198. || h < 24. {
            return None;
        }
        let w = (width * 0.14).clamp(34., 54.).floor();
        Some([
            (LayoutStripButton::Previous(prev), [x, top, w, h - 2.]),
            (
                LayoutStripButton::Next(next),
                [x + width - w, top, w, h - 2.],
            ),
        ])
    }

    pub(crate) fn button_at(
        &self,
        pair: Option<[usize; 2]>,
        x: f32,
        y: f32,
    ) -> Option<LayoutStripButton> {
        if let Some(index) = pair.and_then(|p| self.comparison_at(p, x, y)) {
            return Some(LayoutStripButton::Compare(index));
        }
        self.page_buttons()?
            .into_iter()
            .find_map(|(button, rect)| rect_contains(rect, x, y).then_some(button))
    }

    /// Reserve a stable pair of targets, independent of translated names or
    /// which side is active. Leave space for at least a short timer status.
    pub(crate) fn comparison_buttons(&self) -> Option<[Rect; 2]> {
        let [x, y] = self.title;
        let width = self.strip[2];
        if width < 268. || self.strip[1] - y < 34. {
            return None;
        }
        let w = (width * 0.27).clamp(92., 212.).floor();
        let right = x + width;
        Some([[right - 2. * w - 6., y, w, 30.], [right - w, y, w, 30.]])
    }

    pub(crate) fn comparison_at(&self, pair: [usize; 2], x: f32, y: f32) -> Option<usize> {
        self.comparison_buttons()?
            .into_iter()
            .zip(pair)
            .find_map(|(rect, index)| rect_contains(rect, x, y).then_some(index))
    }

    pub(crate) fn contains(&self, x: f32, y: f32) -> bool {
        rect_contains(self.panel, x, y)
    }
}

/// Corner radius of the panel (theme default; shrinks on a tiny viewport).
pub const PANEL_RADIUS: f32 = 22.0;
/// Corner radius of one film cell.
pub const CELL_RADIUS: f32 = 6.0;
/// Corner radius of a thumbnail's window outline.
pub const WINDOW_RADIUS: f32 = 2.5;
/// Stroke width of the thumbnail outlines.
pub const LINE_WIDTH: f32 = 1.25;

/// Panel corner radius: shrinks on a nested overview so the theme radius cannot eat the card.
#[must_use]
pub fn panel_radius(w: f32, h: f32) -> f32 {
    ui_theme::palette().shrink_panel_radius(w, h)
}

/// Film-cell corner radius, following the painted cell rather than the desktop constant.
#[must_use]
pub fn cell_radius(w: f32, h: f32) -> f32 {
    let m = w.min(h);
    if m.is_finite() && m > 0.0 && m < 8.0 * CELL_RADIUS {
        CELL_RADIUS.min(m * 0.12).max(1.5).min(m * 0.5)
    } else if m.is_finite() && m > 0.0 {
        CELL_RADIUS.min(m * 0.5)
    } else {
        CELL_RADIUS
    }
}

/// Window-outline corner radius inside a thumbnail frame.
#[must_use]
pub fn window_radius(w: f32, h: f32) -> f32 {
    let m = w.min(h);
    if m.is_finite() && m > 0.0 && m < 8.0 * WINDOW_RADIUS {
        WINDOW_RADIUS.min(m * 0.12).max(0.5).min(m * 0.5)
    } else if m.is_finite() && m > 0.0 {
        WINDOW_RADIUS.min(m * 0.5)
    } else {
        WINDOW_RADIUS
    }
}

/// Outline stroke that stays thinner than a tiny thumbnail.
#[must_use]
pub fn line_width(w: f32, h: f32) -> f32 {
    let m = w.min(h);
    if m.is_finite() && m > 0.0 && m < 40.0 {
        LINE_WIDTH.min(m * 0.04).max(0.6).min(m * 0.25)
    } else if m.is_finite() && m > 0.0 {
        LINE_WIDTH.min(m * 0.25)
    } else {
        LINE_WIDTH
    }
}
/// How much larger the selected cell is drawn. Both renderers lift that cell's
/// film and exposed frame about the cell's own centre by this factor, and
/// [`cell_at`] hit-tests the very same rectangles ([`presented_cell`]), so a
/// press lands on the card the eye sees rather than on the film's resting
/// place underneath it.
pub const SELECTED_SCALE: f32 = 1.12;

/// How far the selected cell lifts. A nested overview's cells can be smaller
/// than the 12% overhang [`SELECTED_SCALE`] was tuned for; the lift then
/// follows the cell so it cannot swallow a neighbour whose gap already shrank.
#[must_use]
pub fn selected_scale(cell: Rect) -> f32 {
    let m = cell[2].min(cell[3]);
    if !m.is_finite() || m <= 0.0 {
        1.0
    } else if m < 80.0 {
        1.0 + (SELECTED_SCALE - 1.0) * (m / 80.0)
    } else {
        SELECTED_SCALE
    }
}

/// Padding between the panel edge and its contents.
fn panel_pad(screen_w: f32, screen_h: f32) -> f32 {
    let pad = ui_theme::palette().effective_pad();
    let cap = screen_w.min(screen_h);
    if cap.is_finite() && cap > 0.0 {
        pad.min(cap * 0.08).max(4.0)
    } else {
        pad
    }
}
/// Band reserved for the title line.
const TITLE_H: f32 = 30.0;
/// Band reserved for the selected layout's name, under the strip.
const CAPTION_H: f32 = 30.0;
/// Band reserved for the footer hint.
const HINT_H: f32 = 24.0;
fn text_band(natural: f32, screen_h: f32) -> f32 {
    if screen_h.is_finite() && screen_h > 0.0 && screen_h < 12.0 * natural {
        natural.min(screen_h * 0.1).max(1.0)
    } else {
        natural
    }
}
/// Vertical breathing room between bands.
fn gap_y(screen_h: f32) -> f32 {
    let gap = ui_theme::palette().effective_gap();
    if screen_h.is_finite() && screen_h > 0.0 && screen_h < 12.0 * gap {
        gap.min(screen_h * 0.05).max(2.0)
    } else {
        gap
    }
}
/// Gap between two cells.
const CELL_GAP: f32 = 10.0;
fn cell_gap(screen_w: f32) -> f32 {
    if screen_w.is_finite() && screen_w > 0.0 && screen_w < 24.0 * CELL_GAP {
        CELL_GAP.min(screen_w * 0.02).max(2.0)
    } else {
        CELL_GAP
    }
}
/// Film margin above and below a cell's exposed frame, where the sprocket
/// holes live. Proportional to the cell so the perforation keeps its look
/// from a crowded 1024px screen up to a 4K one.
fn film_margin(cell_w: f32) -> f32 {
    // No 6px floor: a nested viewport can produce cells narrower than that,
    // and a floor larger than the cell used to shove sprockets off the film.
    (cell_w * 0.13).clamp(0.0, 12.0)
}
/// Height of the countdown track.
const COUNTDOWN_H: f32 = 3.0;
fn countdown_h(screen_h: f32) -> f32 {
    if screen_h.is_finite() && screen_h > 0.0 && screen_h < 80.0 {
        COUNTDOWN_H.min(screen_h * 0.02).max(1.0)
    } else {
        COUNTDOWN_H
    }
}

/// Prefer another page to a thumbnail too small to distinguish the windows.
const CELL_W_MIN: f32 = 80.0;
const CELL_W_MAX: f32 = 148.0;
/// Exposed frame aspect: a 16:10 screen.
const FRAME_ASPECT: f32 = 0.625;

fn available_width(screen_w: f32) -> f32 {
    (screen_w * 0.94).min(1560.0).max(screen_w.min(320.0))
}

/// Partition the catalog into balanced, non-overlapping pages. A hover must
/// never slide a different layout under the pointer. The panel and buttons
/// stay fixed even when the current page has one frame fewer.
pub(crate) fn picker_geometry(viewport: Rect, count: usize, selected: usize) -> StripGeometry {
    let [_, _, w, h] = viewport;
    let gap = cell_gap(w);
    let room = available_width(w) - 2. * panel_pad(w, h);
    let capacity = ((room + gap) / (CELL_W_MIN + gap)).floor() as usize;
    let pages = count.div_ceil(capacity.max(1));
    if pages <= 1 {
        return strip_geometry(viewport, count);
    }
    let page = selected.min(count - 1) * pages / count;
    let start = |p: usize| (p * count).div_ceil(pages);
    let first = start(page);
    let slots = count.div_ceil(pages);
    let visible = start(page + 1) - first;
    let mut geo = strip_geometry(viewport, slots);
    geo.first = first;
    geo.page_starts = Some([start((page + pages - 1) % pages), start((page + 1) % pages)]);
    geo.cells.truncate(visible);
    if slots > visible {
        let dx = (geo.cells[0].cell[2] + gap) * 0.5;
        for cell in &mut geo.cells {
            cell.cell[0] += dx;
            cell.frame[0] += dx;
        }
    }
    geo
}

/// Lay out a picker for `count` layouts inside a global output `viewport`.
/// The returned rectangles remain in global compositor coordinates, so the WM
/// hit-test and both renderers can consume this exact geometry even when an
/// output has a negative or non-zero origin.
pub fn strip_geometry(viewport: Rect, count: usize) -> StripGeometry {
    let [viewport_x, viewport_y, screen_w, screen_h] = viewport;
    let viewport_x = if viewport_x.is_finite() {
        viewport_x
    } else {
        0.0
    };
    let viewport_y = if viewport_y.is_finite() {
        viewport_y
    } else {
        0.0
    };
    let screen_w = if screen_w.is_finite() && screen_w > 0.0 {
        screen_w
    } else {
        1.0
    };
    let screen_h = if screen_h.is_finite() && screen_h > 0.0 {
        screen_h
    } else {
        1.0
    };
    let count = count.max(1);
    let n = count as f32;

    // Cells shrink until the whole strip fits the screen. Never force a
    // 320px floor on a narrower output — that is how the panel used to
    // run off the right of a 280px nested viewport.
    let outer = available_width(screen_w);
    let pad = panel_pad(screen_w, screen_h);
    let gap = cell_gap(screen_w);
    let inner = (outer - 2.0 * pad - gap * (n - 1.0)).max(0.0);
    let fitted = (inner / n).max(1.0);
    let cell_w = fitted.min(CELL_W_MAX);
    let margin = film_margin(cell_w);
    let mut frame_w = (cell_w - 2.0 * margin).max(1.0);
    let mut frame_h = (frame_w * FRAME_ASPECT).round().max(1.0);
    let mut cell_h = frame_h + 2.0 * margin;

    let title_h = text_band(TITLE_H, screen_h);
    let label_h = if screen_h >= 300. && cell_w >= 32. {
        28.
    } else {
        0.
    };
    let caption_h = text_band(CAPTION_H, screen_h) + label_h;
    let hint_h = text_band(HINT_H, screen_h);
    let gap_y = gap_y(screen_h);
    let cd_h = countdown_h(screen_h);
    let bands_h = 2.0 * pad + title_h + gap_y + gap_y + caption_h + cd_h + gap_y + hint_h;
    let max_cell_h = (screen_h - bands_h).max(1.0);
    if cell_h > max_cell_h {
        cell_h = max_cell_h;
        frame_h = (cell_h - 2.0 * margin).max(1.0);
        frame_w = (frame_h / FRAME_ASPECT).min(frame_w).max(1.0);
    }

    let strip_w = n * cell_w + (n - 1.0) * gap;
    let panel_w = (strip_w + 2.0 * pad).min(screen_w);
    let panel_h = (bands_h + cell_h).min(screen_h);

    let panel_x = viewport_x + ((screen_w - panel_w) * 0.5).round();
    // Slightly above centre: the strip is about the desktop behind it, and the
    // eye reads a floating band better a little high. Clamp so a nested
    // output never loses the close edge.
    let panel_y = viewport_y
        + ((screen_h - panel_h) * 0.42)
            .round()
            .clamp(0.0, (screen_h - panel_h).max(0.0));

    let strip_x = panel_x + pad;
    let strip_y = panel_y + pad + title_h + gap_y;

    let mut cells = Vec::with_capacity(count);
    for i in 0..count {
        let x = strip_x + i as f32 * (cell_w + gap);
        cells.push(Cell {
            cell: [x, strip_y, cell_w, cell_h],
            frame: [x + margin, strip_y + margin, frame_w, frame_h],
        });
    }

    let caption_y = strip_y + cell_h + gap_y;
    let countdown_y = caption_y + caption_h;

    StripGeometry {
        panel: [panel_x, panel_y, panel_w, panel_h],
        title: [panel_x + pad, panel_y + pad],
        labels: [strip_x, caption_y, strip_w, label_h],
        caption_center: [panel_x + panel_w * 0.5, caption_y + caption_h * 0.5],
        hint: [panel_x + pad, countdown_y + cd_h + gap_y],
        strip: [strip_x, strip_y, strip_w, cell_h],
        sprockets: sprockets(strip_x, strip_y, strip_w, cell_h, margin),
        cells,
        first: 0,
        page_starts: None,
        countdown: [strip_x, countdown_y, strip_w, cd_h],
    }
}

/// Left-anchored fill of the auto-confirm track at fraction `t`.
#[must_use]
pub fn countdown_fill(track: Rect, t: f32) -> Rect {
    let [x, y, w, h] = track;
    let t = if t.is_finite() {
        t.clamp(0.0, 1.0)
    } else {
        0.0
    };
    [x, y, w * t, h]
}

/// Sprocket holes: two rows of rounded slots at a fixed pitch, inset into the
/// film margins. They run the length of the strip rather than per cell, so the
/// perforation stays continuous across the cell gaps like real film.
fn sprockets(x: f32, y: f32, w: f32, h: f32, margin: f32) -> Vec<Rect> {
    if margin < 1.0 || h < 2.0 * margin || w <= 0.0 {
        return Vec::new();
    }
    let hole_h = (margin * 0.46).min(margin * 0.7).max(0.4);
    let hole_w = hole_h * 1.7;
    let pitch = hole_w * 2.1;
    let inset = (margin - hole_h) * 0.5;
    if hole_w > w || hole_h + inset > margin {
        return Vec::new();
    }
    let count = ((w - hole_w) / pitch).floor().max(0.0) as usize;
    // Centre the run so the strip does not end on a half-cut hole.
    let run = count as f32 * pitch;
    let start = x + ((w - run - hole_w) * 0.5).max(0.0);

    let mut holes = Vec::with_capacity((count + 1) * 2);
    for i in 0..=count {
        let hx = start + i as f32 * pitch;
        if hx + hole_w > x + w + 0.5 {
            continue;
        }
        holes.push([hx, y + inset, hole_w, hole_h]);
        holes.push([hx, y + h - inset - hole_h, hole_w, hole_h]);
    }
    holes
}

fn rect_contains(rect: Rect, x: f32, y: f32) -> bool {
    let [rx, ry, rw, rh] = rect;
    x >= rx && x < rx + rw && y >= ry && y < ry + rh
}

/// A cell's film and its exposed frame as they are presented. The selected
/// cell is lifted by [`SELECTED_SCALE`] about its own centre — film, frame,
/// thumbnail and gate ring together — and that is exactly what both renderers
/// draw. The hit-test has to read the same rectangles: against the unscaled
/// ones every press along the edge of the lifted cell (which, since the hover
/// moves the highlight, is the cell under the pointer) is tested against
/// geometry nobody drew.
pub fn presented_cell(cell: &Cell, selected: bool) -> (Rect, Rect) {
    if !selected {
        return (cell.cell, cell.frame);
    }
    let pivot = center(cell.cell);
    let scale = selected_scale(cell.cell);
    (
        scaled_about(cell.cell, pivot, scale),
        scaled_about(cell.frame, pivot, scale),
    )
}

/// Which cell contains `(x, y)`, if any, with `selected` the cell drawn
/// lifted (see [`presented_cell`]).
///
/// The whole cell is the target, not just its exposed frame, so the gaps
/// between cells are the only dead space — and the lift reaches into the two
/// gaps beside the selected cell, which is where a press has to follow it.
///
/// Cells are painted in index order, so the answer is the *last* one whose
/// presented film covers the point: the card the eye sees on top. At every
/// cell width [`strip_geometry`] produces the lift stays narrower than
/// `CELL_GAP`, so it never actually reaches a neighbour's film and the order
/// cannot matter today; taking it from the paint order anyway keeps the rule
/// honest if those constants ever move, and matches the grid's
/// ([`crate::backend::compositor_common::tags_grid::cell_at`]).
pub fn cell_at(geometry: &StripGeometry, selected: Option<usize>, x: f32, y: f32) -> Option<usize> {
    geometry.visible_cells().rev().find_map(|(index, cell)| {
        let (film, _) = presented_cell(cell, Some(index) == selected);
        let label = [
            cell.cell[0],
            geometry.labels[1],
            cell.cell[2],
            geometry.labels[3],
        ];
        (rect_contains(film, x, y) || rect_contains(label, x, y)).then_some(index)
    })
}

/// Place one thumbnail window inside a cell's exposed frame.
///
/// `window` is `[x, y, w, h]` in `0.0..=1.0` of the frame, as produced by
/// [`crate::core::layout::preview_frames`].
pub fn window_rect(frame: Rect, window: [f32; 4]) -> Rect {
    let [fx, fy, fw, fh] = frame;
    let stroke = line_width(fw, fh);
    let w = (window[2] * fw).max(stroke * 2.0).min(fw.max(0.0));
    let h = (window[3] * fh).max(stroke * 2.0).min(fh.max(0.0));
    let x = (fx + window[0] * fw).clamp(fx, (fx + fw - w).max(fx));
    let y = (fy + window[1] * fh).clamp(fy, (fy + fh - h).max(fy));
    [x, y, w, h]
}

/// Scale a cell's rectangles about the cell centre, for the selected cell's
/// slight lift out of the strip.
pub fn scaled_about(rect: Rect, center: [f32; 2], scale: f32) -> Rect {
    [
        center[0] + (rect[0] - center[0]) * scale,
        center[1] + (rect[1] - center[1]) * scale,
        rect[2] * scale,
        rect[3] * scale,
    ]
}

/// Centre point of a rectangle.
pub fn center(rect: Rect) -> [f32; 2] {
    [rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geom(count: usize) -> StripGeometry {
        strip_geometry([0.0, 0.0, 1920.0, 1080.0], count)
    }

    fn rects_overlap(a: Rect, b: Rect) -> bool {
        a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
    }

    #[test]
    fn picker_pages_cover_every_layout_without_moving_a_hovered_cell() {
        for width in [280., 320., 400., 626., 768., 1000., 1152., 1280., 1920.] {
            let viewport = [-817., 21., width, 570.];
            let opening = picker_geometry(viewport, 13, 0);
            let mut seen = Vec::new();
            let mut selected = 0;
            loop {
                let g = picker_geometry(viewport, 13, selected);
                assert_eq!(g.panel, opening.panel);
                assert_eq!(g.comparison_buttons(), opening.comparison_buttons());
                for (index, cell) in g.visible_cells() {
                    seen.push(index);
                    assert!(cell.cell[2] >= CELL_W_MIN);
                    let [x, y] = center(cell.cell);
                    assert_eq!(cell_at(&g, Some(selected), x, y), Some(index));
                    assert_eq!(
                        cell_at(&g, Some(selected), x, g.labels[1] + 8.),
                        Some(index)
                    );
                    assert_eq!(picker_geometry(viewport, 13, index), g);
                }
                if let Some([prev, next]) = g.page_starts {
                    for (button, rect) in g.page_buttons().unwrap() {
                        let [x, y] = center(rect);
                        assert_eq!(g.button_at(Some([0, 4]), x, y), Some(button));
                        assert!(cell_at(&g, Some(selected), x, y).is_none());
                        assert!(!rects_overlap(rect, g.labels));
                        assert!(!rects_overlap(rect, g.countdown));
                    }
                    assert_eq!(
                        picker_geometry(viewport, 13, prev).page_starts.unwrap()[1],
                        selected
                    );
                    if next == 0 {
                        break;
                    }
                    assert!(next > selected);
                    selected = next;
                } else {
                    assert!(g.page_buttons().is_none());
                    break;
                }
            }
            assert_eq!(seen, (0..13).collect::<Vec<_>>());
        }
    }

    #[test]
    fn layout_picker_comparison_buttons_follow_the_monitor_and_avoid_thumbnails() {
        for viewport in [[-1600., 70., 1600., 900.], [420., -575., 400., 570.]] {
            let geo = strip_geometry(viewport, 13);
            let pair = [6, 3];
            let buttons = geo.comparison_buttons().unwrap();
            for (index, rect) in pair.into_iter().zip(buttons) {
                let [x, y] = center(rect);
                assert_eq!(geo.comparison_at(pair, x, y), Some(index));
                assert!(geo.contains(x, y));
                assert!(cell_at(&geo, Some(3), x, y).is_none());
                assert!(rect[1] + rect[3] < geo.strip[1]);
            }
            let [x, y, w, _] = buttons[0];
            assert!(geo.comparison_at(pair, x + w + 1., y + 10.).is_none());
        }
        assert!(
            strip_geometry([0., 0., 240., 380.], 13)
                .comparison_buttons()
                .is_none()
        );
    }

    #[test]
    fn filmstrip_labels_share_cell_targets_and_collapse_on_tiny_screens() {
        let g = strip_geometry([-1600., 200., 1600., 900.], 13);
        let [_, y] = center(g.labels);
        for (i, cell) in g.cells.iter().enumerate() {
            let [x, _] = center(cell.cell);
            assert!(g.contains(x, y));
            assert_eq!(cell_at(&g, Some(4), x, y), Some(i));
        }
        let tiny = strip_geometry([0., 0., 420., 270.], 13);
        assert_eq!(tiny.labels[3], 0.);
        let x = center(tiny.cells[3].cell)[0];
        assert_eq!(cell_at(&tiny, None, x, tiny.labels[1]), None);
    }

    #[test]
    fn cells_stay_inside_the_panel_and_never_overlap() {
        for count in [1usize, 2, 7, 13, 20] {
            let g = geom(count);
            assert_eq!(g.cells.len(), count);
            let [px, py, pw, ph] = g.panel;
            for cell in &g.cells {
                let [x, y, w, h] = cell.cell;
                assert!(
                    x >= px && x + w <= px + pw + 0.5,
                    "count={count} cell escapes panel"
                );
                assert!(
                    y >= py && y + h <= py + ph + 0.5,
                    "count={count} cell escapes panel"
                );
                let [fx, fy, fw, fh] = cell.frame;
                assert!(fx >= x && fx + fw <= x + w + 0.01);
                assert!(fy >= y && fy + fh <= y + h + 0.01);
            }
            for pair in g.cells.windows(2) {
                let left = pair[0].cell;
                let right = pair[1].cell;
                assert!(left[0] + left[2] <= right[0] + 0.01, "cells overlap");
            }
        }
    }

    #[test]
    fn panel_fits_the_screen_even_with_every_layout() {
        for (w, h) in [
            (1024.0, 768.0),
            (1366.0, 768.0),
            (1920.0, 1080.0),
            (3840.0, 2160.0),
            (800.0, 480.0),
            (320.0, 200.0),
            (280.0, 180.0),
        ] {
            let g = strip_geometry([0.0, 0.0, w, h], 13);
            assert!(g.panel[0] >= 0.0, "{w}x{h}: panel starts off-screen");
            assert!(
                g.panel[0] + g.panel[2] <= w + 0.5,
                "{w}x{h}: panel runs off the right"
            );
            assert!(
                g.panel[1] + g.panel[3] <= h + 0.5,
                "{w}x{h}: panel runs off the bottom"
            );
        }
    }

    #[test]
    fn a_click_in_a_cell_finds_that_cell() {
        let g = geom(13);
        for (index, cell) in g.cells.iter().enumerate() {
            let [x, y] = center(cell.cell);
            assert_eq!(cell_at(&g, None, x, y), Some(index));
            // The lift is about the cell's own centre, so it leaves that
            // point exactly where it was.
            assert_eq!(cell_at(&g, Some(index), x, y), Some(index));
        }
        let [px, py, _, _] = g.panel;
        assert_eq!(
            cell_at(&g, None, px + 1.0, py + 1.0),
            None,
            "the title band is not a cell"
        );
    }

    #[test]
    fn the_selected_cell_is_hit_where_its_lift_draws_it() {
        let g = geom(13);
        let index = 6;
        let cell = &g.cells[index];
        let (film, frame) = presented_cell(cell, true);
        // The presented rectangles are the renderers' own transform.
        let pivot = center(cell.cell);
        assert_eq!(
            film,
            scaled_about(cell.cell, pivot, selected_scale(cell.cell))
        );
        assert_eq!(
            frame,
            scaled_about(cell.frame, pivot, selected_scale(cell.cell))
        );
        assert_eq!(presented_cell(cell, false), (cell.cell, cell.frame));
        // The lift grows the film past its resting edges on every side.
        assert!(film[0] < cell.cell[0] && film[1] < cell.cell[1]);
        assert!(film[0] + film[2] > cell.cell[0] + cell.cell[2]);
        assert!(film[1] + film[3] > cell.cell[1] + cell.cell[3]);

        let [mid_x, mid_y] = center(cell.cell);
        // A point in the inter-cell gap left of the cell — dead space as far
        // as the resting strip is concerned — is under the drawn overhang, so
        // it belongs to the selected cell.
        let x = cell.cell[0] - 1.0;
        assert!(film[0] < x, "the overhang reaches into the gap");
        assert_eq!(cell_at(&g, None, x, mid_y), None, "unscaled: the gap");
        assert_eq!(cell_at(&g, Some(index), x, mid_y), Some(index));

        // Same above the film base, where the lift stands out of the strip.
        let above = cell.cell[1] - 1.0;
        assert!(film[1] < above);
        assert_eq!(cell_at(&g, None, mid_x, above), None);
        assert_eq!(cell_at(&g, Some(index), mid_x, above), Some(index));

        // Past the overhang the gap is dead space again, and the lift never
        // reaches the neighbour's own film.
        let outside = film[0] - 1.0;
        let left = g.cells[index - 1].cell;
        assert!(
            outside > left[0] + left[2],
            "the probe must stay in the gap, not on the neighbour"
        );
        assert_eq!(cell_at(&g, Some(index), outside, mid_y), None);
    }

    #[test]
    fn the_lift_changes_the_answer_only_under_the_selected_cells_own_film() {
        // Sweeps the whole film base and a band around it: an unselected cell
        // must answer exactly as it did before the lift existed, and the lift
        // may only claim points that were dead gap — never a pixel the eye
        // still sees as a neighbour's card.
        let g = geom(13);
        let selected = 6;
        let (film, _) = presented_cell(&g.cells[selected], true);
        let [sx, sy, sw, sh] = g.strip;
        let mut claimed = 0usize;
        let mut y = sy - 12.0;
        while y < sy + sh + 12.0 {
            let mut x = sx - 12.0;
            while x < sx + sw + 12.0 {
                let resting = cell_at(&g, None, x, y);
                let lifted = cell_at(&g, Some(selected), x, y);
                if lifted != resting {
                    assert!(
                        rect_contains(film, x, y),
                        "({x}, {y}) changed outside the lifted film"
                    );
                    assert_eq!(lifted, Some(selected));
                    assert_eq!(resting, None, "the lift must not steal a drawn card");
                    claimed += 1;
                }
                x += 1.0;
            }
            y += 1.0;
        }
        assert!(claimed > 0, "the lift has to claim some of the gap");
    }

    #[test]
    fn the_lift_stays_inside_the_gap_at_every_size_the_strip_lays_out() {
        // What lets the two neighbours keep every pixel of their own film:
        // the lift is narrower than CELL_GAP at both ends of the cell-width
        // clamp. If a constant ever breaks this, the paint-order rule in
        // `cell_at` is what decides the overlap — pinned separately below.
        for (w, h) in [
            (320.0, 240.0),
            (1024.0, 768.0),
            (1366.0, 768.0),
            (1920.0, 1080.0),
            (3840.0, 2160.0),
        ] {
            for count in [1usize, 2, 5, 7, 13, 20, 31] {
                let g = strip_geometry([0.0, 0.0, w, h], count);
                for index in 0..count {
                    let (film, _) = presented_cell(&g.cells[index], true);
                    for (other, cell) in g.cells.iter().enumerate() {
                        if other == index {
                            continue;
                        }
                        assert!(
                            !rects_overlap(film, cell.cell),
                            "{w}x{h} count={count}: cell {index}'s lift covers cell {other}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn where_films_overlap_the_one_painted_last_wins() {
        // Both renderers walk `geometry.cells` in index order. Squeeze the
        // gap out of a strip so the lift genuinely crosses into both
        // neighbours, and the hit-test must answer with the card drawn on
        // top: the lift covers the cell painted before it, and the cell
        // painted after covers the lift.
        let mut g = geom(3);
        let [_, y, w, h] = g.cells[0].cell;
        for (index, cell) in g.cells.iter_mut().enumerate() {
            let x = index as f32 * w;
            cell.cell = [x, y, w, h];
            cell.frame = [x, y, w, h];
        }
        let index = 1;
        let (film, _) = presented_cell(&g.cells[index], true);
        let mid_y = center(g.cells[index].cell)[1];

        let left = g.cells[0].cell;
        let lx = left[0] + left[2] - 1.0;
        assert!(film[0] < lx, "the lift must reach the earlier neighbour");
        assert_eq!(cell_at(&g, None, lx, mid_y), Some(0));
        assert_eq!(cell_at(&g, Some(index), lx, mid_y), Some(index));

        let right = g.cells[2].cell;
        let rx = right[0] + 1.0;
        assert!(
            film[0] + film[2] > rx,
            "the lift must reach the later neighbour"
        );
        assert_eq!(cell_at(&g, None, rx, mid_y), Some(2));
        assert_eq!(
            cell_at(&g, Some(index), rx, mid_y),
            Some(2),
            "the film painted last owns the pixel"
        );
    }

    #[test]
    fn an_out_of_range_selection_lifts_nothing() {
        let g = geom(5);
        for (index, cell) in g.cells.iter().enumerate() {
            let [x, y] = center(cell.cell);
            assert_eq!(cell_at(&g, Some(99), x, y), Some(index));
        }
        let gap = g.cells[2].cell[0] - 1.0;
        let mid_y = center(g.cells[2].cell)[1];
        assert_eq!(cell_at(&g, Some(99), gap, mid_y), None);
        assert_eq!(cell_at(&g, None, gap, mid_y), None);
    }

    #[test]
    fn negative_and_nonzero_origins_offset_render_and_hit_test_together() {
        let viewport = [-1920.0, 180.0, 1920.0, 1080.0];
        let g = strip_geometry(viewport, 7);
        let [px, py, pw, ph] = g.panel;
        assert!(px >= viewport[0]);
        assert!(py >= viewport[1]);
        assert!(px + pw <= viewport[0] + viewport[2] + 0.5);
        assert!(py + ph <= viewport[1] + viewport[3] + 0.5);

        let [x, y] = center(g.cells[3].cell);
        assert_eq!(cell_at(&g, Some(3), x, y), Some(3));
        assert_eq!(
            cell_at(&g, Some(3), x - viewport[0], y - viewport[1]),
            None,
            "monitor-local coordinates must not hit global film geometry"
        );
    }

    #[test]
    fn sprockets_line_both_film_edges() {
        let g = geom(6);
        assert!(!g.sprockets.is_empty());
        let [sx, sy, sw, sh] = g.strip;
        let top = g
            .sprockets
            .iter()
            .filter(|hole| hole[1] < sy + sh * 0.5)
            .count();
        let bottom = g.sprockets.len() - top;
        assert_eq!(top, bottom, "perforation is symmetric");
        for hole in &g.sprockets {
            assert!(hole[0] >= sx - 0.5 && hole[0] + hole[2] <= sx + sw + 0.5);
            assert!(hole[1] >= sy && hole[1] + hole[3] <= sy + sh);
        }
        let squat = strip_geometry([0.0, 0.0, 120.0, 80.0], 4);
        for hole in &squat.sprockets {
            let [sx, sy, sw, sh] = squat.strip;
            assert!(hole[0] >= sx - 0.5 && hole[0] + hole[2] <= sx + sw + 0.5);
            assert!(hole[1] >= sy && hole[1] + hole[3] <= sy + sh);
        }
    }

    #[test]
    fn thumbnail_windows_land_inside_their_frame() {
        let g = geom(4);
        let frame = g.cells[0].frame;
        let full = window_rect(frame, [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(full, frame);
        let quarter = window_rect(frame, [0.5, 0.5, 0.5, 0.5]);
        assert!(quarter[0] >= frame[0] && quarter[0] + quarter[2] <= frame[0] + frame[2] + 0.01);
        assert!(quarter[1] >= frame[1] && quarter[1] + quarter[3] <= frame[1] + frame[3] + 0.01);
        let tiny = window_rect([0.0, 0.0, 3.0, 2.0], [0.5, 0.5, 0.5, 0.5]);
        assert!(tiny[0] >= 0.0 && tiny[0] + tiny[2] <= 3.0 + 0.01);
        assert!(tiny[1] >= 0.0 && tiny[1] + tiny[3] <= 2.0 + 0.01);
        assert_eq!(panel_radius(800.0, 400.0), ui_theme::palette().panel_radius);
        assert!(panel_radius(80.0, 70.0) < ui_theme::palette().panel_radius);
        assert!(cell_radius(30.0, 30.0) < CELL_RADIUS);
        assert!(line_width(20.0, 16.0) < LINE_WIDTH);
        assert!(window_radius(12.0, 10.0) < WINDOW_RADIUS);
    }

    #[test]
    fn countdown_fill_is_left_anchored() {
        let track = [10.0, 20.0, 200.0, 3.0];
        assert_eq!(countdown_fill(track, 0.0), [10.0, 20.0, 0.0, 3.0]);
        assert_eq!(countdown_fill(track, 1.0), track);
        assert_eq!(countdown_fill(track, 0.5), [10.0, 20.0, 100.0, 3.0]);
        assert_eq!(countdown_fill(track, 2.0)[2], 200.0);
        assert_eq!(countdown_fill(track, f32::NAN)[2], 0.0);
    }

    #[test]
    fn cell_gap_shrinks_on_a_narrow_strip() {
        assert_eq!(cell_gap(1920.0), CELL_GAP);
        assert!(cell_gap(200.0) < CELL_GAP);
        assert!(cell_gap(200.0) >= 2.0);
        let g = strip_geometry([0.0, 0.0, 200.0, 160.0], 3);
        assert!(g.cells[1].cell[0] - (g.cells[0].cell[0] + g.cells[0].cell[2]) < CELL_GAP);
        assert!(g.cells[1].cell[0] >= g.cells[0].cell[0] + g.cells[0].cell[2]);
        assert_eq!(countdown_h(1080.0), COUNTDOWN_H);
        assert!(countdown_h(60.0) < COUNTDOWN_H);
        let squat = strip_geometry([0.0, 0.0, 200.0, 60.0], 2);
        assert!(squat.countdown[3] < COUNTDOWN_H);
        assert!(squat.countdown[3] >= 1.0);
        assert_eq!(selected_scale([0.0, 0.0, 120.0, 90.0]), SELECTED_SCALE);
        assert!(selected_scale([0.0, 0.0, 40.0, 30.0]) < SELECTED_SCALE);
        assert!(selected_scale([0.0, 0.0, 40.0, 30.0]) > 1.0);
        let nested = strip_geometry([0.0, 0.0, 200.0, 160.0], 7);
        let lift = selected_scale(nested.cells[0].cell);
        assert!(lift < SELECTED_SCALE);
    }
}
