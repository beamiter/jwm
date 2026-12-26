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
    let heading = surface.label(&title, px * 1.34, grid.heading_width(), ui.panel_title_ink);
    surface.put(heading, 0., pitch * 0.37);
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
    for (i, day) in ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"]
        .iter()
        .enumerate()
    {
        let label = surface.label(day, small, grid.width / 7., secondary);
        surface.centered(
            label,
            grid.width * (i as f32 + 0.5) / 7.,
            grid.weekdays_y() + pitch * 0.43,
        );
    }
    for (action, [x, y, w, h]) in grid.buttons() {
        let mark = match action {
            Month(step) => icons::raster(if step < 0 { '‹' } else { '›' }, primary, scale),
            Today => surface.label("Today", small, w - 4., primary),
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
        let summary = if fits(&full, small, w) { full } else { total };
        let mut label = range_label(start, end, false);
        if !fits(&label, px, w) {
            label = range_label(start, end, true);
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
