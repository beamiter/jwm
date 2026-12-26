//! A month is one large target on compact displays. On larger displays
//! every numbered day can also be picked, using the same Monday-first grid.
use super::{
    CalendarAction, CalendarGrid, Control, ControlStyle, Datelike, NaiveDate, Rect, SystemUiButton,
    SystemUiButtonState, contains, ui_theme,
};
use xbar_core::components::Interaction;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct YearGrid {
    width: f32,
    pub(crate) height: f32,
    pub(crate) columns: u32,
    gap: f32,
    pub(crate) header: f32,
    pub(crate) tile: [f32; 2],
    pub(crate) title_height: f32,
    pub(crate) day_size: [f32; 2],
    pub(crate) numbers: bool,
}

impl YearGrid {
    pub(crate) fn fit(width: f32, available: f32, size: f32) -> Self {
        let columns = if width >= 660. { 4 } else { 3 };
        let rows = (12 / columns) as f32;
        let gap = (width * 0.014).round().clamp(6., 14.);
        let header = (size * 2.1).clamp(32., 54.).min(available * 0.14).floor();
        let w = ((width + gap) / columns as f32 - gap).floor();
        let h = ((available - header) / rows - gap)
            .floor()
            .min((size * 10.8).ceil().max(184.));
        let title = (h * 0.18).clamp(20., 38.);
        let dx = ((w - 14.) / 7.).floor();
        let dy = ((h - title - 4.) / 7.).floor();
        let numbers = dx >= 22. && dy >= 16.;
        let title_height = if numbers {
            title
        } else {
            (h * 0.33).clamp(21., 36.)
        };
        let dy = if numbers {
            dy
        } else {
            ((h - title_height - 5.) / 6.).floor()
        };
        Self {
            width,
            height: header + (h + gap) * rows,
            columns,
            gap,
            header,
            tile: [w, h],
            title_height,
            day_size: [dx, dy],
            numbers,
        }
    }

    pub(crate) fn nav(self) -> [(CalendarAction, Rect); 4] {
        use CalendarAction::*;
        let h = self.header;
        let n = h.min(self.width * 0.106);
        let w = self.width;
        [
            (Back, [0., 0., n * 1.9, h]),
            (Year(-1), [w - 4. * n - 10., 0., n, h]),
            (Today, [w - 3. * n - 5., 0., 2. * n, h]),
            (Year(1), [w - n, 0., n, h]),
        ]
    }

    pub(crate) fn months(self, year: i32) -> impl Iterator<Item = (NaiveDate, Rect)> {
        let [w, h] = self.tile;
        let inset = (self.width + self.gap - self.columns as f32 * (w + self.gap)) * 0.5;
        (0..12).filter_map(move |i| {
            let first = NaiveDate::from_ymd_opt(year, i + 1, 1)?;
            Some((
                first,
                [
                    inset + (i % self.columns) as f32 * (w + self.gap),
                    self.header + self.gap + (i / self.columns) as f32 * (h + self.gap),
                    w,
                    h,
                ],
            ))
        })
    }

    pub(crate) fn cell(self, tile: Rect, slot: u32) -> Rect {
        let [dx, dy] = self.day_size;
        let top = tile[1] + self.title_height + if self.numbers { dy } else { 0. };
        [
            tile[0] + (tile[2] - dx * 7.) * 0.5 + (slot % 7) as f32 * dx,
            top + (slot / 7) as f32 * dy,
            dx,
            dy,
        ]
    }

    pub(crate) fn days(
        self,
        first: NaiveDate,
        tile: Rect,
    ) -> impl Iterator<Item = (NaiveDate, Rect)> {
        let offset = first.weekday().num_days_from_monday();
        (0..31).map_while(move |index| {
            Some((first.with_day(index + 1)?, self.cell(tile, offset + index)))
        })
    }

    pub(super) fn hit(self, year: i32, x: f32, y: f32) -> Option<CalendarAction> {
        for (action, rect) in self.nav() {
            if contains(rect, x, y) {
                return Some(action);
            }
        }
        let (first, tile) = self.months(year).find(|(_, r)| contains(*r, x, y))?;
        if self.numbers
            && let Some((date, _)) = self.days(first, tile).find(|(_, r)| contains(*r, x, y))
        {
            return Some(CalendarAction::PickDay(date));
        }
        Some(CalendarAction::VisitMonth(first))
    }

