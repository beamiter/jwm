//! The month card is a single bounded text plane. The same logical cells
//! position its labels, native control backgrounds and release targets.
mod year;
pub(crate) use year::YearGrid;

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
    ShowYear(NaiveDate),
    VisitMonth(NaiveDate),
    PickDay(NaiveDate),
    Back,
    Today,
    Select(NaiveDate),
    // Keep the full selection on a held button. A keyboard edit between
    // press and release must never copy or clear a different interval.
    ToggleRange {
        selected: NaiveDate,
        anchor: Option<NaiveDate>,
    },
    Copy(NaiveDate),
    CopyRange {
        selected: NaiveDate,
        anchor: NaiveDate,
    },
}

impl CalendarAction {
    pub(crate) fn copy_selection(selected: NaiveDate, anchor: Option<NaiveDate>) -> Self {
        match anchor {
            Some(anchor) => Self::CopyRange { selected, anchor },
            None => Self::Copy(selected),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CalendarGrid {
    pub(crate) year: Option<YearGrid>,
    pub(crate) selected: NaiveDate,
    pub(crate) anchor: Option<NaiveDate>,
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
        anchor: Option<NaiveDate>,
        copied: Option<bool>,
    ) -> Option<Self> {
        if !viewport
            .iter()
            .chain([&size])
            .all(|n| n.is_finite() && *n > 0.)
        {
            return None;
        }
        let available = Self::available_height(viewport, size);
        let ideal = ((size * 27.).clamp(400., 680.) / WIDTH_STEP).ceil() * WIDTH_STEP;
        let width = ideal.min(max_content_width(viewport[0]) as f32);
        // Keep the same six weeks in every month. Neither the card nor its
        // controls jump when the first weekday changes.
        let pitch = ((available - 4.) / 10.)
            .floor()
            .min((size * 2.55).ceil().max(40.));
        let px = size.min(pitch * 0.52).min(width / 18.);
        (width >= 238. && pitch >= 26. && px >= 12.).then_some(Self {
            year: None,
            selected,
            anchor,
            today,
            copied,
            width,
            pitch,
            px,
        })
    }

    fn available_height(viewport: [f32; 2], size: f32) -> f32 {
        ListBands {
            title: false,
            query: false,
            preview_actions: false,
            hint: true,
        }
        .available_height(viewport[1], size, ui_theme::palette())
    }

    pub(crate) fn show_year(mut self, viewport: [f32; 2], size: f32, cursor: NaiveDate) -> Self {
        let width = ((size * 49.).clamp(920., 1240.) / WIDTH_STEP).ceil() * WIDTH_STEP;
        self.width = width.min(max_content_width(viewport[0]) as f32);
        self.selected = cursor;
        self.year = Some(YearGrid::fit(
            self.width,
            Self::available_height(viewport, size) - 4.,
            size,
        ));
        self
    }

    pub(crate) fn height(self) -> f32 {
        self.year.map_or(self.pitch * 10., |year| year.height)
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
    fn copy_width(self) -> f32 {
        (self.px * 6.0).min(self.width * 0.22)
    }

    fn range_width(self) -> f32 {
        (self.px * 4.6).min(self.width * 0.20)
    }

    pub(crate) fn summary_width(self) -> f32 {
        self.width - self.range_width() - self.copy_width() - 14.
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
            (
                ShowYear(self.selected),
                [0., 0., self.heading_width(), h * 0.75],
            ),
            (Clock, [0., h * 0.75, self.heading_width(), h * 0.65]),
            (Month(-1), [w - 4. * n - 10., 0., n, h]),
            (Today, [w - 3. * n - 5., 0., 2. * n, h]),
            (Month(1), [w - n, 0., n, h]),
            (Year(-1), [0., self.weekdays_y(), step * 3., h * 0.86]),
            (Year(1), [step * 4., self.weekdays_y(), step * 3., h * 0.86]),
            (
                ToggleRange {
                    selected: self.selected,
                    anchor: self.anchor,
                },
                [
                    self.summary_width() + 8.,
                    self.footer_y() + 0.3 * h,
                    self.range_width(),
                    h,
                ],
            ),
            (
                CalendarAction::copy_selection(self.selected, self.anchor),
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
        if let Some(year) = self.year {
            return year.hit(self.selected.year(), x, y);
        }
        self.buttons()
            .find_map(|(action, rect)| contains(rect, x, y).then_some(action))
    }

    pub(crate) fn in_range(self, date: NaiveDate) -> bool {
        self.anchor.is_some_and(|start| {
            (start.min(self.selected)..=start.max(self.selected)).contains(&date)
        })
    }

    /// One continuous tint behind each intersecting week. Signed day
    /// offsets let even a 100-year interval cost just six clipped spans.
    fn bands(self) -> impl Iterator<Item = Rect> {
        (0..6).filter_map(move |week| {
            let anchor = self.anchor?;
            if anchor == self.selected {
                return None;
            }
            let first = self.selected.with_day(1)?;
            let offset = i64::from(first.weekday().num_days_from_monday()) - week * 7;
            let start = (anchor.min(self.selected) - first).num_days() + offset;
            let end = (anchor.max(self.selected) - first).num_days() + offset;
            if start > 6 || end < 0 {
                return None;
            }
            let step = self.width / 7.;
            let height = (self.pitch.min(step) - 4.) * 0.80;
            let left = if start < 0 {
                2.
            } else {
                (start as f32 + 0.5) * step - height * 0.5
            };
            let right = if end > 6 {
                self.width - 2.
            } else {
                (end as f32 + 0.5) * step + height * 0.5
            };
            Some([
                left,
                (2.9 + week as f32) * self.pitch - height * 0.5,
                right - left,
                height,
            ])
        })
    }

    pub(crate) fn controls(
        self,
        origin: [f32; 2],
        style: &ControlStyle<'_>,
        state: SystemUiButtonState,
    ) -> Vec<Control> {
        if let Some(year) = self.year {
            return year.controls(self, origin, style, state);
        }
        use CalendarAction::*;
        let [x, y] = origin;
        let divider = Control {
            rect: [x, y + self.footer_y(), self.width, 1.],
            radius: 0.,
            fill: ui_theme::UiPalette::ink(style.ui.hint_ink, style.opacity * 0.24),
            stroke: None,
        };
        let bands = self.bands().map(move |[left, top, w, h]| Control {
            rect: [x + left, y + top, w, h],
            radius: h * 0.5,
            fill: ui_theme::UiPalette::faded(
                style.accent,
                style.opacity * style.ui.selection_alpha * 0.65,
            ),
            stroke: None,
        });
        std::iter::once(divider)
            .chain(bands)
            .chain(self.buttons().filter_map(move |(action, mut rect)| {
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
                        let anchor = Some(date) == self.anchor;
                        if !selected && !today && !anchor && interaction == Interaction::Rest {
                            return None;
                        }
                        let side = rect[2].min(rect[3]) - 4.;
                        rect[0] += (rect[2] - side) * 0.5;
                        rect[1] += (rect[3] - side) * 0.5;
                        rect[2] = side;
                        rect[3] = side;
                        let mut c = style.choice_button(rect, selected || anchor, interaction);
                        c.radius = side * 0.5;
                        if today || anchor {
                            c.stroke =
                                Some(ui_theme::UiPalette::faded(style.accent, style.opacity));
                        }
                        Some(c)
                    }
                    Year(_) | ShowYear(_) if interaction == Interaction::Rest => None,
                    _ => Some(style.choice_button(
                        rect,
                        matches!(action, Copy(_) | CopyRange { .. }),
                        interaction,
                    )),
                }
            }))
            .collect()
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
                let grid = CalendarGrid::new(viewport, 18., today, selected, None, None).unwrap();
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
    fn calendar_bands_cover_exactly_the_visible_selected_cells_in_both_directions() {
        let today = NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();
        for anchor in [
            NaiveDate::MIN,
            today.checked_sub_days(Days::new(12)).unwrap(),
            today.checked_add_days(Days::new(7)).unwrap(),
            NaiveDate::MAX,
        ] {
            let grid =
                CalendarGrid::new([360., 540.], 18., today, today, Some(anchor), None).unwrap();
            let bands: Vec<_> = grid.bands().collect();
            assert!((1..=6).contains(&bands.len()));
            for (action, [x, y, w, h]) in grid.buttons() {
                let (cx, cy) = (x + w / 2., y + h / 2.);
                assert_eq!(grid.hit(cx, cy), Some(action));
                assert_eq!(
                    bands.iter().any(|r| contains(*r, cx, cy)),
                    matches!(action,CalendarAction::Select(date) if grid.in_range(date))
                );
            }
        }
        let grid = CalendarGrid::new([360., 540.], 18., today, today, Some(today), None).unwrap();
        assert_eq!(grid.bands().count(), 0);
        assert!(grid.in_range(today));
    }

    #[test]
    fn calendar_never_offers_dates_outside_the_representable_range() {
        for date in [NaiveDate::MIN, NaiveDate::MAX] {
            let grid = CalendarGrid::new([800., 600.], 18., date, date, None, None).unwrap();
            assert!(
                grid.buttons()
                    .any(|(action, _)| action == CalendarAction::Select(date))
            );
            assert!(CalendarGrid::new([200., 240.], 18., date, date, None, None).is_none());
        }
    }
}
