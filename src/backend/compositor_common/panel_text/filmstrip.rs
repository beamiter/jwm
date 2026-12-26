//! The same caption texture carries the shortcuts and the live size estimate
//! on every compositor. Selection changes invalidate it, timer frames do not.
use super::{Bitmap, surface::Surface, ui_theme};
use crate::backend::{
    api::{LayoutFilmstrip, LayoutStripButton},
    compositor_common::layout_strip::StripGeometry,
};

fn short_name(label: &str) -> &str {
    match label {
        "Centered Master" => "Centered",
        "Bottom Stack" => "B-Stack",
        "Three Column" => "Columns",
        other => other,
    }
}

/// Use the existing title texture so the controls share one position and
/// one raster across X11, nested Wayland and native Wayland.
pub(super) fn heading(
    strip: &LayoutFilmstrip,
    geometry: &StripGeometry,
    title: &str,
    font: &str,
    size: f32,
    scale: f32,
) -> Option<Bitmap> {
    let pair = strip.comparison?;
    let buttons = geometry.comparison_buttons()?;
    let x = geometry.title[0];
    let h = buttons[0][3];
    let mut sheet = Surface::new(geometry.strip[2], h, font, scale)?;
    let ui = ui_theme::palette();
    let accent = ui
        .semantic_tokens()
        .accent
        .map(|channel| (channel * 255.).round() as u8);
    let room = buttons[0][0] - x - 10.;
    let status = if strip.paused { "Paused" } else { "Auto" };
    let (heading, px) = if room < 168. {
        (status, size.clamp(14., 17.))
    } else if room < 330. {
        (
            if strip.paused {
                "Layouts   ·   Paused"
            } else {
                "Layouts   ·   Auto"
            },
            size.min(18.),
        )
    } else {
        (title, size.min(21.))
    };
    sheet.put(
        sheet.label(heading, px, room, ui.panel_title_ink),
        0.,
        h * 0.5,
    );
    for (([left, _, width, _], index), role) in
        buttons.into_iter().zip(pair).zip(["Original", "Preview"])
    {
        let selected = strip.selected == index;
        let pressed = strip.button_press == Some(LayoutStripButton::Compare(index));
        let name = short_name(strip.cells.get(index)?.label);
        let text = if width >= 150. {
            format!("{role}   ·   {name}")
        } else if width >= 108. {
            format!("{role}  {}", index + 1)
        } else {
            role.to_owned()
        };
        let ink = if selected {
            ui.panel_title_ink
        } else {
            ui.item_ink
        };
        let fill = match (pressed, selected) {
            (true, _) => [90, 230],
            (_, true) => [56, 168],
            _ => [12, 45],
        };
        let start = left - x;
        sheet.rounded_label(
            [start, 0., width, h],
            9.,
            if selected || pressed { accent } else { ink },
            fill,
        );
        let label = sheet.label(&text, (size * 0.85).clamp(14., 18.), width - 16., ink);
        let offset = start + (width - label.1 as f32 / scale) * 0.5;
        sheet.over(label, offset, h * 0.5);
        if selected {
            sheet.rounded_label(
                [start + width * 0.35, h - 3., width * 0.3, 3.],
                1.5,
                ink,
                [205, 205],
            );
        }
    }
    Some(sheet.image)
}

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
    for (i, cell) in geometry.visible_cells() {
        let layout = strip.cells.get(i)?;
        let [left, _, w, _] = cell.cell;
        let name = short_name(layout.label);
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
        if strip.comparison.is_some_and(|[original, _]| original == i) {
            surface.rounded_label(
                [left - x + w * 0.25, label_h - 2., w * 0.5, 2.],
                1.,
                ui.item_ink,
                [175, 175],
            );
        }
    }
    let mut text_width = width;
    if let Some(buttons) = geometry.page_buttons() {
        text_width -= 2. * (buttons[0].1[2] + 6.);
        let accent = ui
            .semantic_tokens()
            .accent
            .map(|c| (c * 255.).round() as u8);
        for ((button, [left, top, w, h]), arrow) in buttons.into_iter().zip(["←", "→"]) {
            let pressed = strip.button_press == Some(button);
            let area = [left - x, top - y, w, h];
            surface.rounded_label(
                area,
                8.,
                accent,
                if pressed { [90, 230] } else { [30, 105] },
            );
            let label = surface.label(arrow, size.clamp(17., 21.), w - 4., ui.panel_title_ink);
            surface.centered(label, area[0] + w * 0.5, area[1] + h * 0.5);
        }
    }
    let short;
    let caption = if text_width < 370. {
        let selected = strip.cells.get(strip.selected)?;
        let name = short_name(selected.label);
        let suffix = if strip.examples { " · Example" } else { "" };
        short = format!(
            "{} / {}  ·  {name}{suffix}",
            strip.selected + 1,
            strip.cells.len()
        );
        &short
    } else {
        caption
    };
    let image = surface.label(caption, size.min(21.), text_width, ui.item_ink);
    surface.centered(image, width * 0.5, (height + label_h) * 0.5);
    Some(surface.image)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{api::LayoutFilmCell, compositor_common::layout_strip::strip_geometry};

    #[test]
    fn layout_picker_page_buttons_repaint_on_press_at_fractional_scale() {
        use crate::backend::compositor_common::layout_strip::picker_geometry;
        let g = picker_geometry([-400., 0., 400., 570.], 13, 4);
        let mut strip = LayoutFilmstrip {
            cells: vec![
                LayoutFilmCell {
                    label: "Grid",
                    ..Default::default()
                };
                13
            ],
            selected: 4,
            comparison: Some([0, 4]),
            ..Default::default()
        };
        for scale in [1., 1.25, 1.5, 2.] {
            let render = |s: &LayoutFilmstrip| {
                caption(s, &g, "5 / 13 · Grid", "sans 12", 18., scale).unwrap()
            };
            strip.button_press = None;
            let before = render(&strip);
            assert_eq!(before.1, (scale * g.labels[2]).ceil() as u32);
            for (button, _) in g.page_buttons().unwrap() {
                strip.button_press = Some(button);
                assert_ne!(before.0, render(&strip).0);
            }
        }
    }

    #[test]
    fn layout_picker_heading_survives_narrow_outputs_and_fractional_scale() {
        for width in [400., 1280.] {
            let geometry = strip_geometry([0., 0., width, 720.], 13);
            let mut strip = LayoutFilmstrip {
                cells: vec![
                    LayoutFilmCell {
                        label: "Centered Master",
                        ..Default::default()
                    };
                    13
                ],
                comparison: Some([0, 4]),
                ..Default::default()
            };
            let render = |strip: &LayoutFilmstrip| {
                heading(
                    strip,
                    &geometry,
                    "Layouts · Auto-apply paused",
                    "sans 12",
                    18.,
                    1.5,
                )
                .unwrap()
            };
            let before = render(&strip);
            strip.selected = 4;
            let after = render(&strip);
            assert_eq!(before.1, (geometry.strip[2] * 1.5).ceil() as u32);
            assert_eq!(before.2, 45);
            assert_ne!(before.0, after.0);
            strip.button_press = Some(LayoutStripButton::Compare(0));
            assert_ne!(after.0, render(&strip).0);
        }
    }
}
