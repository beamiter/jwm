//! A clock face inside the existing single calculator copy target. There
//! is no timer here. The hands show the exact minute copied by Enter.
use super::{Bitmap, font, panel, surface::Surface, ui_theme};
use crate::backend::api::ClockAnswer;
use chrono::Timelike;
use std::f32::consts::TAU;

fn direction(turns: f32) -> [f32; 2] {
    let (sin, cos) = (TAU * turns).sin_cos();
    [sin, -cos]
}

fn dial(answer: &ClockAnswer, diameter: f32, scale: f32, ink: [u8; 4]) -> Option<Bitmap> {
    let size = (diameter * scale).round() as u32;
    let mut rgba = vec![0; font::rgba_texture_len(size, size)?];
    let mid = size as f32 * 0.5;
    let radius = mid - 1.;
    let unit = radius / 72.;
    let minutes = answer.time.minute() as f32;
    let minute = direction(minutes / 60.);
    let hour = direction((answer.time.hour() % 12) as f32 / 12. + minutes / 720.);
    for (i, pixel) in rgba.chunks_exact_mut(4).enumerate() {
        let x = (i as u32 % size) as f32 + 0.5 - mid;
        let y = (i as u32 / size) as f32 + 0.5 - mid;
        let r = x.hypot(y);
        if r > radius + 0.5 {
            continue;
        }
        let mut alpha = 0.07;
        let stroke = |[dx, dy]: [f32; 2], start: f32, end: f32, weight: f32| {
            let t = (dx * x + dy * y).clamp(start * unit, end * unit);
            (weight * unit * 0.5 + 0.5 - (x - dx * t).hypot(y - dy * t)).clamp(0., 1.)
        };
        if r > 48. * unit {
            // Only the nearest tick can cover this sample.
            let index = (x.atan2(-y) * 60. / TAU).round();
            let major = index as i32 % 5 == 0;
            let mark = stroke(
                direction(index / 60.),
                if major { 55. } else { 62. },
                65.,
                if major { 2.8 } else { 1.4 },
            );
            alpha = f32::max(alpha, mark * if major { 0.94 } else { 0.45 });
        }
        let hand = stroke(hour, -5., 32., 5.8).max(stroke(minute, -8., 48., 3.4));
        let hub = (5. * unit + 0.5 - r).clamp(0., 1.);
        alpha = alpha.max(hand).max(hub);
        pixel[..3].copy_from_slice(&ink[..3]);
        pixel[3] = (alpha * ink[3] as f32 * (radius - r + 0.5).min(1.)) as u8;
    }
    Some((rgba, size, size))
}

pub(super) fn raster(
    answer: &ClockAnswer,
    panes: panel::PickerPanes,
    desc: &str,
    size: f32,
    scale: f32,
    ui: &ui_theme::UiPalette,
) -> Option<Bitmap> {
    let w = panes.list_width(0) as f32;
    let h = panes.min_height;
    let mut sheet = Surface::new(w, h, desc, scale)?;
    let d = (w * 0.36).min(h * 0.7);
    let left = d + 0.11 * w;
    let width = w - left - 0.035 * w;
    let center = left + width * 0.5;
    sheet.centered(
        dial(answer, d, scale, ui.panel_title_ink)?,
        d * 0.5 + 0.06 * w,
        h * 0.5,
    );
    let label = sheet.label(&answer.city, size * 1.1, width, ui.panel_title_ink);
    sheet.centered(label, center, h * 0.22);
    let time = answer.time.format("%H:%M").to_string();
    let large = (size * 3.05).round();
    let measured = font::measure_ui_text_width(&time, desc, large) as f32;
    let px = large.min((large * (width - 2.) / measured.max(1.)).floor());
    let value = sheet.label(&time, px, width, ui.panel_title_ink);
    sheet.centered(value, center, h * 0.455);
    let date = sheet.label(
        &answer.time.format("%a, %b %-d %Y").to_string(),
        size,
        width,
        ui.item_ink,
    );
    sheet.centered(date, center, h * 0.68);
    let zone = sheet.label(
        &format!("UTC{}", answer.offset),
        size * 0.9,
        width,
        ui.hint_ink,
    );
    sheet.centered(zone, center, h * 0.82);
    Some(sheet.image)
}

fn comparison_width(width: f32, size: f32) -> f32 {
    width.min((size * 48.).clamp(780., 1040.))
}

