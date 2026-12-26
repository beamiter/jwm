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

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, NaiveDate};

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
