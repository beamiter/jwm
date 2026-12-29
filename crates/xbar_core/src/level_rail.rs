//! Geometry for the sound and brightness rail. Logical rectangles are in
//! keyboard traversal order. The host applies density once to the entire set.
type Rect = [f64; 4];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LevelRailLayout {
    pub notice: Option<Rect>,
    pub levels: [Option<Rect>; 2],
    pub shortcuts: [Option<Rect>; 4],
    pub footer: Rect,
}

impl LevelRailLayout {
    /// Fit inside the panel after reserving the hide and keyboard end caps.
    #[must_use]
    pub fn fit(x: f64, y: f64, width: f64, height: f64) -> Self {
        const INSET: f64 = 8.;
        const GAP: f64 = 6.;
        const NOTICE: f64 = 36.;
        const CARD_MIN: f64 = 88.;
        const PAIR_GAP: f64 = 8.;
        const PAIR_MIN: f64 = 2. * CARD_MIN + PAIR_GAP;
        const ROW_HEIGHT: f64 = 32.;
        const ROW_GAP: f64 = 4.;
        const SECTION_GAP: f64 = 12.;

        let size = (width - 12.).clamp(1., 44.);
        let left = x + (width - size) / 2.;
        let top = y + INSET;
        let footer = [left, y + height - INSET - size, size, size];
        let room = height - size - 2. * INSET - GAP;
        let (count, minimum) = if room >= PAIR_MIN {
            (2, PAIR_MIN)
        } else if room >= CARD_MIN {
            (1, CARD_MIN)
        } else {
            (0, 0.)
        };

        // Grow the notice slot and each shortcut row into spare space.
        // Revealing a new button must never shorten an existing pair of
        // sliders or move the pointer from one device to the other.
        let notice_space = (room - minimum).clamp(0., NOTICE + GAP);
        let notice = (notice_space >= NOTICE + GAP).then_some([left, top, size, NOTICE]);
        let available = room - notice_space;
        // Two columns keep four shortcuts on a laptop display. At large
        // user densities protect a minimum target width of 26 logical px.
        let columns = if width >= 62. { 2 } else { 1 };
        let button_width = if columns == 2 {
            ((width - ROW_GAP - GAP) / 2.).min(36.)
        } else {
            size.min(40.)
        };
        let stride = ROW_HEIGHT + ROW_GAP;
        let section = SECTION_GAP - ROW_GAP;
        let max_rows = 4 / columns;
        // Leave at least 56px of travel before adding shortcuts, or 48px
        // on a narrow rail whose larger density scales the track back up.
        let preferred = if columns == 2 { 114. } else { 106. };
        let reserved =
            (available - 2. * preferred - PAIR_GAP).clamp(0., section + max_rows as f64 * stride);
        let card_height = if count == 2 {
            (available - reserved - PAIR_GAP) / 2.
        } else {
            available
        };
        let levels = std::array::from_fn(|i| {
            let cy = top + notice_space + i as f64 * (card_height + PAIR_GAP);
            (i < count).then_some([left, cy, size, card_height])
        });
        let rows = ((reserved - section).max(0.) / stride) as usize;
        // Anchor from the last level. A newly available row goes below
        // the existing controls and cannot displace their click targets.
        let first = footer[1] - GAP - reserved + SECTION_GAP;
        let group_width = columns as f64 * (button_width + ROW_GAP) - ROW_GAP;
        let shortcuts = std::array::from_fn(|i| {
            let bx =
                x + (width - group_width) / 2. + (i % columns) as f64 * (button_width + ROW_GAP);
            let by = first + (i / columns) as f64 * stride;
            (i < rows * columns).then_some([bx, by, button_width, ROW_HEIGHT])
        });
        Self {
            notice,
            levels,
            shortcuts,
            footer,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growing_rail_never_shrinks_a_pair_or_overlaps_targets() {
        for width in [32., 52.8, 61.99, 62., 66., 82.5] {
            let mut last_height = 0.;
            let mut first_shortcut = 0.;
            for h in 61..=860 {
                let height = f64::from(h);
                let rail = LevelRailLayout::fit(12., 5., width, height);
                if let Some(second) = rail.levels[1] {
                    assert_eq!(rail.levels[0].unwrap()[3], second[3]);
                    assert!(second[3] >= last_height);
                    last_height = second[3];
                }
                if let Some([_, cy, ..]) = rail.shortcuts[0] {
                    assert!(cy >= first_shortcut);
                    first_shortcut = cy;
                }
                let controls: Vec<_> = rail
                    .notice
                    .into_iter()
                    .chain(rail.levels.into_iter().flatten())
                    .chain(rail.shortcuts.into_iter().flatten())
                    .chain([rail.footer])
                    .collect();
                for (i, &[x, y, w, h]) in controls.iter().enumerate() {
                    assert!(x >= 12. && y >= 5. && w > 0. && h > 0.);
                    assert!(x + w <= 12. + width && y + h <= 5. + height);
                    for &[nx, ny, ..] in &controls[i + 1..] {
                        assert!(y + h <= ny || (y == ny && x + w <= nx));
                    }
                }
            }
        }
    }

    #[test]
    fn laptop_height_keeps_all_four_shortcuts_and_usable_tracks() {
        // 648px output, minus 144px panel clearance and two end caps.
        let rail = LevelRailLayout::fit(12., 0., 66., 424.);
        assert!(rail.notice.is_some());
        assert_eq!(rail.levels[0].unwrap()[3], 114.);
        let [a, b, c, d] = rail.shortcuts.map(Option::unwrap);
        assert_eq!(a[1], b[1]);
        assert_eq!(c[1], d[1]);
        assert!(b[1] < c[1]);
        let narrow = LevelRailLayout::fit(12., 0., 52.8, 520.);
        let [a, b, c, d] = narrow.shortcuts.map(Option::unwrap);
        assert!(a[1] < b[1] && b[1] < c[1] && c[1] < d[1]);
    }
}