/// Put the copy hint above the table so the footer can hold the stepper.
/// Only render complete shortcuts, dropping the least important first.
pub(super) fn heading(
    overlay: &super::SystemUiOverlay,
    width: u32,
    desc: &str,
    size: f32,
    scale: f32,
    ui: &ui_theme::UiPalette,
) -> Option<Bitmap> {
    let w = comparison_width(width as f32, size);
    let h = (size * 1.25).ceil();
    let mut sheet = Surface::new(w, h, desc, scale)?;
    let small = (size * 0.86).round().max(13.);
    let mut text = overlay.hint.as_str();
    // Keep the shift and the copy gesture on a compact card. The generic
    // title can yield to those two details when the full row will not fit.
    let copy = text.split("    ").next().unwrap_or_default();
    let reserve = font::measure_ui_text_width(copy, desc, small) as f32 + size + 3.;
    let mut title = overlay.title.as_str();
    if font::measure_ui_text_width(title, desc, size) as f32 + reserve > w {
        title = title
            .split_once('·')
            .map_or("Meeting", |(shift, _)| shift.trim());
    }
    let label = sheet.label(title, size, w, ui.panel_title_ink);
    let room = w - label.1 as f32 / scale - size;
    sheet.put(label, 0., h * 0.5);
    while !text.is_empty() {
        if font::measure_ui_text_width(text, desc, small) as f32 + 2. <= room {
            let hint = font::render_ui_rows(text, desc, small, scale, ui.hint_ink, 0.);
            let x = w - hint.1 as f32 / scale;
            sheet.put(hint, x, h * 0.5);
            break;
        }
        text = text.rsplit_once("    ").map_or("", |(main, _)| main);
    }
    Some(sheet.image)
}

