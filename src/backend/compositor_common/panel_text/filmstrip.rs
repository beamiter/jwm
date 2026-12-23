//! The same caption texture carries the shortcuts and the live size estimate
//! on every compositor. Selection changes invalidate it, timer frames do not.
use super::{Bitmap, surface::Surface, ui_theme};
use crate::backend::{api::LayoutFilmstrip, compositor_common::layout_strip::StripGeometry};

pub(super) fn caption(
    strip: &LayoutFilmstrip,
    geometry: &StripGeometry,
    caption: &str,
    font: &str,
    size: f32,
    scale: f32,
) -> Option<Bitmap> {
    let [x, y, width, label_h] = geometry.labels;
    if label_h <= 0. {
        return None;
    }
    let height = geometry.countdown[1] - y;
    let mut surface = Surface::new(width, height, font, scale)?;
    let ui = ui_theme::palette();
    for (i, (layout, cell)) in strip.cells.iter().zip(&geometry.cells).enumerate() {
        let [left, _, w, _] = cell.cell;
        let name = match layout.label {
            "Centered Master" => "Centered",
            "Bottom Stack" => "B-Stack",
            "Three Column" => "Columns",
            other => other,
        };
        let text = if w < 60. {
            (i + 1).to_string()
        } else if i < 9 {
            format!("{}  {name}", i + 1)
        } else {
            name.to_owned()
        };
        let ink = if i == strip.selected {
            ui.panel_title_ink
        } else {
            ui.hint_ink
        };
        let small = (size * 0.94)
            .round()
            .clamp(13., 17.)
            .min((w / 5.2).max(13.));
        let image = surface.label(&text, small, w + 3., ink);
        surface.centered(image, left - x + w * 0.5, label_h * 0.5);
    }
    let image = surface.label(caption, size.min(21.), width, ui.item_ink);
    surface.centered(image, width * 0.5, (height + label_h) * 0.5);
    Some(surface.image)
}
