//! Paint a text specimen on the exact pair of measured sRGB colors.
//! The ratio and color codes stay on theme ink even for a 1:1 pair.
use super::{Bitmap, font, panel, surface::Surface, ui_theme};
use crate::backend::api::ContrastAnswer;

fn specimen(sheet: &mut Surface<'_>, answer: ContrastAnswer, [x, y, w, h]: panel::Rect, size: f32) {
    sheet.rounded_label(
        [x, y, w, h],
        (size * 0.75).min(h * 0.25),
        answer.background,
        [255, 255],
    );
    for (text, px, center) in [
        ("Aa", (size * 4.0).min(h * 0.57), 0.38),
        ("The quick brown fox", size, 0.8),
    ] {
        let sample = sheet.label(text, px, w - size, answer.foreground);
        let left = x + (w - sample.1 as f32 / sheet.scale) * 0.5;
        sheet.over(sample, left, y + center * h);
    }
}

/// Keep the compact row's actual font metrics and one hit target. If the
/// summary would be truncated, surrender the sample to the text fallback.
pub(super) fn compact(
    answer: ContrastAnswer,
    summary: &str,
    desc: &str,
    size: f32,
    scale: f32,
    width: u32,
    pitch: f32,
) -> Option<Bitmap> {
    let text = font::render_ui_rows(
        summary,
        desc,
        size,
        scale,
        ui_theme::palette().item_ink,
        pitch,
    );
    let w = (size * 1.9).ceil();
    let h = text.2 as f32 / scale;
    let left = w + 8.;
    let needed = left + text.1 as f32 / scale;
    if needed.ceil() > width as f32 || h < size {
        return None;
    }
    let mut sheet = Surface::new(needed.ceil(), h, desc, scale)?;
    let sample = sheet.label("Aa", size, w, answer.foreground);
    let x = (w - sample.1 as f32 / scale) * 0.5;
    let inset = 7_f32.min((h - size).max(0.) * 0.5);
    sheet.rounded_label(
        [0., inset, w, h - 2. * inset],
        size * 0.27,
        answer.background,
        [255, 255],
    );
    sheet.over(sample, x, h * 0.5);
    sheet.put(text, left, h * 0.5);
    Some(sheet.image)
}

pub(super) fn raster(
    answer: ContrastAnswer,
    result: &str,
    panes: panel::PickerPanes,
    desc: &str,
    size: f32,
    scale: f32,
    ui: &ui_theme::UiPalette,
) -> Option<Bitmap> {
    let w = panes.list_width(0) as f32;
    let h = panes.min_height;
    let mut sheet = Surface::new(w, h, desc, scale)?;
    let pad = size * 0.65;
    specimen(&mut sheet, answer, [pad, pad, w - 2. * pad, h * 0.62], size);
    let room = w * 0.5 - 2. * pad;
    let large = size * 2.2;
    let measured = font::measure_ui_text_width(result, desc, large) as f32;
    let px = large.min((large * (room - 2.) / measured.max(1.)).floor());
    let value = sheet.label(result, px, room, ui.panel_title_ink);
    sheet.put(value, pad, h * 0.83);
    let (label, text) = match answer.suggested_from {
        Some(original) => ("From", original),
        None => ("Text", answer.foreground),
    };
    for (label, ink, center) in [(label, text, 0.764), ("Base", answer.background, 0.896)] {
        let [r, g, b, _] = ink;
        let hex = format!("{label}  #{r:02X}{g:02X}{b:02X}");
        let d = (size * 0.9).round();
        let cx = w * 0.51;
        let cy = h * center;
        let left = cx + d + 8.;
        let code = sheet.label(&hex, size * 0.88, w - left - pad, ui.item_ink);
        sheet.rounded_label([cx, cy - d / 2., d, d], d * 0.5, ink, [255, 255]);
        sheet.put(code, left, cy);
    }
    Some(sheet.image)
}

/// The four criteria share aligned columns. Keep the result in text,
/// independent of the tone of the chip or the user's chosen palette.
pub(super) fn checks(
    answer: ContrastAnswer,
    width: f32,
    desc: &str,
    size: f32,
    scale: f32,
    ui: &ui_theme::UiPalette,
) -> Option<Bitmap> {
    let pitch = (size * 1.9).round().max(28.);
    let mut sheet = Surface::new(width, 4. * pitch, desc, scale)?;
    let h = (size * 1.38).round();
    let w = (size * 3.75).round();
    let x = width - w;
    let label_w = x - 4.5 * size;
    if label_w < 5. * size {
        return None;
    }
    for (i, (criterion, limit, passed)) in answer.checks().into_iter().enumerate() {
        let y = (i as f32 + 0.5) * pitch;
        let name = sheet.label(criterion, size, label_w, ui.item_ink);
        let threshold = sheet.label(&format!("{limit}:1"), size, size * 3., ui.hint_ink);
        let right = x - size - threshold.1 as f32 / scale;
        sheet.put(name, 0., y);
        sheet.put(threshold, right, y);
        let (verdict, tone) = if passed {
            ("Pass", ui.meter_good())
        } else {
            ("Fail", ui.meter_bad())
        };
        let ink = tone.map(|v| (v * 255.).round() as u8);
        sheet.rounded_label(
            [x, y - h * 0.5, w, h],
            ui.chip_radius_for(h),
            ink,
            [45, 100],
        );
        let text = sheet.label(verdict, size * 0.89, w - 4., ui.panel_title_ink);
        let left = x + (w - text.1 as f32 / scale) * 0.5;
        sheet.over(text, left, y);
    }
    Some(sheet.image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contrast_sample_keeps_source_and_background_opaque_across_scales() {
        let sample = ContrastAnswer {
            foreground: [23, 37, 84, 255],
            background: [219, 234, 254, 255],
            ratio: 12.044,
            suggested_from: None,
        };
        for scale in [1., 1.25, 1.5, 2.] {
            let mut sheet = Surface::new(320., 140., "Sans 12", scale).unwrap();
            specimen(&mut sheet, sample, [10., 10., 300., 120.], 16.);
            assert_eq!(sheet.image.0[3], 0);
            let has_pixel = |ink: [u8; 4]| sheet.image.0.chunks_exact(4).any(|rgba| rgba == ink);
            assert!(has_pixel(sample.foreground));
            assert!(has_pixel(sample.background));
            let summary = "12.04:1 · AAA text";
            let compact_row = |width| compact(sample, summary, "Sans 12", 16., scale, width, 30.);
            assert!(compact_row(48).is_none());
            let row = compact_row(320).unwrap();
            assert!(row.0.chunks_exact(4).any(|rgba| rgba == sample.background));
            let ui = ui_theme::UiTheme::GlassDark.palette();
            let (_, w, h) = checks(sample, 265., "Sans 12", 16., scale, ui).unwrap();
            assert!(w as f32 <= 265. * scale + 1.);
            assert!(h as f32 <= 4. * 31. * scale);
        }
    }
}
