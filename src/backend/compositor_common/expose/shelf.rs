//! Workspace destinations share their painted geometry with pointer targeting.
use crate::backend::api::TagsGridCell;
use crate::backend::compositor_common::{
    layout_strip,
    system_ui_panel::{Control, ControlStyle},
    tags_grid::{GridCell, TagsGridGeometry},
    ui_theme::UiPalette,
};

#[derive(Debug, Clone, PartialEq)]
pub struct Shelf {
    pub geometry: TagsGridGeometry,
    pub cells: Vec<TagsGridCell>,
    /// Published entry index and its destination on the primary active
    /// workspace of each unlocked display, in back-to-front order.
    pub(crate) live: Vec<(usize, [f32; 4])>,
}

/// Choose complete instructions before falling back to an ellipsis. A short
/// caption keeps both the action and its cancellation key readable on small
/// outputs without reducing the configured font size.
fn caption(kind: usize, font: &str, size: f32, width: u32) -> String {
    const OPTIONS: [&[&str]; 3] = [
        &[
            "Drag a window to move it · M for keyboard · Click a workspace to switch",
            "Drag to move · M for keys · Click to switch",
            "Drag to move · M for keys",
            "Drag · M for keys",
            "M moves",
        ],
        &[
            "Release over a workspace to move · Esc to cancel",
            "Drop on workspace · Esc cancels",
            "Drop to move · Esc cancels",
            "Drop · Esc cancels",
            "Drop · Esc",
            "Esc",
        ],
        &[
            "Arrows choose a workspace · Enter to move · Esc to cancel",
            "Arrows · Enter to move · Esc",
            "Arrows · Enter · Esc",
            "Enter · Esc",
            "Esc",
        ],
    ];
    OPTIONS[kind]
        .iter()
        .find(|text| {
            crate::backend::compositor_font::fit_ui_text(text, font, size, width) == **text
        })
        .copied()
        .unwrap_or_default()
        .to_owned()
}

impl Shelf {
    pub(crate) fn new(
        viewport: [f32; 4],
        cells: Vec<TagsGridCell>,
        tags_per_display: usize,
        font_px: f32,
    ) -> Option<Self> {
        let [vx, vy, vw, vh] = viewport;
        if !viewport.iter().all(|v| v.is_finite())
            || vw < 200.
            || vh < 240.
            || cells.is_empty()
            || cells.len() > 128
            || tags_per_display == 0
            || !font_px.is_finite()
        {
            return None;
        }
        let font = font_px.clamp(14., 32.);
        let width = (vw - 32.).min(950.);
        let cols = tags_per_display
            .min(((width - 24.) / 56.).floor() as usize)
            .max(1);
        let groups = cells.len().div_ceil(tags_per_display);
        let rows = (0..groups)
            .map(|g| {
                (cells.len() - g * tags_per_display)
                    .min(tags_per_display)
                    .div_ceil(cols)
            })
            .sum::<usize>();
        let pad = 12.;
        let gap = 8.;
        let footer = font + 12.;
        let cell_w = ((width - pad * 2. - gap * (cols - 1) as f32) / cols as f32).min(112.);
        let cell_h = (cell_w * 0.72 + font)
            .min((vh * 0.32 - footer - pad * 2. - gap * (rows - 1) as f32) / rows as f32)
            .floor();
        if cell_w < 44. || cell_h < font + 24. {
            return None;
        }
        let panel_w = cols as f32 * cell_w + gap * (cols - 1) as f32 + 2. * pad;
        let panel_h = rows as f32 * cell_h + gap * (rows - 1) as f32 + footer + 2. * pad;
        let x = vx + (vw - panel_w) * 0.5;
        let y = vy + vh - panel_h - 16.;
        let mut placed = Vec::with_capacity(cells.len());
        let mut row_base = 0;
        for group in cells.chunks(tags_per_display) {
            for i in 0..group.len() {
                let left = x + pad + (i % cols) as f32 * (cell_w + gap);
                let top = y + pad + (row_base + i / cols) as f32 * (cell_h + gap);
                placed.push(GridCell {
                    cell: [left, top, cell_w, cell_h],
                    frame: [
                        left + 6.,
                        top + font + 7.,
                        cell_w - 12.,
                        cell_h - font - 13.,
                    ],
                    label_offset: [6., 3.],
                });
            }
            row_base += group.len().div_ceil(cols);
        }
        Some(Self {
            geometry: TagsGridGeometry {
                panel: [x, y, panel_w, panel_h],
                title: [x + pad, y + pad],
                caption_center: [x + panel_w * 0.5, y + panel_h - footer * 0.5 - pad],
                hint: [x + pad, y + panel_h - footer - pad],
                cells: placed,
                cols: cols as u32,
                rows: rows as u32,
            },
            cells,
            live: Vec::new(),
        })
    }

