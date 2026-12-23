//! Geometry for the tags overview's workspace grid.
//!
//! The overview is drawn as a card holding one cell per tag of the selected
//! monitor, each cell carrying a line-drawn wireframe of that tag's windows
//! and the tag's number. It is the two-dimensional sibling of the layout
//! picker's film strip ([`crate::backend::compositor_common::layout_strip`]),
//! whose thumbnail mapping ([`layout_strip::window_rect`]) the renderers apply
//! inside each cell's frame.
//!
//! Everything here is pure arithmetic on a viewport, a cell count and a
//! column count, which is what lets the two compositors draw the same grid
//! and the window manager hit-test against it without any of them exchanging
//! coordinates.

use crate::backend::api::{TagsGrid, TagsGridCell, TagsGridSummary};
use crate::backend::common_define::WindowId;
use crate::backend::compositor_common::layout_strip::{self, Rect};
use crate::backend::compositor_common::ui_theme;

/// One grid cell.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridCell {
    /// The cell card itself.
    pub cell: Rect,
    /// The frame inside it the tag's window wireframes are drawn in.
    pub frame: Rect,
    /// Offset from the cell's origin to the tag label's text origin
    /// (top-left). Kept relative so the selected cell's presentation-only
    /// scale can carry the label along.
    pub label_offset: [f32; 2],
}

/// Where every part of the overview panel goes.
#[derive(Clone, Debug, PartialEq)]
pub struct TagsGridGeometry {
    /// The card the whole overview sits on.
    pub panel: Rect,
    /// Text origin (top-left) of the panel title.
    pub title: [f32; 2],
    /// Centre of the caption band under the grid, where the selected tag's
    /// name goes.
    pub caption_center: [f32; 2],
    /// Text origin (top-left) of the footer hint.
    pub hint: [f32; 2],
    pub cells: Vec<GridCell>,
    /// The column count actually used (clamped to the cell count).
    pub cols: u32,
    pub rows: u32,
}

/// Every cell uses the same unlifted label budget. Changing the highlight
/// moves the label without refitting text or uploading new textures.
#[derive(Clone, Copy)]
pub(crate) struct LabelStyle<'a> {
    font: &'a str,
    pub size: f32,
    width: u32,
    inks: [[u8; 4]; 2],
}

impl TagsGridGeometry {
    pub(crate) fn label_style<'a>(
        &self,
        font: &'a str,
        size: f32,
        ui: &ui_theme::UiPalette,
    ) -> LabelStyle<'a> {
        let cell = &self.cells[0]; // grid_geometry always emits at least one cell
        let height = cell.frame[1] - cell.cell[1] - cell.label_offset[1];
        LabelStyle {
            font,
            size: size.min((height - 1.).max(1.)),
            width: label_max_width(cell.cell, 1.).floor() as u32,
            inks: [ui.item_ink, ui.hint_ink],
        }
    }
}

impl LabelStyle<'_> {
    pub(crate) fn ink(&self, cell: &TagsGridCell) -> [u8; 4] {
        self.inks[usize::from(!cell.occupied || cell.summary.matches == Some(0))]
    }

    /// Never truncate a workspace number to make room for an application
    /// name. Narrow cells fall back to their original numeric label.
    pub(crate) fn text(&self, cell: &TagsGridCell) -> String {
        use crate::backend::compositor_font::{fit_ui_text, measure_ui_text_width};
        let mut number = cell.display_label();
        let count = cell.summary.matches.unwrap_or(cell.summary.count);
        if cell.summary.matches == Some(0) {
            return number;
        }
        if cell.summary.matches.is_some() {
            let marked = format!("{number}  •");
            if measure_ui_text_width(&marked, self.font, self.size) <= self.width {
                number = marked;
            }
        }
        let Some(app) = &cell.summary.application else {
            if count > 0 {
                let unit = if count == 1 { "window" } else { "windows" };
                let full = format!("{number}   {count} {unit}");
                if measure_ui_text_width(&full, self.font, self.size) <= self.width {
                    return full;
                }
            }
            return number;
        };
        let suffix = if count > 1 {
            format!("  +{}", count - 1)
        } else {
            String::new()
        };
        let fixed = format!("{number}   {suffix}");
        let space = self
            .width
            .saturating_sub(measure_ui_text_width(&fixed, self.font, self.size));
        let name = fit_ui_text(app, self.font, self.size, space);
        if name.is_empty() || name == "…" {
            return number;
        }
        format!("{number}   {name}{suffix}")
    }
}

/// Only raster inputs belong here. Motion, selection, urgency and window
/// outlines are composited separately. Compare borrowed inputs on hot frames.
#[derive(Default, Debug, PartialEq)]
pub(crate) struct TagsGridLabelKey {
    font: String,
    size_bits: u32,
    width: u32,
    inks: [[u8; 4]; 2],
    cells: Vec<(usize, Option<i32>, bool, TagsGridSummary)>,
}

impl TagsGridLabelKey {
    pub(crate) fn matches(&self, style: LabelStyle<'_>, cells: &[TagsGridCell]) -> bool {
        self.font == style.font
            && self.size_bits == style.size.to_bits()
            && self.width == style.width
            && self.inks == style.inks
            && self.cells.len() == cells.len()
            && self
                .cells
                .iter()
                .zip(cells)
                .all(|((tag, output, occupied, summary), cell)| {
                    *tag == cell.tag_index
                        && *output == cell.output_number
                        && *occupied == cell.occupied
                        && summary == &cell.summary
                })
    }