    pub(super) fn controls(
        self,
        grid: CalendarGrid,
        origin: [f32; 2],
        style: &ControlStyle<'_>,
        state: SystemUiButtonState,
    ) -> Vec<Control> {
        use CalendarAction::*;
        let interaction = |a| state.interaction(SystemUiButton::Calendar(a));
        let place = |[x, y, w, h]: Rect| [origin[0] + x, origin[1] + y, w, h];
        let mut controls = Vec::with_capacity(24);
        for (action, r) in self.nav() {
            controls.push(style.choice_button(place(r), false, interaction(action)));
        }
        for (first, tile) in self.months(grid.selected.year()) {
            let selected = first.month() == grid.selected.month();
            let focus = interaction(VisitMonth(first));
            let mut card = style.choice_button(place(tile), selected, focus);
            card.radius = (self.gap + 3.).min(15.);
            if selected {
                card.stroke = Some(ui_theme::UiPalette::faded(style.accent, style.opacity));
            }
            controls.push(card);
            if !self.numbers {
                continue;
            }
            // Tint only the intersection with each visible week, even for
            // ranges that span many years.
            if let Some(anchor) = grid.anchor
                && anchor != grid.selected
            {
                let offset = first.weekday().num_days_from_monday();
                for row in 0u32..6 {
                    let mut cells = (row * 7..row * 7 + 7).filter(|slot| {
                        slot.checked_sub(offset)
                            .and_then(|i| first.with_day(i + 1))
                            .is_some_and(|date| grid.in_range(date))
                    });
                    if let Some(start) = cells.next() {
                        let end = cells.next_back().unwrap_or(start);
                        let [x, y, w, h] = self.cell(tile, start);
                        controls.push(Control {
                            rect: place([x, y + 1., w * (end - start + 1) as f32, h - 2.]),
                            radius: h / 2.,
                            fill: ui_theme::UiPalette::faded(style.accent, style.opacity * 0.16),
                            stroke: None,
                        });
                    }
                }
            }
            for (date, [x, y, w, h]) in self.days(first, tile) {
                let focus = interaction(PickDay(date));
                let picked = date == grid.selected || Some(date) == grid.anchor;
                if !picked && date != grid.today && focus == Interaction::Rest {
                    continue;
                }
                let d = h.min(w);
                let mut c = style.choice_button(
                    place([x + (w - d) * 0.5, y + (h - d) * 0.5, d, d]),
                    picked,
                    focus,
                );
                c.radius = d * 0.5;
                if picked || date == grid.today {
                    c.stroke = Some(ui_theme::UiPalette::faded(style.accent, style.opacity));
                }
                controls.push(c);
            }
        }
        controls
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_year_cell_uses_the_same_target_as_its_label() {
        let leap = NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();
        for (viewport, columns, numbered) in [
            ([1280., 800.], 4, true),
            ([400., 570.], 3, false),
            ([360., 470.], 3, false),
        ] {
            for cursor in [leap, NaiveDate::MIN, NaiveDate::MAX] {
                let grid = CalendarGrid::new(viewport, 18., leap, cursor, None, None)
                    .unwrap()
                    .show_year(viewport, 18., cursor);
                let year = grid.year.unwrap();
                assert_eq!(year.columns, columns);
                assert_eq!(year.numbers, numbered);
                let center = |[x, y, w, h]: Rect| {
                    assert!(
                        x >= 0.
                            && y >= 0.
                            && w > 0.
                            && h > 0.
                            && x + w <= grid.width + 0.01
                            && y + h <= year.height + 0.01
                    );
                    grid.hit(x + w * 0.5, y + h * 0.5)
                };
                for (action, rect) in year.nav() {
                    assert_eq!(center(rect), Some(action));
                }
                let mut dates = 0;
                for (first, [x, y, w, h]) in year.months(cursor.year()) {
                    let visit = CalendarAction::VisitMonth(first);
                    assert_eq!(center([x, y, w, year.title_height]), Some(visit));
                    for (day, rect) in year.days(first, [x, y, w, h]) {
                        dates += 1;
                        assert_eq!(
                            center(rect),
                            Some(if numbered {
                                CalendarAction::PickDay(day)
                            } else {
                                visit
                            })
                        );
                    }
                }
                assert_eq!(dates, if cursor.leap_year() { 366 } else { 365 });
                assert_eq!(grid.hit(f32::NAN, 0.), None);
            }
        }
    }
}
