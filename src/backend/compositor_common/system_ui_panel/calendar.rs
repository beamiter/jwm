//! The month card is a single bounded text plane. The same logical cells
//! position its labels, native control backgrounds and release targets.
use super::{
    Control, ControlStyle, ListBands, Rect, WIDTH_STEP, contains, max_content_width, ui_theme,
};
use crate::backend::api::{SystemUiButton, SystemUiButtonState};
use chrono::{Datelike, Days, NaiveDate};
use xbar_core::components::Interaction;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalendarAction {
    Month(i32),
    Year(i32),
    Clock,
    Today,
    Select(NaiveDate),
    Copy(NaiveDate),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CalendarGrid {
    pub(crate) selected: NaiveDate,
    pub(crate) today: NaiveDate,
    pub(crate) copied: Option<bool>,
    pub(crate) width: f32,
    pub(crate) pitch: f32,
    pub(crate) px: f32,
}

impl CalendarGrid {
    pub(crate) fn new(
        viewport: [f32; 2],
        size: f32,
        today: NaiveDate,
        selected: NaiveDate,
        copied: Option<bool>,
    ) -> Option<Self> {
        if !viewport
            .iter()
            .chain([&size])
            .all(|n| n.is_finite() && *n > 0.)
        {
            return None;
        }
        let available = ListBands {
            title: false,
            query: false,
            preview_actions: false,
            hint: true,
        }
        .available_height(viewport[1], size, ui_theme::palette());
        let ideal = ((size * 27.).clamp(400., 680.) / WIDTH_STEP).ceil() * WIDTH_STEP;
        let width = ideal.min(max_content_width(viewport[0]) as f32);
        // Keep the same six weeks in every month. Neither the card nor its
        // controls jump when the first weekday changes.
        let pitch = ((available - 4.) / 10.)
            .floor()
            .min((size * 2.55).ceil().max(40.));
        let px = size.min(pitch * 0.52).min(width / 18.);
        (width >= 238. && pitch >= 26. && px >= 12.).then_some(Self {
            selected,
            today,
            copied,
            width,
            pitch,
            px,
        })
    }

    pub(crate) fn height(self) -> f32 {
        self.pitch * 10.
    }
    pub(crate) fn weekdays_y(self) -> f32 {
        self.pitch * 1.5
    }
    pub(crate) fn footer_y(self) -> f32 {
        self.pitch * 8.5
    }

    fn nav_width(self) -> f32 {
        self.pitch.min(self.width * 0.115)
    }
    pub(crate) fn heading_width(self) -> f32 {
        self.width - 4. * self.nav_width() - 18.
    }
    pub(crate) fn copy_width(self) -> f32 {
        (self.px * 7.).min(self.width * 0.37)
    }

    fn date(self, slot: u32) -> Option<NaiveDate> {
        let first = self.selected.with_day(1)?;
        let offset = first.weekday().num_days_from_monday();
        if slot < offset {
            first.checked_sub_days(Days::new((offset - slot).into()))
        } else {
            first.checked_add_days(Days::new((slot - offset).into()))
        }
    }

    pub(crate) fn buttons(self) -> impl Iterator<Item = (CalendarAction, Rect)> {
        use CalendarAction::*;
        let w = self.width;
        let h = self.pitch;
        let step = w / 7.;
        let n = self.nav_width();
        let controls = [
            (Clock, [0., 0., self.heading_width(), h * 1.4]),
            (Month(-1), [w - 4. * n - 10., 0., n, h]),
            (Today, [w - 3. * n - 5., 0., 2. * n, h]),
            (Month(1), [w - n, 0., n, h]),
            (Year(-1), [0., self.weekdays_y(), step * 3., h * 0.86]),
            (Year(1), [step * 4., self.weekdays_y(), step * 3., h * 0.86]),
            (
                Copy(self.selected),
                [
                    w - self.copy_width(),
                    self.footer_y() + 0.3 * h,
                    self.copy_width(),
                    h,
                ],
            ),
        ];
        controls.into_iter().chain((0..42).filter_map(move |slot| {
            let date = self.date(slot)?;
            Some((
                Select(date),
                [
                    (slot % 7) as f32 * step,
                    (2.4 + (slot / 7) as f32) * h,
                    step,
                    h,
                ],
            ))
        }))
    }

    pub(super) fn hit(self, x: f32, y: f32) -> Option<CalendarAction> {
        self.buttons()
            .find_map(|(action, rect)| contains(rect, x, y).then_some(action))
    }

    pub(crate) fn controls(
        self,
        origin: [f32; 2],
        style: &ControlStyle<'_>,
        state: SystemUiButtonState,
    ) -> impl Iterator<Item = Control> {
        use CalendarAction::*;
        let [x, y] = origin;
        let divider = Control {
            rect: [x, y + self.footer_y(), self.width, 1.],
            radius: 0.,
            fill: ui_theme::UiPalette::ink(style.ui.hint_ink, style.opacity * 0.24),
            stroke: None,
        };
        std::iter::once(divider).chain(self.buttons().filter_map(move |(action, mut rect)| {
            let interaction = state.interaction(SystemUiButton::Calendar(action));
            if action == Clock {
                return None;
            }
            rect[0] += x;
            rect[1] += y;
            match action {
                Select(date) => {
                    let selected = date == self.selected;
                    let today = date == self.today;
                    if !selected && !today && interaction == Interaction::Rest {
                        return None;
                    }
                    let side = rect[2].min(rect[3]) - 4.;
                    rect[0] += (rect[2] - side) * 0.5;
                    rect[1] += (rect[3] - side) * 0.5;
                    rect[2] = side;
                    rect[3] = side;
                    let mut c = style.choice_button(rect, selected, interaction);
                    c.radius = side * 0.5;
                    if today {
                        c.stroke = Some(ui_theme::UiPalette::faded(style.accent, style.opacity));
                    }
                    Some(c)
                }
                Year(_) if interaction == Interaction::Rest => None,
                _ => Some(style.choice_button(rect, matches!(action, Copy(_)), interaction)),
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_six_weeks_reuse_painted_centres_across_months_and_widths() {
        let today = NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();
        for viewport in [[1280., 800.], [360., 540.], [740., 650.]] {
            for month in 1..=12 {
                let selected = NaiveDate::from_ymd_opt(2024, month, 1).unwrap();
                let grid = CalendarGrid::new(viewport, 18., today, selected, None).unwrap();
                let mut dates = Vec::new();
                for (action, [x, y, w, h]) in grid.buttons() {
                    assert!(
                        x >= 0. && y >= 0. && x + w <= grid.width + 0.01 && y + h <= grid.height()
                    );
                    assert_eq!(grid.hit(x + w / 2., y + h / 2.), Some(action));
                    if let CalendarAction::Select(day) = action {
                        dates.push(day);
                    }
                }
                assert_eq!(dates.len(), 42);
                assert_eq!(dates[0].weekday(), chrono::Weekday::Mon);
                assert!(
                    dates
                        .windows(2)
                        .all(|days| days[0].succ_opt() == Some(days[1]))
                );
                assert_eq!(
                    dates.iter().filter(|day| day.month() == month).count(),
                    [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31][month as usize - 1]
                );
                assert_eq!(grid.hit(f32::NAN, 0.), None);
            }
        }
    }

    #[test]
    fn calendar_never_offers_dates_outside_the_representable_range() {
        for date in [NaiveDate::MIN, NaiveDate::MAX] {
            let grid = CalendarGrid::new([800., 600.], 18., date, date, None).unwrap();
            assert!(
                grid.buttons()
                    .any(|(action, _)| action == CalendarAction::Select(date))
            );
            assert!(CalendarGrid::new([200., 240.], 18., date, date, None).is_none());
        }
    }
}