    pub(crate) fn refresh(&mut self, style: LabelStyle<'_>, cells: &[TagsGridCell]) {
        self.font.clear();
        self.font.push_str(style.font);
        self.size_bits = style.size.to_bits();
        self.width = style.width;
        self.inks = style.inks;
        self.cells.clear();
        self.cells.extend(cells.iter().map(|cell| {
            (
                cell.tag_index,
                cell.output_number,
                cell.occupied,
                cell.summary.clone(),
            )
        }));
    }

    pub(crate) fn forget(&mut self) {
        self.font.clear();
        self.cells.clear();
        self.width = 0;
        self.size_bits = 0;
        self.inks = [[0; 4]; 2];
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
/// Band reserved for the selected tag's name, under the grid.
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
/// Band at the top of a cell holding the tag number.
const LABEL_H: f32 = 26.0;
/// Inset between a cell's edge and its wireframe frame.
const FRAME_PAD: f32 = 7.0;

/// Cell width bounds. The lower bound is unused: cells shrink to fit a nested
/// viewport rather than honouring a readability floor that would overflow.
/// The upper one keeps a handful of tags on a large screen from turning into
/// posters.
#[allow(dead_code)]
const CELL_W_MIN: f32 = 96.0;
const CELL_W_MAX: f32 = 260.0;

/// Lay out an overview of `count` tags in `cols` columns inside a global
/// output `viewport`. The returned rectangles remain in global compositor
/// coordinates, so the WM hit-test and both renderers can consume this exact
/// geometry even when an output has a negative or non-zero origin.
pub fn grid_geometry(viewport: Rect, count: usize, cols: u32) -> TagsGridGeometry {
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
    let cols = (cols.max(1) as usize).min(count);
    let rows = count.div_ceil(cols);

    // A cell mirrors the output's aspect, the way a workspace thumbnail
    // should; extreme (or degenerate) viewports are pinned to a sane band.
    let aspect = (screen_w / screen_h).clamp(0.4, 3.0);

    // Never honour a 320px / CELL_W_MIN floor on a narrower nested output —
    // padding plus a min cell used to push the panel off the right edge.
    let pad = panel_pad(screen_w, screen_h);
    let cg = cell_gap(screen_w);
    let outer = (screen_w * 0.94).min(1560.0).max(screen_w.min(320.0));
    let inner = (outer - 2.0 * pad - cg * (cols as f32 - 1.0)).max(0.0);
    let fitted = (inner / cols as f32).max(1.0);
    let mut cell_w = fitted.min(CELL_W_MAX);
    let mut cell_h = cell_w / aspect;

    // The grid must also leave room for the text bands; on short screens the
    // height, not the width, decides the cell size.
    let title_h = text_band(TITLE_H, screen_h);
    let caption_h = text_band(CAPTION_H, screen_h);
    let hint_h = text_band(HINT_H, screen_h);
    let gap_y = gap_y(screen_h);
    let bands_h = 2.0 * pad + title_h + gap_y + caption_h + gap_y + hint_h;
    let available_h = (screen_h - bands_h - cg * (rows as f32 - 1.0) - gap_y).max(1.0);
    let max_cell_h = (available_h / rows as f32).max(1.0);
    if cell_h > max_cell_h {
        cell_h = max_cell_h;
        cell_w = (cell_h * aspect).min(cell_w).max(1.0);
    }

    let grid_w = cols as f32 * cell_w + (cols as f32 - 1.0) * cg;
    let mut grid_h = rows as f32 * cell_h + (rows as f32 - 1.0) * cg;
    let panel_w = (grid_w + 2.0 * pad).min(screen_w);
    let panel_h = (bands_h + grid_h + gap_y).min(screen_h);
    let inner_w = (panel_w - 2.0 * pad - cg * (cols as f32 - 1.0)).max(0.0);
    cell_w = (inner_w / cols as f32).max(1.0).min(cell_w);
    let inner_h = (panel_h - bands_h - gap_y - cg * (rows as f32 - 1.0)).max(1.0);
    cell_h = (inner_h / rows as f32).max(1.0).min(cell_h);
    grid_h = rows as f32 * cell_h + (rows as f32 - 1.0) * cg;

    let panel_x = viewport_x + ((screen_w - panel_w) * 0.5).round();
    // Slightly above centre, same reading as the film strip. Clamp so a
    // nested output never loses the close edge.
    let panel_y = viewport_y
        + ((screen_h - panel_h) * 0.42)
            .round()
            .clamp(0.0, (screen_h - panel_h).max(0.0));

    let grid_x = panel_x + pad;
    let grid_y = panel_y + pad + title_h + gap_y;

    let mut cells = Vec::with_capacity(count);
    for i in 0..count {
        let col = (i % cols) as f32;
        let row = (i / cols) as f32;
        let x = grid_x + col * (cell_w + cg);
        let y = grid_y + row * (cell_h + cg);
        let label_h = LABEL_H.min(cell_h * 0.4).max(1.0).min(cell_h);
        let frame_pad = FRAME_PAD
            .min(cell_w * 0.2)
            .min(((cell_h - label_h).max(0.0)) * 0.45);
        let label_text = 18.0_f32.min(label_h * 0.7).max(1.0).min(label_h);
        cells.push(GridCell {
            cell: [x, y, cell_w, cell_h],
            frame: [
                x + frame_pad,
                y + label_h,
                (cell_w - 2.0 * frame_pad).max(0.0),
                (cell_h - label_h - frame_pad).max(0.0),
            ],
            label_offset: [frame_pad.max(1.0), (label_h - label_text).max(0.0) * 0.5],
        });
    }

    let caption_y = grid_y + grid_h + gap_y;
    let hint_y = caption_y + caption_h + gap_y;

    TagsGridGeometry {
        panel: [panel_x, panel_y, panel_w, panel_h],
        title: [panel_x + pad, panel_y + pad],
        caption_center: [panel_x + panel_w * 0.5, caption_y + caption_h * 0.5],
        hint: [panel_x + pad, hint_y],
        cells,
        cols: cols as u32,
        rows: rows as u32,
    }
}

/// Limit the lift in two dimensions. Even on the widest card, its edge
/// moves only 5.2 px into the 10 px gutter, leaving the next number clear.
pub(crate) fn selected_scale(cell: Rect) -> f32 {
    layout_strip::selected_scale(cell).min(1.04)
}

/// A match gets a tinted surface as well as a text marker. The normal
/// selection ring, current workspace and urgent indicator stay independent.
pub(crate) fn cell_fill(
    cell: &TagsGridCell,
    ui: &ui_theme::UiPalette,
    accent: [f32; 4],
    selected: bool,
) -> [f32; 4] {
    let alpha = if selected { 1. } else { 0.7 };
    match cell.summary.matches {
        None => ui_theme::UiPalette::faded(ui.chip, alpha),
        Some(0) => ui_theme::UiPalette::faded(ui.chip, 0.38),
        Some(_) => {
            let tint = if selected { 0.25 } else { 0.16 };
            let mut fill = ui.chip;
            for i in 0..3 {
                fill[i] += (accent[i] - fill[i]) * tint;
            }
            fill[3] = 0.96;
            fill
        }
    }
}

/// Silhouettes mark actual windows. A full-size parked window should read
/// differently from a vacant workspace, even without an application name.
pub(crate) fn silhouette(
    rect: Rect,
    ink: [f32; 4],
    accent: [f32; 4],
    selected: bool,
) -> super::system_ui_panel::Control {
    use ui_theme::UiPalette;
    super::system_ui_panel::Control {
        rect,
        radius: layout_strip::cell_radius(rect[2], rect[3]),
        fill: if selected {
            UiPalette::faded(accent, 0.18)
        } else {
            UiPalette::faded(ink, 0.15)
        },
        stroke: Some(UiPalette::faded(if selected { accent } else { ink }, 0.65)),
    }
}

/// The card, window outlines, live thumbnails and hit targets all lift
/// about the same centre.
pub fn presented_cell(cell: &GridCell, selected: bool) -> (Rect, Rect) {
    if !selected {
        return (cell.cell, cell.frame);
    }
    let scale = selected_scale(cell.cell);
    let pivot = layout_strip::center(cell.cell);
    (
        layout_strip::scaled_about(cell.cell, pivot, scale),
        layout_strip::scaled_about(cell.frame, pivot, scale),
    )
}

/// Both the source ring and the destination preview use the same normalized
/// window bounds as pointer picking. The destination illustrates membership,
/// not the new tile arrangement, which is chosen when the move is committed.
pub fn drag_frames(grid: &TagsGrid, geo: &TagsGridGeometry) -> Option<(Rect, Option<Rect>)> {
    let drag = grid.drag?;
    let window = *grid.cells.get(drag.source)?.windows.get(drag.outline)?;
    if !window.iter().all(|v| v.is_finite()) || window[2] <= 0. || window[3] <= 0. {
        return None;
    }
    let map = |index| {
        grid.cells.get(index)?;
        let (_, frame) = presented_cell(geo.cells.get(index)?, grid.highlights(index));
        (frame[2] > 0. && frame[3] > 0.).then(|| layout_strip::window_rect(frame, window))
    };
    let source = map(drag.source)?;
    let destination = drag
        .target
        .filter(|&index| index != drag.source)
        .and_then(map);
    Some((source, destination))
}

/// A hidden workspace can supply an outline, never retained client pixels.
/// The live identity must still correspond to the same source outline.
pub fn drag_preview(grid: &TagsGrid) -> Option<WindowId> {
    let drag = grid.drag?;
    let target = drag.target?;
    if target == drag.source || target >= grid.cells.len() {
        return None;
    }
    let source = grid.cells.get(drag.source)?;
    let bounds = source.windows.get(drag.outline)?;
    let (window, live_bounds) = grid.live_for_cell(drag.source)?.windows.get(drag.outline)?;
    (source.active && bounds == live_bounds).then_some(*window)
}

fn rect_contains(rect: Rect, x: f32, y: f32) -> bool {
    let [rx, ry, rw, rh] = rect;
    x >= rx && x < rx + rw && y >= ry && y < ry + rh
}

/// Which cell contains `(x, y)`, if any, with `selected` the cell drawn
/// lifted (see [`presented_cell`]).
///
/// The whole cell is the target, not just its frame, so the gaps between
/// cells are the only dead space. Cells are painted in index order, so the
/// answer is the *last* one whose presented card covers the point: the
/// lifted cell wins the gaps around it and the few pixels it overhangs its
/// earlier neighbour, while the neighbour painted after it covers that
/// overhang again and is what the eye sees there. Testing the lifted cell
/// first instead would hand a press on the drawn neighbour to the selected
/// tag.
pub fn cell_at(
    geometry: &TagsGridGeometry,
    selected: Option<usize>,
    x: f32,
    y: f32,
) -> Option<usize> {
    geometry
        .cells
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, cell)| {
            let (card, _) = presented_cell(cell, Some(index) == selected);
            rect_contains(card, x, y).then_some(index)
        })
}

