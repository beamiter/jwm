//! Filmstrip and workspace overview use the policy's exact thumbnail geometry.
use super::Canvas;
use crate::backend::api::SystemUiOverlay;
use crate::backend::compositor_common::{layout_strip as film, tags_grid, ui_theme::UiPalette};

type Rect = [f32; 4];
const CLEAR: [f32; 4] = [0.; 4];

fn outline(canvas: &mut Canvas, rect: Rect, ink: [f32; 4]) {
    canvas.round(
        rect,
        film::window_radius(rect[2], rect[3]),
        CLEAR,
        Some(ink),
    );
}

fn captions(canvas: &mut Canvas, panel: Rect, title: [f32; 2], center: [f32; 2], hint: [f32; 2]) {
    canvas.label(0, title[0], title[1], Some(panel));
    let (w, h) = canvas.dims(2);
    canvas.label(2, center[0] - w * 0.5, center[1] - h * 0.5, Some(panel));
    canvas.label(3, hint[0], hint[1], Some(panel));
}

fn gate(canvas: &mut Canvas, rect: Rect, accent: [f32; 4], selected: bool, active: bool) {
    let [x, y, w, h] = rect;
    if active {
        canvas.round(
            [x + 2., y + 2., (w - 4.).max(0.), (h - 4.).max(0.)],
            film::cell_radius(w, h),
            CLEAR,
            Some(UiPalette::faded(accent, 0.7)),
        );
    }
    if selected {
        canvas.round(
            [x - 2., y - 2., w + 4., h + 4.],
            film::cell_radius(w, h) + 1.,
            CLEAR,
            Some(accent),
        );
    }
}

pub(super) fn draw(
    canvas: &mut Canvas,
    overlay: &SystemUiOverlay,
    viewport: Rect,
    ui: &UiPalette,
    accent: [f32; 4],
    geometry: Option<&tags_grid::TagsGridGeometry>,
    blurred: bool,
) {
    let line = UiPalette::ink(ui.item_ink, 0.8);
    let dim = UiPalette::ink(ui.hint_ink, 0.6);
    if let Some(strip) = &overlay.filmstrip {
        let geo = film::strip_geometry(viewport, strip.cells.len());
        canvas.round(
            geo.panel,
            film::panel_radius(geo.panel[2], geo.panel[3]),
            ui.panel,
            Some(UiPalette::faded(accent, ui.panel_ring_alpha)),
        );
        canvas.round(geo.strip, 4., ui.track, None);
        for (i, cell) in geo.cells.iter().enumerate() {
            let selected = i == strip.selected;
            let (rect, frame) = film::presented_cell(cell, selected);
            canvas.round(
                rect,
                film::cell_radius(rect[2], rect[3]),
                UiPalette::faded(ui.chip, if selected { 1. } else { 0.7 }),
                None,
            );
            outline(canvas, frame, dim);
            if let Some(content) = strip.cells.get(i) {
                let ink = if selected { line } else { dim };
                if content.shows_bar {
                    canvas.round(
                        [
                            frame[0],
                            frame[1] + (frame[3] * 0.08).max(1.),
                            frame[2],
                            film::line_width(frame[2], frame[3]),
                        ],
                        0.,
                        ink,
                        None,
                    );
                }
                for window in &content.windows {
                    outline(canvas, film::window_rect(frame, *window), ink);
                }
            }
            gate(canvas, rect, accent, selected, false);
        }
        for hole in geo.sprockets {
            canvas.round(hole, hole[3] * 0.4, ui.panel, None);
        }
        canvas.round(geo.countdown, geo.countdown[3] * 0.5, ui.track, None);
        let fill = film::countdown_fill(geo.countdown, strip.countdown);
        if fill[2] > 0. {
            canvas.round(fill, fill[3] * 0.5, accent, None);
        }
        captions(canvas, geo.panel, geo.title, geo.caption_center, geo.hint);
        return;
    }
    if let (Some(grid), Some(geo)) = (&overlay.tags_grid, geometry) {
        canvas.surface(geo.panel, ui, accent, false, blurred);
        for (i, cell) in geo.cells.iter().enumerate() {
            let Some(content) = grid.cells.get(i) else {
                continue;
            };
            let selected = i == grid.selected;
            let (rect, frame) = tags_grid::presented_cell(cell, selected);
            canvas.round(
                rect,
                film::cell_radius(rect[2], rect[3]),
                UiPalette::faded(ui.chip, if selected { 1. } else { 0.7 }),
                None,
            );
            // An unavailable client surface still has a visible placement.
            // Live elements are inserted between this scene and foreground().
            let ink = if content.occupied { line } else { dim };
            for window in &content.windows {
                outline(canvas, film::window_rect(frame, *window), ink);
            }
        }
    }
}

