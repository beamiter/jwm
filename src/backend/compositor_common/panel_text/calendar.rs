//! Calendar glyphs are centred in their actual cells even in proportional
//! fonts. Keep accent, selection and hover out of the raster cache.
use super::{
    Bitmap,
    hub::icons,
    panel::calendar::{CalendarAction, CalendarGrid},
    surface::Surface,
    ui_theme,
};
use chrono::Datelike;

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
                let ink = if date.month() == grid.selected.month() {
                    primary
                } else {
                    let mut ink = secondary;
                    ink[3] = (ink[3] as f32 * 0.64).round() as u8;
                    ink
                };
                surface.label(&date.day().to_string(), px, w - 2., ink)
            }
            Copy(_) => surface.label(
                match grid.copied {
                    None => "Copy date",
                    Some(true) => "Copied",
                    Some(false) => "Retry copy",
                },
                small,
                w - 4.,
                primary,
            ),
            _ => continue,
        };
        surface.centered(mark, x + w / 2., y + h / 2.);
    }
    let diff = (grid.selected - grid.today).num_days();
    let relative = match diff {
        0 => "Today".into(),
        1 => "Tomorrow".into(),
        -1 => "Yesterday".into(),
        n if n > 0 => format!("In {n} days"),
        n => format!("{} days ago", -n),
    };
    let w = grid.width - grid.copy_width() - 8.;
    let date = grid
        .selected
        .format(if w < 12. * px { "%F" } else { "%A, %B %-d" })
        .to_string();
    let summary = format!("{relative}  ·  Week {}", grid.selected.iso_week().week());
    let label = surface.label(&date, px, w, primary);
    surface.put(label, 0., grid.footer_y() + pitch * 0.52);
    let label = surface.label(&summary, small, w, secondary);
    surface.put(label, 0., grid.footer_y() + pitch * 1.13);
    surface.image
}