/// Whether `(x, y)` falls inside the panel card at all. The hit-test splits
/// the card from the modal scrim around it: a click in the title, caption or
/// hint bands is inside the panel without being on a cell.
pub fn panel_contains(geometry: &TagsGridGeometry, x: f32, y: f32) -> bool {
    let [px, py, pw, ph] = geometry.panel;
    x >= px && x < px + pw && y >= py && y < py + ph
}

/// Which of a cell's window wireframes `(x, y)` lands on, if any.
///
/// `windows` are the cell's normalized outlines in back-to-front draw order,
/// so the last hit wins — the wireframe the eye sees on top is the one the
/// pointer grabs. Every outline is mapped through the same
/// [`layout_strip::window_rect`] the renderers draw with, minimum line size
/// included, so the clickable shape is the drawn shape. `frame` and the
/// point share one (global) coordinate space; the frame's inset from its
/// cell is already accounted for by the caller passing `frame`, not `cell`.
pub fn frame_window_at(frame: Rect, windows: &[[f32; 4]], x: f32, y: f32) -> Option<usize> {
    windows.iter().rposition(|window| {
        let [wx, wy, ww, wh] = layout_strip::window_rect(frame, *window);
        x >= wx && x < wx + ww && y >= wy && y < wy + wh
    })
}

