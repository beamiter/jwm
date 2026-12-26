//! The sky is an hour scale, independent of the image's sampling schedule.
//! Keep it in the shared footer sheet so scrolling never moves its targets.
use super::{Bitmap, font, surface::Surface, ui_theme};
use crate::backend::api::{TimelineAction, WallpaperTimeline};

fn sky(hour: f32) -> [u8; 3] {
    const STOPS: [(f32, [u8; 3]); 11] = [
        (0., [30, 44, 105]),
        (4., [68, 81, 169]),
        (5.7, [199, 123, 180]),
        (7., [255, 181, 121]),
        (9., [94, 183, 232]),
        (12., [50, 144, 234]),
        (16., [99, 179, 225]),
        (18., [255, 173, 94]),
        (19.5, [222, 101, 142]),
        (21., [102, 74, 165]),
        (24., [30, 44, 105]),
    ];
    for pair in STOPS.windows(2) {
        let [(a, start), (b, end)] = [pair[0], pair[1]];
        if hour <= b {
            let t = (hour - a) / (b - a);
            return std::array::from_fn(|i| {
                (start[i] as f32 * (1. - t) + end[i] as f32 * t).round() as u8
            });
        }
    }
    STOPS[0].1
}

fn paint_track(sheet: &mut Surface<'_>, strip: WallpaperTimeline) {
    let [_, top, w, h] = strip.track();
    let scale = sheet.scale;
    let marker = (f32::from(strip.minute / 60) + 0.5) * w / 24.;
    let (pixels, width, height) = &mut sheet.image;
    for col in 0..*width {
        let x = (col as f32 + 0.5) / scale;
        let hour = x * 24. / w;
        let base = sky(hour);
        let tick = (hour.fract() - 0.5).abs() * w / 24.;
        for line in
            ((top - 4.) * scale) as u32..(((top + h + 4.) * scale).ceil() as u32).min(*height)
        {
            let y = (line as f32 + 0.5) / scale - top;
            let edge = (x - w * 0.5).abs() - (w - h) * 0.5;
            let dist = edge.max(0.).hypot(y - h * 0.5) - h * 0.5;
            let a = (0.5 - dist * scale).clamp(0., 1.);
            let at = ((line * *width + col) * 4) as usize;
            let pixel = &mut pixels[at..at + 4];
            let blend = if tick < 0.7 && y > h - if hour as u32 % 6 == 0 { 9. } else { 5. } {
                0.72
            } else {
                (y / h) * 0.21
            };
            for i in 0..3 {
                pixel[i] = (base[i] as f32 * (1. - blend) + 255. * blend) as u8;
            }
            pixel[3] = (a * 255.) as u8;
            // A light handle and dark outline stay visible over every stop.
            let dy = (y - h * 0.5).abs() - (h * 0.5 - 2.);
            let d = (x - marker).hypot(dy.max(0.));
            let outer = ((5. - d) * scale + 0.5).clamp(0., 1.);
            if outer > 0. {
                let white = ((3.5 - d) * scale + 0.5).clamp(0., 1.);
                for channel in &mut pixel[..3] {
                    *channel =
                        (*channel as f32 * (1. - outer) + (26. + 229. * white) * outer) as u8;
                }
                pixel[3] = pixel[3].max((255. * outer) as u8);
            }
        }
    }
}

pub(super) fn raster(strip: WallpaperTimeline, description: &str, scale: f32) -> Option<Bitmap> {
    let mut sheet = Surface::new(strip.width, strip.height(), description, scale)?;
    let ui = ui_theme::palette();
    let px = strip.px;
    let time = format!("{:02}:{:02}", strip.minute / 60, strip.minute % 60);
    let [right, ..] = strip.button(TimelineAction::Live);
    let center = strip.header() * 0.5;
    let fits = |text: &str, size, width: f32| {
        font::measure_ui_text_width(text, description, size) as f32 <= width
    };
    let clock = sheet.label(&time, px * 1.16, right - 6., ui.panel_title_ink);
    let left = clock.1 as f32 / scale + 10.;
    sheet.put(clock, 0., center);
    let hints = if strip.pinned {
        [
            "Preview · ← → hour · Enter apply",
            "Preview · ← → hour",
            "Preview",
        ]
    } else {
        ["← → preview · Enter apply", "← → preview", "← →"]
    };
    if let Some(text) = hints
        .into_iter()
        .find(|s| fits(s, px * 0.92, right - left - 10.))
    {
        sheet.put(
            sheet.label(text, px * 0.92, right - left - 6., ui.hint_ink),
            left,
            center,
        );
    }
    let duration =
        crate::backend::compositor_common::dynamic_wallpaper::day_label(strip.day_minutes);
    let keyed = format!("F6 · {duration}");
    for action in [TimelineAction::Live, TimelineAction::Speed] {
        let [x, _, width, _] = strip.button(action);
        let label = match action {
            TimelineAction::Live => "Live",
            _ if strip.speed_shortcut && fits(&keyed, px * 0.9, width - 12.) => &keyed,
            _ => &duration,
        };
        let image = sheet.label(label, px * 0.9, width - 8., ui.item_ink);
        sheet.centered(image, x + width * 0.5, center);
    }
    paint_track(&mut sheet, strip);
    let label_px = (px * 0.82).max(12.);
    let y = strip.height() - px * 0.5 - 2.;
    for hour in [0, 6, 12, 18, 23] {
        let label = if strip.width > px * 23. {
            format!("{hour:02}:00")
        } else {
            format!("{hour:02}")
        };
        let image = sheet.label(&label, label_px, strip.width / 6., ui.hint_ink);
        let half = image.1 as f32 / scale * 0.5;
        let x = ((hour as f32 + 0.5) * strip.width / 24.).clamp(half, strip.width - half);
        sheet.centered(image, x, y);
    }
    Some(sheet.image)
}