    /// A short last row on display A must never shift the column
    /// positions of display B. Use the painted centers, including gaps.
    pub(crate) fn neighbor(
        &self,
        index: usize,
        dir: crate::backend::api::ExposeNavDirection,
    ) -> Option<usize> {
        use crate::backend::api::ExposeNavDirection::*;
        let [x, y, w, h] = self.geometry.cells.get(index)?.cell;
        let [dx, dy] = match dir {
            Left => [-1., 0.],
            Right => [1., 0.],
            Up => [0., -1.],
            Down => [0., 1.],
        };
        self.geometry
            .cells
            .iter()
            .enumerate()
            .filter_map(|(i, cell)| {
                let [a, b, _, _] = cell.cell;
                let distance = (a - x) * dx + (b - y) * dy;
                (distance > 0. && (a - x).abs() * dy.abs() < w && (b - y).abs() * dx.abs() < h)
                    .then_some((i, distance))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i)
    }

    pub(crate) fn controls<'a>(
        &'a self,
        style: &'a ControlStyle<'_>,
        target: Option<usize>,
    ) -> impl Iterator<Item = Control> + 'a {
        let surface = std::iter::once(Control {
            rect: self.geometry.panel,
            radius: 18.,
            fill: UiPalette::faded(style.ui.panel, style.opacity),
            stroke: Some(UiPalette::ink(style.ui.hint_ink, 0.24 * style.opacity)),
        });
        surface.chain(
            self.geometry
                .cells
                .iter()
                .zip(&self.cells)
                .enumerate()
                .flat_map(move |(i, (geometry, cell))| {
                    let chosen = target == Some(i);
                    let [r, g, b, _] = style.accent;
                    let edge = if chosen || cell.active {
                        [r, g, b, style.opacity]
                    } else {
                        UiPalette::ink(style.ui.hint_ink, 0.24 * style.opacity)
                    };
                    let base = Control {
                        rect: geometry.cell,
                        radius: 9.,
                        fill: if chosen {
                            [r, g, b, 0.30 * style.opacity]
                        } else if cell.active {
                            [r, g, b, 0.11 * style.opacity]
                        } else {
                            UiPalette::faded(style.ui.field, style.opacity * 0.85)
                        },
                        stroke: Some(edge),
                    };
                    let marker = Control {
                        rect: [
                            geometry.cell[0] + geometry.cell[2] - 12.,
                            geometry.cell[1] + 7.,
                            5.,
                            5.,
                        ],
                        radius: 2.5,
                        fill: if cell.urgent {
                            [1., 0.58, 0.2, style.opacity]
                        } else {
                            edge
                        },
                        stroke: None,
                    };
                    std::iter::once(base)
                        .chain((cell.occupied || cell.urgent).then_some(marker))
                        .chain(cell.windows.iter().map(move |window| Control {
                            rect: layout_strip::window_rect(geometry.frame, *window),
                            radius: 2.,
                            fill: UiPalette::ink(style.ui.item_ink, 0.08 * style.opacity),
                            stroke: Some(UiPalette::ink(style.ui.item_ink, 0.45 * style.opacity)),
                        }))
                }),
        )
    }

    pub(crate) fn labels(&self, font: &str, size: f32) -> Vec<(Vec<u8>, u32, u32)> {
        use crate::backend::compositor_font::{fit_ui_text, render_ui_rows};
        let ink = crate::backend::compositor_common::ui_theme::palette().item_ink;
        self.cells
            .iter()
            .zip(&self.geometry.cells)
            .map(|(cell, geometry)| (cell.display_label(), geometry.cell[2] - 12.))
            .chain([0, 1, 2].map(|kind| {
                let width = self.geometry.panel[2] - 24.;
                (caption(kind, font, size, width as u32), width)
            }))
            .map(|(text, width)| {
                render_ui_rows(
                    &fit_ui_text(&text, font, size, width as u32),
                    font,
                    size,
                    1.,
                    ink,
                    0.,
                )
            })
            .collect()
    }

    /// All three hints are cached at entry. A move only chooses a slot.
    pub(crate) fn label_positions(
        &self,
        cue: Option<super::TransferCue>,
    ) -> impl Iterator<Item = (usize, [f32; 2])> + '_ {
        let hint = match cue {
            None => 0,
            Some(c) if c.pointer.is_some() => 1,
            Some(_) => 2,
        };
        self.geometry
            .cells
            .iter()
            .map(|g| {
                [
                    g.cell[0] + g.cell[2] * 0.5,
                    g.frame[1] - (g.frame[1] - g.cell[1]) * 0.5,
                ]
            })
            .enumerate()
            .chain(std::iter::once((
                self.cells.len() + hint,
                self.geometry.caption_center,
            )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compact_captions_keep_complete_instructions_at_the_configured_font_size() {
        let font = "DejaVu Sans 14";
        let size = crate::backend::compositor_font::ui_font_pixel_size(font);
        let shelf = Shelf::new([0., 0., 380., 650.], cells(9), 9, size).unwrap();
        let width = (shelf.geometry.panel[2] - 24.) as u32;
        for kind in 0..3 {
            let text = caption(kind, font, size, width);
            assert!(!text.is_empty() && !text.contains('…'));
            assert_eq!(
                crate::backend::compositor_font::fit_ui_text(&text, font, size, width),
                text
            );
            assert!(text.contains(if kind == 0 { "M" } else { "Esc" }));
        }
        assert!(caption(0, font, size, 1000).starts_with("Drag a window to move it"));
        assert!(caption(1, font, size, 1000).starts_with("Release over a workspace"));
        assert!(caption(2, font, size, 1000).starts_with("Arrows choose a workspace"));
    }
    fn cells(n: usize) -> Vec<TagsGridCell> {
        (0..n)
            .map(|i| TagsGridCell {
                tag_index: i % 9,
                output_number: Some((i / 9) as i32),
                summary: Default::default(),
                windows: vec![],
                occupied: false,
                urgent: false,
                active: i % 9 == 0,
            })
            .collect()
    }
    #[test]
    fn cells_remain_targetable_on_offset_and_compact_outputs() {
        for viewport in [[-1280., 80., 1280., 800.], [0., 0., 740., 650.]] {
            let shelf = Shelf::new(viewport, cells(9), 9, 18.).unwrap();
            for (i, g) in shelf.geometry.cells.iter().enumerate() {
                assert_eq!(
                    crate::backend::compositor_common::tags_grid::cell_at(
                        &shelf.geometry,
                        None,
                        g.cell[0] + g.cell[2] * 0.5,
                        g.cell[1] + g.cell[3] * 0.5
                    ),
                    Some(i)
                );
            }
            assert_eq!(shelf.label_positions(None).count(), 10);
        }
        assert!(Shelf::new([0., 0., 100., 100.], cells(9), 9, 18.).is_none());
    }
}