/// Text origin of a cell's tag label once the cell's presentation scale
/// (see [`crate::backend::compositor_common::layout_strip::SELECTED_SCALE`])
/// is applied. The label scales with its cell so the selected cell's lift
/// does not leave the number behind.
pub fn label_origin(cell: &GridCell, scaled_cell: Rect, scale: f32) -> [f32; 2] {
    [
        scaled_cell[0] + cell.label_offset[0] * scale,
        scaled_cell[1] + cell.label_offset[1] * scale,
    ]
}

/// Diameter of a cell's urgency badge.
const BADGE_D: f32 = 8.0;

/// Pixel budget for the tag number so it ellipsizes before the urgency dot.
#[must_use]
pub fn label_max_width(scaled_cell: Rect, scale: f32) -> f32 {
    let badge = urgent_badge_rect(scaled_cell, scale);
    let pad = (FRAME_PAD * scale).min(scaled_cell[2] * 0.2);
    let left = scaled_cell[0] + pad;
    let room = (badge[0] - pad - left).max(0.0);
    let floor = TITLE_MIN_WIDTH.min(scaled_cell[2] * 0.35).max(1.0);
    room.max(floor).min((scaled_cell[2] - pad).max(0.0))
}

const TITLE_MIN_WIDTH: f32 = 12.0;

