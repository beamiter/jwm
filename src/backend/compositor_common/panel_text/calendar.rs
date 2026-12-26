//! Calendar glyphs are centred in their actual cells even in proportional
//! fonts. Keep accent, selection and hover out of the raster cache.
use super::{
    Bitmap, font,
    hub::icons,
    panel::calendar::{CalendarAction, CalendarGrid},
    surface::Surface,
    ui_theme,
};
use chrono::{Datelike, NaiveDate};

fn weekdays(start: NaiveDate, days: i64) -> i64 {
    let offset = i64::from(start.weekday().num_days_from_monday());
    days / 7 * 5 + (0..days % 7).filter(|day| (day + offset) % 7 < 5).count() as i64
}

fn count(n: i64, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

fn range_label(start: NaiveDate, end: NaiveDate, compact: bool) -> String {
    if start.year() != end.year() {
        if compact {
            format!(
                "{} – {}",
                start.format("%b %-d ’%y"),
                end.format("%b %-d ’%y")
            )
        } else {
            format!(
                "{} – {}",
                start.format("%b %-d, %Y"),
                end.format("%b %-d, %Y")
            )
        }
    } else if start.month() == end.month() {
        format!(
            "{} – {}",
            start.format("%b %-d"),
            end.format(if compact { "%-d" } else { "%-d, %Y" })
        )
    } else {
        format!(
            "{} – {}",
            start.format("%b %-d"),
            end.format(if compact { "%b %-d" } else { "%b %-d, %Y" })
        )
    }
}

pub(super) fn raster(grid: CalendarGrid, clock: &str, desc: &str, scale: f32) -> Bitmap {
    use CalendarAction::*;
    let Some(mut surface) = Surface::new(grid.width, grid.height(), desc, scale) else {
        return Bitmap::default();
    };
    if let Some(year) = grid.year {
        return year_raster(grid, year, surface);
    }
    let ui = ui_theme::palette();
    let primary = ui.item_ink;
    let secondary = ui.hint_ink;
    let px = grid.px;
    let small = (px * 0.86).round().max(12.);
    let pitch = grid.pitch;
    let fits =
        |text: &str, px: f32, w: f32| font::measure_ui_text_width(text, desc, px) as f32 + 2. <= w;
    let compact = grid.heading_width() < px * 11.;
    let title = grid
        .selected
        .format(if compact { "%b %Y" } else { "%B %Y" })
        .to_string();
    let heading = surface.label(
        &title,
        px * 1.34,
        grid.heading_width() - 26.,
        ui.panel_title_ink,
    );
    let icon_x = heading.1 as f32 / scale + 4.;
    surface.put(heading, 0., pitch * 0.37);
    surface.put(icons::raster('A', secondary, scale), icon_x, pitch * 0.37);
    let time = clock
        .rsplit_once('•')
        .map_or(clock, |(_, time)| time.trim());
    let now = format!(
        "{}  ·  {time}",
        grid.today
            .format(if compact { "%b %-d" } else { "%a, %b %-d" })
    );
    let label = surface.label(&now, small, grid.heading_width(), secondary);
    surface.put(label, 0., pitch * 1.03);
    let step = grid.column_width();
    let week = if fits("Week", small, step - 3.) {
        "Week"
    } else {
        "Wk"
    };
    for (i, day) in [week, "Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"]
        .iter()
        .enumerate()
    {
        let label = surface.label(day, small, step, secondary);
        surface.centered(
            label,
            step * (i as f32 + 0.5),
            grid.weekdays_y() + pitch * 0.43,
        );
    }
    for (action, [x, y, w, h]) in grid.buttons() {
        let mark = match action {
            Month(step) => icons::raster(if step < 0 { '‹' } else { '›' }, primary, scale),
            Today => surface.label("Today", small, w - 4., primary),
            SelectWeek { monday, .. } => surface.label(
                &format!("{:02}", monday.iso_week().week()),
                small,
                w - 4.,
                primary,
            ),
            Select(date) => {
                let ink = if date.month() == grid.selected.month() || grid.in_range(date) {
                    primary
                } else {
                    let mut ink = secondary;
                    ink[3] = (ink[3] as f32 * 0.64).round() as u8;
                    ink
                };
                surface.label(&date.day().to_string(), px, w - 2., ink)
            }
            ToggleRange { anchor, .. } => surface.label(
                if anchor.is_some() { "Clear" } else { "Range" },
                small,
                w - 4.,
                primary,
            ),
            Copy(_) | CopyRange { .. } => {
                let label = match grid.copied {
                    None if grid.anchor.is_some() => "Copy range",
                    None => "Copy date",
                    Some(true) => "Copied",
                    Some(false) => "Retry",
                };
                let label = if grid.copied.is_none() && !fits(label, small, w - 6.) {
                    "Copy"
                } else {
                    label
                };
                surface.label(label, small, w - 4., primary)
            }
            _ => continue,
        };
        surface.centered(mark, x + w / 2., y + h / 2.);
    }
    let w = grid.summary_width();
    let (date, summary, date_px) = if let Some(anchor) = grid.anchor {
        let (start, end) = (anchor.min(grid.selected), anchor.max(grid.selected));
        let days = (end - start).num_days() + 1;
        let total = count(days, "day");
        let full = format!("{total}  ·  {}", count(weekdays(start, days), "weekday"));
        let whole_week = days == 7 && start.weekday() == chrono::Weekday::Mon;
        let summary = if whole_week {
            // The ISO week year can differ from either endpoint's year.
            let week = start.format("%G-W%V");
            let long = format!("{week}  ·  {full}");
            let short = format!("{week}  ·  {total}");
            if fits(&long, small, w) {
                long
            } else if fits(&short, small, w) {
                short
            } else {
                week.to_string()
            }
        } else if fits(&full, small, w) {
            full
        } else {
            total
        };
        let mut label = range_label(start, end, false);
        if !fits(&label, px, w) {
            label = range_label(start, end, true);
        }
        if whole_week && start.year() != end.year() && !fits(&label, small, w) {
            // A single week can only cross one year boundary. Keep both
            // dates legible even with a wide monospace font.
            label = format!("{} – {}", start.format("%b %-d"), end.format("%b %-d ’%y"));
        }
        let date_px = if fits(&label, px, w) { px } else { small };
        (label, summary, date_px)
    } else {
        let diff = (grid.selected - grid.today).num_days();
        let relative = match diff {
            0 => "Today".into(),
            1 => "Tomorrow".into(),
            -1 => "Yesterday".into(),
            n if n > 0 => format!("In {n} days"),
            n => format!("{} days ago", -n),
        };
        let date = grid
            .selected
            .format(if w < 12. * px { "%F" } else { "%A, %B %-d" })
            .to_string();
        let full = format!("{relative}  ·  Week {}", grid.selected.iso_week().week());
        let summary = if fits(&full, small, w) {
            full
        } else {
            relative
        };
        (date, summary, px)
    };
    let label = surface.label(&date, date_px, w, primary);
    surface.put(label, 0., grid.footer_y() + pitch * 0.52);
    let label = surface.label(&summary, small, w, secondary);
    surface.put(label, 0., grid.footer_y() + pitch * 1.13);
    surface.image
}

/// Reuse day glyphs across months. The actual dates share cell geometry
/// with hit testing, including the short first and final weeks.
fn year_raster(
    grid: CalendarGrid,
    year: super::panel::calendar::YearGrid,
    mut surface: Surface<'_>,
) -> Bitmap {
    use CalendarAction::*;
    let ui = ui_theme::palette();
    let ink = ui.item_ink;
    let muted = ui.hint_ink;
    let accent = ui
        .semantic_tokens()
        .accent
        .map(|channel| (channel * 255.).round() as u8);
    let nav = year.nav();
    let [x, _, width, _] = nav[0].1;
    let start = x + width + 10.;
    let limit = nav[1].1[0] - start - 5.;
    let center = year.header * 0.5;
    let px = grid.px.clamp(13., 22.);
    let label = surface.label(
        &grid.selected.year().to_string(),
        (px * 1.45).min(year.header * 0.75),
        limit,
        ui.panel_title_ink,
    );
    let end = start + label.1 as f32 / surface.scale + 18.;
    surface.put(label, start, center);
    let room = nav[1].1[0] - end - 12.;
    if room > 158. {
        let caption = if let Some(anchor) = grid.anchor {
            let (a, b) = (anchor.min(grid.selected), anchor.max(grid.selected));
            format!(
                "{}   ·   {}",
                range_label(a, b, room < 330.),
                count((b - a).num_days() + 1, "day")
            )
        } else {
            grid.selected.format("%A, %B %-d").to_string()
        };
        surface.put(
            surface.label(&caption, (px * 0.87).round(), room, muted),
            end,
            center,
        );
    }
    for (action, [x, y, w, h]) in nav {
        let label = match action {
            Year(delta) => icons::raster(if delta < 0 { '‹' } else { '›' }, ink, surface.scale),
            Back => surface.label("Back", (px * 0.86).max(14.), w - 3., ink),
            _ => surface.label("Today", (px * 0.86).max(14.), w - 3., ink),
        };
        surface.centered(label, x + w * 0.5, y + h * 0.5);
    }
    let [dx, dy] = year.day_size;
    let day_px = (dy * 0.85).min(dx * 0.65).clamp(13., 18.).floor();
    let digits = if year.numbers {
        (1..=31)
            .map(|day| surface.label(&day.to_string(), day_px, dx - 1., ink))
            .collect::<Vec<_>>()
    } else {
        vec![]
    };
    let weekdays = if year.numbers {
        ["M", "T", "W", "T", "F", "S", "S"]
            .map(|day| surface.label(day, (day_px - 2.).max(11.), dx - 1., muted))
            .to_vec()
    } else {
        vec![]
    };
    for (first, tile) in year.months(grid.selected.year()) {
        let [x, y, w, h] = tile;
        let short = w < 158.;
        let name = first.format(if short { "%b" } else { "%B" }).to_string();
        let title_px = (year.title_height * 0.62).clamp(14., 20.);
        let mark = surface.label(&name, title_px, w - 8., ui.panel_title_ink);
        let cy = y + year.title_height / 2. + 1.;
        let marked = first.month() == grid.selected.month();
        if short {
            surface.centered(mark, x + w * 0.5, cy);
        } else {
            surface.put(mark, x + (w - 7. * dx) * 0.5 + 4., cy);
            let number = surface.label(
                &format!("{:02}", first.month()),
                (title_px * 0.76).max(12.),
                36.,
                muted,
            );
            let left = x + w - (w - 7. * dx) * 0.5 - number.1 as f32 / surface.scale - 4.;
            surface.put(number, left, cy);
        }
        if year.numbers {
            for (i, glyph) in weekdays.iter().enumerate() {
                let [x, y, ..] = year.cell(tile, i as u32);
                surface.centered(glyph.clone(), x + dx / 2., y - dy / 2.);
            }
        }
        if dy < 4. {
            let days = year.days(first, tile).count();
            let label = surface.label(&format!("{days} days"), 12., w - 6., muted);
            surface.centered(label, x + w / 2., y + (h + year.title_height) * 0.5);
            continue;
        }
        for (date, [x, y, ..]) in year.days(first, tile) {
            let (cx, cy) = (x + dx * 0.5, y + dy * 0.5);
            if year.numbers {
                surface.centered(digits[date.day0() as usize].clone(), cx, cy);
            } else {
                let endpoint = date == grid.selected || Some(date) == grid.anchor;
                let highlighted = grid.in_range(date) || date == grid.today || endpoint;
                let size = dx.min(dy);
                let d = if endpoint {
                    size * 0.93
                } else if highlighted {
                    size * 0.77
                } else {
                    (size * 0.48).max(2.)
                };
                let alpha = if highlighted {
                    255
                } else if marked {
                    178
                } else {
                    117
                };
                let mut color = if highlighted { accent } else { ink };
                color[3] = alpha;
                surface.dot([cx, cy], d, color);
            }
        }
    }
    surface.image
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_ranges_count_inclusive_weekdays_around_leap_day_and_weekends() {
        let start = NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();
        assert_eq!(weekdays(start, 1), 1);
        assert_eq!(weekdays(start, 4), 2);
        assert_eq!(weekdays(start, 12), 8);
        assert_eq!(weekdays(start, 700_000), 500_000);
        assert_eq!(count(0, "weekday"), "0 weekdays");
        assert_eq!(count(1, "day"), "1 day");
        let next = NaiveDate::from_ymd_opt(2025, 1, 2).unwrap();
        assert_eq!(
            range_label(start, next, false),
            "Feb 29, 2024 – Jan 2, 2025"
        );
    }
}