/// One fitted bitmap for the whole plan keeps selection, click and copy
/// atomic. Short outputs lose decoration before they lose a city.
pub(super) fn meeting(
    rows: &[ClockAnswer],
    [width, height]: [f32; 2],
    desc: &str,
    size: f32,
    scale: f32,
    ui: &ui_theme::UiPalette,
) -> Option<Bitmap> {
    let source = rows.first()?;
    let w = comparison_width(width, size);
    let available = panel::ListBands {
        title: true,
        query: true,
        preview_actions: false,
        hint: true,
    }
    .available_height(height, size, ui);
    let n = rows.len() as f32;
    let wide = w >= 37. * size && available > (3.3 * n + 2.) * size;
    let top = if wide { size * 2. } else { 0. };
    // On a short, wide output wrap in reading order before falling back to
    // the launcher's single text line. Keep the entire plan one copy target.
    let min_pitch = (size * 1.4).ceil();
    let capacity = ((available - top) / min_pitch).floor() as usize;
    let columns = rows.len().div_ceil(capacity.max(1));
    let cell = w / columns as f32;
    if capacity == 0 || cell < size * if columns > 1 { 15. } else { 9. } {
        return None;
    }
    let lines = rows.len().div_ceil(columns) as f32;
    let pitch = ((available - top) / lines)
        .min(if wide { 4.1 } else { 3.45 } * size)
        .floor();
    let mut sheet = Surface::new(w, top + lines * pitch, desc, scale)?;
    let pad = 0.55 * size;
    let small = (size * 0.82).round().max(12.).min(size);
    let muted = ui.hint_ink;
    let ink = ui.panel_title_ink;
    let city = pad + 3.25 * size;
    let time = w * 0.336;
    let date = time + size * 5.6;
    let track = date + size * 8.5;
    let step = (w - track - size) / 24.;
    if wide {
        for (label, left) in [("City", city), ("Local time", time), ("Date", date)] {
            let text = sheet.label(label, small, size * 5.3, muted);
            sheet.put(text, left, top * 0.55);
        }
        for hour in [0, 9, 18, 24] {
            let text = sheet.label(&format!("{hour:02}"), small, size * 2., muted);
            sheet.centered(text, track + hour as f32 * step, top * 0.55);
        }
    }
    for (i, row) in rows.iter().enumerate() {
        let left = (i % columns) as f32 * cell;
        let cy = top + ((i / columns) as f32 + 0.5) * pitch;
        if i % columns == 0 && (i != 0 || wide) {
            sheet.rounded_label([pad, cy - pitch / 2., w - 2. * pad, 1.], 0., ink, [32, 32]);
        }
        if left > 0. {
            sheet.rounded_label(
                [left, cy - pitch * 0.33, 1., pitch * 0.66],
                0.,
                ink,
                [48, 48],
            );
        }
        let stacked = columns == 1 && pitch >= size * 2.9;
        let stamp = if wide || stacked {
            row.time.format("%H:%M").to_string()
        } else {
            row.short_time(source)
        };
        let zone = format!("UTC{}", row.offset);
        let upper = cy - 0.65 * size;
        let lower = cy + 0.67 * size;
        if wide {
            let d = 2.55 * size;
            sheet.centered(dial(row, d, scale, ink)?, pad + d / 2., cy);
            let room = time - city - pad;
            let name = sheet.label(&row.city, size, room, ink);
            sheet.put(name, city, upper);
            let offset = sheet.label(&zone, small, room, muted);
            sheet.put(offset, city, lower);
            let value = sheet.label(&stamp, size * 1.5, date - time - pad, ink);
            sheet.put(value, time, cy);
            let local = row.time.format("%a, %b %-d").to_string();
            let note = match (row.time.date() - source.time.date()).num_days() {
                -2 => "2 days earlier",
                -1 => "Previous day",
                0 if i == 0 => "Start",
                0 => "Same day",
                1 => "Next day",
                _ => "2 days later",
            };
            let label = sheet.label(&local, size, track - date - pad, ui.item_ink);
            sheet.put(label, date, upper);
            let label = sheet.label(note, small, track - date - pad, muted);
            sheet.put(label, date, lower);
            // A fixed local hour scale avoids implying an elapsed-time axis
            // on days when clocks jump or repeat. Larger marks span 09–18.
            for hour in 0..24 {
                let x = track + (hour as f32 + 0.5) * step;
                let work = (9..18).contains(&hour);
                let mut color = muted;
                color[3] = if work { 190 } else { 85 };
                sheet.dot([x, cy], step * if work { 0.61 } else { 0.36 }, color);
            }
            let x = track + (row.time.hour() as f32 + row.time.minute() as f32 / 60.) * step;
            let marker = size * 0.38;
            sheet.rounded_label(
                [x - marker / 2., cy - size * 0.64, marker, size * 1.28],
                marker * 0.5,
                ink,
                [255, 255],
            );
        } else {
            // Reserve the actual right-hand glyphs first. A fixed width can
            // clip the day suffix or offset on wider monospaced UI fonts.
            let title = if stacked { upper } else { cy };
            let value = sheet.label(&stamp, size, cell - 2. * pad, ink);
            let x = cell - pad - value.1 as f32 / scale;
            sheet.put(value, left + x, title);
            let name = sheet.label(&row.city, size, x - 2. * pad, ink);
            sheet.put(name, left + pad, title);
            if stacked {
                let offset = sheet.label(&zone, small, w - 2. * pad, muted);
                let x = w - pad - offset.1 as f32 / scale;
                sheet.put(offset, x, lower);
                let room = x - 2. * pad;
                let mut local = row.time.format("%a, %b %-d %Y").to_string();
                if font::measure_ui_text_width(&local, desc, small) as f32 > room - 1. {
                    local = row.time.format("%F").to_string();
                }
                let stamp = sheet.label(&local, small, room, muted);
                sheet.put(stamp, pad, lower);
            }
        }
    }
    Some(sheet.image)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, NaiveDate};

    #[test]
    fn meeting_preserves_every_row_on_compact_and_fractional_outputs() {
        let rows: Vec<_> = (0..6)
            .map(|i| ClockAnswer {
                city: "San Francisco".into(),
                time: NaiveDate::from_ymd_opt(2026, 7, 14)
                    .unwrap()
                    .and_hms_opt(i * 4, 30, 0)
                    .unwrap(),
                offset: FixedOffset::east_opt(3600).unwrap(),
                time_zone: None,
            })
            .collect();
        for scale in [1., 1.25, 1.5, 2.] {
            for theme in [ui_theme::UiTheme::Glass, ui_theme::UiTheme::GlassDark] {
                let ui = theme.palette();
                let card =
                    |width, height| meeting(&rows, [width, height], "Sans 12", 16., scale, ui);
                assert!(card(280., 90.).is_none());
                // The wide, short card fits two rows of three. Check for
                // both a city and a time in every cell, excluding the rules.
                let desc = "DejaVu Sans Mono 13";
                let (rgba, w, h) = meeting(
                    &rows,
                    [1156., 320.],
                    desc,
                    font::ui_font_pixel_size(desc),
                    scale,
                    ui,
                )
                .unwrap();
                let (w, h) = (w as usize, h as usize);
                for row in 0..2 {
                    for half in 0..6 {
                        let mut ys = row * h / 2 + 3..(row + 1) * h / 2 - 3;
                        let xs = half * w / 6 + 3..(half + 1) * w / 6 - 3;
                        assert!(ys.any(|y| xs.clone().any(|x| rgba[(y * w + x) * 4 + 3] > 150)));
                    }
                }
                for (width, height) in [(280., 570.), (1000., 800.)] {
                    let (rgba, w, h) = card(width, height).unwrap();
                    assert!(w as f32 <= width * scale + 1.);
                    assert!((h as f32) < height * scale);
                    let top = if width > 600. {
                        (32. * scale) as usize
                    } else {
                        0
                    };
                    let pitch = (h as usize - top) / rows.len();
                    for i in 0..rows.len() {
                        let y = top + i * pitch;
                        let stride = w as usize * 4;
                        let pixels = &rgba[(y + 3) * stride..(y + pitch - 3) * stride];
                        assert!(pixels.chunks_exact(4).any(|p| p[3] > 150));
                    }
                }
            }
        }
    }

    #[test]
    fn meeting_steps_share_painted_buttons_at_each_output_scale() {
        use super::super::{BUTTON_START, SystemUiOverlay, rasterize};
        use crate::backend::api::{CalculatorVisual, MeetingAction};
        use panel::{FooterKind, Hit, HitGeometry};

        let rows = ["Tokyo", "London", "Beijing"].map(|city| ClockAnswer {
            city: city.into(),
            time: NaiveDate::from_ymd_opt(2026, 12, 31)
                .unwrap()
                .and_hms_opt(21, 45, 0)
                .unwrap(),
            offset: FixedOffset::east_opt(0).unwrap(),
            time_zone: None,
        });
        let mut overlay = SystemUiOverlay {
            calculator_visual: Some(CalculatorVisual::Meeting(rows.into())),
            title: "Meeting planner".into(),
            query: Some("time: Tokyo,London,Beijing".into()),
            items: vec!["meeting".into()],
            selected: Some(0),
            ..Default::default()
        };
        for (width, scale) in [(400., 1.), (640., 1.5), (1280., 2.)] {
            let sections: Vec<_> = rasterize(
                &overlay,
                [0., 0., width, 570.],
                scale,
                None,
                |_| false,
                &mut Default::default(),
            )
            .collect();
            let dims = |i: usize| (sections[i].1 as f32 / scale, sections[i].2 as f32 / scale);
            let labels = std::array::from_fn(|i| dims(BUTTON_START + i));
            let footer = FooterKind::for_overlay(&overlay);
            assert_eq!(footer, FooterKind::Meeting);
            let sizes = panel::SectionSizes {
                title: dims(0),
                query: dims(1),
                items: dims(2),
                hint: footer.size(labels).unwrap(),
                row_icons: 0.,
            };
            let (w, h) = panel::target_size(&sizes, width, 0.);
            let card = [8., 12., w, h];
            let layout = panel::contents(card, &sizes, 1, Some(0), None);
            let buttons = footer.layout(card, &layout, labels).unwrap();
            let hits = HitGeometry::new(card, &layout, 1).with_footer_buttons(Some(buttons));
            for ([x, y, w, h], action) in buttons.rects.into_iter().zip(MeetingAction::ALL) {
                assert_eq!(
                    hits.hit_test((x + w / 2.).into(), (y + h / 2.).into()),
                    Hit::Meeting(action)
                );
                assert_eq!(
                    hits.hit_test((x + w).into(), (y + h / 2.).into()),
                    Hit::Panel
                );
            }
        }
        overlay.locked = true;
        assert_eq!(FooterKind::for_overlay(&overlay), FooterKind::None);
    }

    #[test]
    fn clock_hands_follow_copied_minutes_on_fractional_scale() {
        for scale in [1., 1.25, 1.5, 2.] {
            for theme in [ui_theme::UiTheme::Glass, ui_theme::UiTheme::GlassDark] {
                let answer = ClockAnswer {
                    city: "London".into(),
                    time: NaiveDate::from_ymd_opt(2026, 7, 14)
                        .unwrap()
                        .and_hms_opt(9, 30, 0)
                        .unwrap(),
                    offset: FixedOffset::east_opt(3600).unwrap(),
                    time_zone: None,
                };
                let (pixels, w, h) =
                    dial(&answer, 144., scale, theme.palette().panel_title_ink).unwrap();
                assert_eq!(w, h);
                assert_eq!(pixels[3], 0);
                let alpha = |x: f32, y: f32| {
                    let i = ((y * scale) as u32 * w + (x * scale) as u32) as usize;
                    pixels[4 * i + 3]
                };
                // 09:30 points down and halfway between nine and ten.
                assert!(alpha(72., 110.) > alpha(72., 34.));
                assert!(alpha(49., 66.) > alpha(49., 72.));
            }
        }
    }
}