/// Where a cell's urgency badge goes: a dot at the label band's right end,
/// vertically centred in the band, so it reads as part of the tag's title row
/// and never covers a wireframe. Like the label it is placed from the scaled
/// cell, so the selected cell's presentation lift carries it along.
pub fn urgent_badge_rect(scaled_cell: Rect, scale: f32) -> Rect {
    let [x, y, w, h] = scaled_cell;
    let d = (BADGE_D * scale).min(w).min(h).max(0.0);
    let pad = (FRAME_PAD * scale).min((w - d).max(0.0) * 0.5);
    let bx = (x + w - pad - d).clamp(x, (x + w - d).max(x));
    let band = (LABEL_H * scale).min(h);
    let by = (y + (band - d) * 0.5).clamp(y, (y + h - d).max(y));
    [bx, by, d, d]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::compositor_common::layout_strip::center;

    fn geom(count: usize, cols: u32) -> TagsGridGeometry {
        grid_geometry([0.0, 0.0, 1920.0, 1080.0], count, cols)
    }

    fn rects_overlap(a: Rect, b: Rect) -> bool {
        a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
    }

    #[test]
    fn tags_grid_label_key_covers_raster_inputs_but_ignores_motion() {
        let style = LabelStyle {
            font: "Sans 11",
            size: 14.,
            width: 180,
            inks: [[200, 210, 220, 255], [110, 120, 130, 255]],
        };
        let cells = [
            TagsGridCell {
                occupied: true,
                ..Default::default()
            },
            TagsGridCell {
                tag_index: 1,
                ..Default::default()
            },
        ];
        let mut key = TagsGridLabelKey::default();
        assert!(!key.matches(style, &cells));
        key.refresh(style, &cells);
        assert!(key.matches(style, &cells));
        for changed in [
            LabelStyle {
                font: "Serif 11",
                ..style
            },
            LabelStyle { size: 18., ..style },
            LabelStyle { width: 90, ..style },
            LabelStyle {
                inks: [style.inks[0]; 2],
                ..style
            },
            LabelStyle {
                inks: [style.inks[1]; 2],
                ..style
            },
        ] {
            assert!(!key.matches(changed, &cells));
        }
        assert!(!key.matches(style, &cells[..1]));
        for change in [
            TagsGridCell {
                tag_index: 4,
                ..Default::default()
            },
            TagsGridCell {
                tag_index: 1,
                output_number: Some(2),
                ..Default::default()
            },
            TagsGridCell {
                tag_index: 1,
                occupied: true,
                ..Default::default()
            },
            TagsGridCell {
                tag_index: 1,
                summary: TagsGridSummary {
                    count: 2,
                    ..Default::default()
                },
                ..Default::default()
            },
            TagsGridCell {
                tag_index: 1,
                summary: TagsGridSummary {
                    application: Some("Notes".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
            TagsGridCell {
                tag_index: 1,
                summary: TagsGridSummary {
                    matches: Some(1),
                    ..Default::default()
                },
                ..Default::default()
            },
        ] {
            assert!(!key.matches(style, &[cells[0].clone(), change]));
        }
        let mut moving = cells.clone();
        moving[0].windows.push([0.1, 0.1, 0.4, 0.4]);
        moving[0].urgent = true;
        moving[1].active = true;
        assert!(key.matches(style, &moving));
        let degenerate = LabelStyle {
            size: f32::NAN,
            ..style
        };
        key.refresh(degenerate, &cells);
        assert!(key.matches(degenerate, &cells));
        assert!(!key.matches(style, &cells));
        key.forget();
        assert!(!key.matches(degenerate, &cells));
    }

    #[test]
    fn application_labels_keep_the_address_and_respect_the_badge_budget() {
        use crate::backend::compositor_font::measure_ui_text_width;
        let mut cell = TagsGridCell {
            tag_index: 8,
            output_number: Some(1),
            summary: TagsGridSummary {
                application: Some("Notes".into()),
                count: 3,
                ..Default::default()
            },
            ..Default::default()
        };
        let style = geom(9, 3).label_style("Sans 11", 16., ui_theme::palette());
        assert_eq!(style.text(&cell), "2 · 9   Notes  +2");
        cell.summary.matches = Some(1);
        assert_eq!(style.text(&cell), "2 · 9  •   Notes");
        cell.summary.matches = Some(0);
        assert_eq!(style.text(&cell), "2 · 9");
        cell.summary.matches = None;
        cell.summary.application = Some("Calendar".repeat(12).into());
        for width in [64, 88, 128, 220] {
            let text = LabelStyle { width, ..style }.text(&cell);
            assert!(text.starts_with("2 · 9"));
            assert!(
                measure_ui_text_width(&text, style.font, style.size) <= width,
                "{text}"
            );
        }
        assert_eq!(LabelStyle { width: 18, ..style }.text(&cell), "2 · 9");
        cell.summary.application = None;
        assert_eq!(style.text(&cell), "2 · 9   3 windows");
        cell.summary.count = 0;
        assert_eq!(style.text(&cell), "2 · 9");
    }

    fn dragging_grid() -> TagsGrid {
        use crate::backend::api::{LiveTagsCell, TagsGridCell, TagsGridDrag};

        let window = [0.25, 0., 0.75, 0.5];
        TagsGrid {
            cells: vec![
                TagsGridCell {
                    active: true,
                    windows: vec![window],
                    ..Default::default()
                },
                TagsGridCell {
                    tag_index: 1,
                    ..Default::default()
                },
            ],
            selected: 1,
            cols: 2,
            live_outputs: vec![LiveTagsCell {
                cell: 0,
                windows: vec![(WindowId::from_raw(42), window)],
            }],
            drag: Some(TagsGridDrag {
                source: 0,
                outline: 0,
                target: Some(1),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn drag_tracks_the_lifted_destination_on_offset_and_compact_outputs() {
        let grid = dragging_grid();
        for viewport in [[-1920., 120., 1920., 1080.], [0., 0., 740., 650.]] {
            let geo = grid_geometry(viewport, grid.cells.len(), grid.cols);
            let (source, destination) = drag_frames(&grid, &geo).unwrap();
            let outline = grid.cells[0].windows[0];
            for (i, rect) in [source, destination.unwrap()].into_iter().enumerate() {
                let (_, frame) = presented_cell(&geo.cells[i], i == grid.selected);
                assert_eq!(rect, layout_strip::window_rect(frame, outline));
                let [x, y] = center(rect);
                assert_eq!(cell_at(&geo, Some(grid.selected), x, y), Some(i));
                assert_eq!(frame_window_at(frame, &[outline], x, y), Some(0));
            }
            assert_eq!(drag_preview(&grid), Some(WindowId::from_raw(42)));
        }
    }

    #[test]
    fn source_outline_survives_a_miss_but_no_live_copy_escapes_a_stale_drag() {
        let mut grid = dragging_grid();
        let geo = geom(2, 2);
        for target in [None, Some(0), Some(42)] {
            grid.drag.as_mut().unwrap().target = target;
            assert!(drag_frames(&grid, &geo).unwrap().1.is_none());
            assert_eq!(drag_preview(&grid), None);
        }
        grid.drag.as_mut().unwrap().target = Some(1);
        grid.cells[0].active = false;
        assert!(drag_frames(&grid, &geo).unwrap().1.is_some());
        assert_eq!(drag_preview(&grid), None);
        grid.cells[0].active = true;
        grid.live_outputs[0].windows[0].1[0] = 0.125;
        assert_eq!(drag_preview(&grid), None);
        grid.drag.as_mut().unwrap().outline = usize::MAX;
        assert_eq!(drag_frames(&grid, &geo), None);
        assert_eq!(drag_preview(&grid), None);
    }

    #[test]
    fn cells_stay_inside_the_panel_and_never_overlap() {
        for (count, cols) in [(1usize, 1u32), (2, 2), (7, 3), (9, 3), (13, 4), (31, 7)] {
            let g = geom(count, cols);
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
            for (i, a) in g.cells.iter().enumerate() {
                for b in g.cells.iter().skip(i + 1) {
                    assert!(
                        !rects_overlap(a.cell, b.cell),
                        "count={count} cells overlap"
                    );
                }
            }
        }
    }

    #[test]
    fn panel_fits_the_screen_even_with_every_tag() {
        for (w, h) in [
            (1024.0, 768.0),
            (1366.0, 768.0),
            (1920.0, 1080.0),
            (3840.0, 2160.0),
            (800.0, 480.0),
            (320.0, 200.0),
            (180.0, 120.0),
        ] {
            let g = grid_geometry([0.0, 0.0, w, h], 31, 7);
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
    fn the_grid_shape_matches_the_requested_columns() {
        let one = geom(1, 1);
        assert_eq!((one.cols, one.rows), (1, 1));

        let nine = geom(9, 3);
        assert_eq!((nine.cols, nine.rows), (3, 3));
        // Row-major order: cell 4 sits one column right and one row down
        // from cell 3, and exactly below cell 1.
        let row_y = nine.cells[1].cell[1];
        assert!(nine.cells[4].cell[1] > row_y);
        assert_eq!(nine.cells[4].cell[0], nine.cells[1].cell[0]);

        let thirty_one = geom(31, 7);
        assert_eq!((thirty_one.cols, thirty_one.rows), (7, 5));

        // More columns than cells collapses to the cell count.
        let two = geom(2, 9);
        assert_eq!((two.cols, two.rows), (2, 1));
    }

    #[test]
    fn a_click_in_a_cell_finds_that_cell() {
        let g = geom(13, 4);
        for (index, cell) in g.cells.iter().enumerate() {
            let [x, y] = center(cell.cell);
            assert_eq!(cell_at(&g, None, x, y), Some(index));
            // The lift keeps the centre where it is.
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
        use crate::backend::compositor_common::layout_strip::scaled_about;

        let g = geom(9, 4);
        let index = 5;
        let cell = &g.cells[index];
        let (card, frame) = presented_cell(cell, true);
        // The presented rectangles are the renderers' own transform.
        let pivot = center(cell.cell);
        assert_eq!(
            card,
            scaled_about(cell.cell, pivot, selected_scale(cell.cell))
        );
        assert_eq!(
            frame,
            scaled_about(cell.frame, pivot, selected_scale(cell.cell))
        );
        assert_eq!(presented_cell(cell, false), (cell.cell, cell.frame));
        // The lift grows the card past its unscaled edges on every side.
        assert!(card[0] < cell.cell[0] && card[1] < cell.cell[1]);
        assert!(card[0] + card[2] > cell.cell[0] + cell.cell[2]);

        // A point in the inter-cell gap left of the cell — dead space as far
        // as the unscaled grid is concerned — is under the drawn overhang,
        // so it is the selected cell.
        let (x, y) = (cell.cell[0] - 2.0, card[1] + card[3] * 0.5);
        assert!(card[0] < x, "the overhang covers the gap");
        assert_eq!(cell_at(&g, None, x, y), None, "unscaled: the gap");
        assert_eq!(cell_at(&g, Some(index), x, y), Some(index));

        // The outer focus ring fits between cells without hiding a label.
        for (other, neighbour) in g.cells.iter().enumerate() {
            let ring = [card[0] - 2., card[1] - 2., card[2] + 4., card[3] + 4.];
            assert!(other == index || !rects_overlap(ring, neighbour.cell));
        }

        // A wireframe on the lifted cell is hit at its drawn rectangle: the
        // left edge of a left-half window sits left of the unscaled frame.
        let windows = [[0.0, 0.0, 0.5, 1.0]];
        let wire = layout_strip::window_rect(frame, windows[0]);
        assert!(wire[0] < cell.frame[0]);
        assert_eq!(
            frame_window_at(frame, &windows, wire[0] + 2.0, wire[1] + 2.0),
            Some(0)
        );
        assert_eq!(
            frame_window_at(cell.frame, &windows, wire[0] + 2.0, wire[1] + 2.0),
            None,
            "the unscaled frame misses what is drawn"
        );
    }

    #[test]
    fn the_neighbour_painted_after_the_lifted_cell_keeps_its_own_edge() {
        // Both renderers walk `geometry.cells` in index order, so cell
        // `index + 1` is painted over the lift's rightward overhang while
        // cell `index - 1` is painted under it. Answering the selected cell
        // first would hand that strip — visibly the neighbour's card — to
        // the selected tag, and a press there would jump to the wrong tag.
        // Exercise paint-order hit testing even when a custom grid has
        // touching cards, unlike the normal layout with its 10 px gutter.
        let mut g = geom(9, 4);
        for (i, cell) in g.cells.iter_mut().enumerate() {
            let offset = CELL_GAP * (i % 4) as f32;
            cell.cell[0] -= offset;
            cell.frame[0] -= offset;
        }
        let index = 5;
        let (card, _) = presented_cell(&g.cells[index], true);
        let right = &g.cells[index + 1];
        let y = card[1] + card[3] * 0.5;
        assert!(y > right.cell[1] && y < right.cell[1] + right.cell[3]);
        let overhang = card[0] + card[2] - right.cell[0];
        assert!(
            overhang > 1.0,
            "the lift must reach into the later neighbour"
        );
        let x = right.cell[0] + overhang * 0.5;
        assert_eq!(cell_at(&g, None, x, y), Some(index + 1));
        assert_eq!(
            cell_at(&g, Some(index), x, y),
            Some(index + 1),
            "the card painted last owns the pixel"
        );

        // The earlier neighbour is painted first, so there the lift wins.
        let left = &g.cells[index - 1];
        let lx = left.cell[0] + left.cell[2] - 1.0;
        assert_eq!(cell_at(&g, None, lx, y), Some(index - 1));
        assert_eq!(cell_at(&g, Some(index), lx, y), Some(index));
    }

    #[test]
    fn the_panel_card_is_hit_separately_from_its_cells() {
        let g = geom(13, 4);
        let [px, py, pw, ph] = g.panel;
        // The title band is panel but no cell; so is every cell's interior.
        assert!(panel_contains(&g, px + 1.0, py + 1.0));
        let [x, y] = center(g.cells[0].cell);
        assert!(panel_contains(&g, x, y));
        // The scrim around the card is not.
        assert!(!panel_contains(&g, px - 1.0, py - 1.0));
        assert!(!panel_contains(&g, px + pw + 1.0, py + ph + 1.0));
        assert!(
            !panel_contains(&g, px + pw, py + ph),
            "far edge is exclusive"
        );
    }

    #[test]
    fn negative_and_nonzero_origins_offset_render_and_hit_test_together() {
        let viewport = [-1920.0, 180.0, 1920.0, 1080.0];
        let g = grid_geometry(viewport, 9, 3);
        let [px, py, pw, ph] = g.panel;
        assert!(px >= viewport[0]);
        assert!(py >= viewport[1]);
        assert!(px + pw <= viewport[0] + viewport[2] + 0.5);
        assert!(py + ph <= viewport[1] + viewport[3] + 0.5);

        let [x, y] = center(g.cells[3].cell);
        assert_eq!(cell_at(&g, None, x, y), Some(3));
        assert_eq!(
            cell_at(&g, None, x - viewport[0], y - viewport[1]),
            None,
            "monitor-local coordinates must not hit global grid geometry"
        );
    }

    #[test]
    fn the_label_rides_the_selected_cells_scale() {
        let g = geom(9, 3);
        let cell = g.cells[4];
        let scaled = [
            cell.cell[0] + 3.0,
            cell.cell[1] + 2.0,
            cell.cell[2] * 1.12,
            cell.cell[3] * 1.12,
        ];
        let origin = label_origin(&cell, scaled, 1.12);
        assert_eq!(origin[0], scaled[0] + cell.label_offset[0] * 1.12);
        assert_eq!(origin[1], scaled[1] + cell.label_offset[1] * 1.12);
    }

    #[test]
    fn the_urgent_badge_sits_in_the_label_bands_right_end() {
        let g = geom(9, 3);
        for cell in &g.cells {
            let badge = urgent_badge_rect(cell.cell, 1.0);
            let [x, y, w, _] = cell.cell;
            assert_eq!(badge[2], badge[3], "the badge is a circle");
            assert!(badge[0] > x && badge[0] + badge[2] < x + w);
            assert!(
                badge[1] >= y && badge[1] + badge[3] <= y + LABEL_H + 0.01,
                "the badge must stay inside the label band, clear of the frame"
            );
            // Right-aligned against the same inset the frame uses.
            assert!((badge[0] + badge[2] - (x + w - FRAME_PAD)).abs() < 0.001);
            let budget = label_max_width(cell.cell, 1.0);
            assert!(budget > 0.0);
            assert!(cell.label_offset[0] + budget <= badge[0] - cell.cell[0] + 0.01);
        }
    }

    #[test]
    fn the_urgent_badge_rides_the_selected_cells_scale() {
        let g = geom(9, 3);
        let cell = g.cells[4];
        let pivot = center(cell.cell);
        let scaled =
            crate::backend::compositor_common::layout_strip::scaled_about(cell.cell, pivot, 1.12);
        let badge = urgent_badge_rect(scaled, 1.12);
        assert!((badge[2] - BADGE_D * 1.12).abs() < 0.001);
        // Scaled about the pivot, the badge's own centre lands where the
        // unscaled badge's centre was carried by the same transform.
        let unscaled = urgent_badge_rect(cell.cell, 1.0);
        let [ux, uy] = center(unscaled);
        let expect_x = pivot[0] + (ux - pivot[0]) * 1.12;
        let expect_y = pivot[1] + (uy - pivot[1]) * 1.12;
        let [bx, by] = center(badge);
        assert!((bx - expect_x).abs() < 0.01, "{bx} vs {expect_x}");
        assert!((by - expect_y).abs() < 0.01, "{by} vs {expect_y}");
    }

    #[test]
    fn a_wireframe_hit_picks_the_topmost_outline() {
        let g = geom(9, 3);
        let frame = g.cells[0].frame;
        // Two overlapping outlines, the second drawn (and stacked) on top,
        // plus a third off in its own corner.
        let windows = [
            [0.1, 0.1, 0.5, 0.5],
            [0.3, 0.3, 0.5, 0.5],
            [0.7, 0.7, 0.2, 0.2],
        ];
        let point_in = |window: [f32; 4]| {
            let rect = layout_strip::window_rect(frame, window);
            center(rect)
        };

        // The overlap belongs to the topmost wireframe.
        let [x, y] = point_in([0.35, 0.35, 0.2, 0.2]);
        assert_eq!(frame_window_at(frame, &windows, x, y), Some(1));
        // Where only the lower wireframe sits, the lower one answers.
        let [x, y] = point_in([0.12, 0.12, 0.1, 0.1]);
        assert_eq!(frame_window_at(frame, &windows, x, y), Some(0));
        let [x, y] = point_in(windows[2]);
        assert_eq!(frame_window_at(frame, &windows, x, y), Some(2));
    }

    #[test]
    fn a_wireframe_hit_respects_the_frame_and_misses_empty_space() {
        let g = geom(9, 3);
        let cell = g.cells[0];
        let [fx, fy, fw, fh] = cell.frame;
        let windows = [[0.0, 0.0, 0.5, 0.5]];

        // The frame's padding and label band are not the wireframe: the same
        // normalized outline starts at the frame origin, not the cell origin.
        assert_eq!(
            frame_window_at(cell.frame, &windows, fx + 1.0, fy + 1.0),
            Some(0)
        );
        let [cx, cy, _, _] = cell.cell;
        assert_eq!(
            frame_window_at(cell.frame, &windows, cx + 1.0, cy + 1.0),
            None,
            "the cell's label band must not hit a wireframe drawn in the frame"
        );
        // Inside the frame but past the outline, and outside the grid
        // entirely: no hit.
        assert_eq!(
            frame_window_at(cell.frame, &windows, fx + fw * 0.9, fy + fh * 0.9),
            None
        );
        assert_eq!(frame_window_at(cell.frame, &windows, -50.0, -50.0), None);
        // An empty cell hits nothing.
        assert_eq!(frame_window_at(cell.frame, &[], fx + 1.0, fy + 1.0), None);
    }

    #[test]
    fn a_tiny_wireframe_is_hit_at_its_drawn_minimum_size() {
        let g = geom(9, 3);
        let [fx, fy, _, _] = g.cells[0].frame;
        // Smaller than the line-width floor the renderer clamps to; the hit
        // shape follows the drawn shape, not the raw normalized numbers.
        let windows = [[0.0, 0.0, 0.0001, 0.0001]];
        let floor = layout_strip::LINE_WIDTH * 2.0;
        assert_eq!(
            frame_window_at(
                g.cells[0].frame,
                &windows,
                fx + floor * 0.75,
                fy + floor * 0.75
            ),
            Some(0),
            "inside the clamped outline"
        );
        assert_eq!(
            frame_window_at(
                g.cells[0].frame,
                &windows,
                fx + floor * 2.0,
                fy + floor * 2.0
            ),
            None,
            "past the clamped outline"
        );
    }

    #[test]
    fn cell_gap_shrinks_on_a_narrow_grid() {
        assert_eq!(cell_gap(1920.0), CELL_GAP);
        assert!(cell_gap(200.0) < CELL_GAP);
        let g = grid_geometry([0.0, 0.0, 200.0, 160.0], 2, 4);
        let a = g.cells[0].cell;
        let b = g.cells[1].cell;
        assert!(b[0] - (a[0] + a[2]) < CELL_GAP);
        assert!(b[0] >= a[0] + a[2]);
        for cell in &g.cells {
            assert!(cell.cell[0] + cell.cell[2] <= 200.0 + 0.01);
            assert!(cell.cell[1] + cell.cell[3] <= 160.0 + 0.01);
        }
        let lift = layout_strip::selected_scale(g.cells[0].cell);
        assert!(lift < layout_strip::SELECTED_SCALE);
        for cell in &g.cells {
            let (card, _) = presented_cell(cell, true);
            assert!(card[0] + card[2] <= 200.0 + (card[2] - cell.cell[2]) + 0.01);
        }
    }
}