/// Labels and feedback remain above live client content. All rectangles use
/// the exact presentation geometry that policy uses for pointer targets.
pub(super) fn foreground(
    canvas: &mut Canvas,
    overlay: &SystemUiOverlay,
    geo: &tags_grid::TagsGridGeometry,
    ui: &UiPalette,
    accent: [f32; 4],
) {
    let Some(grid) = &overlay.tags_grid else {
        return;
    };
    let config = crate::config::CONFIG.load();
    let description = config.system_ui_font();
    let font_size = crate::backend::compositor_font::ui_font_pixel_size(description);
    let target = grid.drag.as_ref().and_then(|drag| drag.target);
    for (i, cell) in geo.cells.iter().enumerate() {
        let Some(content) = grid.cells.get(i) else {
            continue;
        };
        let selected = i == grid.selected;
        let scale = if selected {
            film::selected_scale(cell.cell)
        } else {
            1.
        };
        let (rect, frame) = tags_grid::presented_cell(cell, selected);
        let ink = UiPalette::ink(
            if content.occupied {
                ui.item_ink
            } else {
                ui.hint_ink
            },
            0.48,
        );
        outline(canvas, frame, ink);

        // The persistent current-workspace mark sits inside the cell. The
        // keyboard selection stays outside, so the two remain distinguishable.
        gate(canvas, rect, accent, false, content.active);
        if content.active {
            let width = (rect[2] * 0.22).clamp(8., 38.).min(rect[2] - 4.).max(0.);
            canvas.round(
                [
                    rect[0] + (rect[2] - width) * 0.5,
                    rect[1] + rect[3] - 5.,
                    width,
                    2.,
                ],
                1.,
                accent,
                None,
            );
        }
        if selected || target == Some(i) {
            let [x, y, w, h] = rect;
            canvas.shape(
                [x - 1.5, y - 1.5, w + 3., h + 3.],
                film::cell_radius(w, h) + 1.,
                CLEAR,
                Some((accent, if target == Some(i) { 2.6 } else { 1.8 })),
            );
        }
        if content.urgent {
            let dot = tags_grid::urgent_badge_rect(rect, scale);
            canvas.round(dot, dot[2] * 0.5, config.behavior().attention_color, None);
        }
        let [x, y] = tags_grid::label_origin(cell, rect, scale);
        let budget = tags_grid::label_max_width(rect, scale).floor().max(0.) as u32;
        let px = (font_size * scale).min((frame[1] - y).max(1.) * 0.75);
        let text = crate::backend::compositor_font::fit_ui_text(
            &content.display_label(),
            description,
            px,
            budget,
        );
        let bitmap = crate::backend::compositor_font::render_ui_text_to_rgba(
            &text,
            description,
            px,
            if content.occupied {
                ui.item_ink
            } else {
                ui.hint_ink
            },
        );
        canvas.bitmap(bitmap, x, y);
    }
    if let Some((source, destination)) = tags_grid::drag_frames(grid, geo) {
        canvas.shape(
            source,
            film::window_radius(source[2], source[3]),
            UiPalette::faded(accent, 0.08),
            Some((UiPalette::faded(accent, 0.85), 1.8)),
        );
        if let Some(rect) = destination {
            canvas.shape(
                rect,
                film::window_radius(rect[2], rect[3]),
                CLEAR,
                Some((accent, 2.2)),
            );
        }
    }
    captions(canvas, geo.panel, geo.title, geo.caption_center, geo.hint);
}
