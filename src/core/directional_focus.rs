//! One-pass directional navigation over visible windows and physical outputs.
use super::types::Rect;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        [Self::Left, Self::Right, Self::Up, Self::Down]
            .into_iter()
            .find(|d| name.eq_ignore_ascii_case(d.name()))
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Up => "up",
            Self::Down => "down",
        }
    }

    /// Rotate the requested direction onto the positive first axis. Clip
    /// windows before measuring centers. Outputs use full desktop coordinates.
    fn project(self, frame: Rect, clip: Option<Rect>) -> Option<[i64; 4]> {
        let axis = |a: i32, size: i32, limit: Option<(i32, i32)>| {
            let mut lo = i64::from(a);
            let mut hi = lo + i64::from(size);
            if let Some((start, extent)) = limit {
                lo = lo.max(i64::from(start));
                hi = hi.min(i64::from(start) + i64::from(extent));
            }
            (hi > lo).then_some((lo, hi))
        };
        let (x, right) = axis(frame.x, frame.w, clip.map(|r| (r.x, r.w)))?;
        let (y, bottom) = axis(frame.y, frame.h, clip.map(|r| (r.y, r.h)))?;
        Some(match self {
            Self::Right => [x, right, y, bottom],
            Self::Left => [-right, -x, y, bottom],
            Self::Down => [y, bottom, x, right],
            Self::Up => [-bottom, -y, x, right],
        })
    }

    /// Prefer windows in the same row or column, then the shortest gap
    /// between their edges. Equal geometry keeps the caller's focus order.
    pub(crate) fn neighbor<K>(
        self,
        screen: Rect,
        origin: Rect,
        candidates: impl Iterator<Item = (K, Rect)>,
    ) -> Option<K> {
        self.nearest(Some(screen), origin, candidates)
    }

    pub(crate) fn monitor_neighbor<K>(
        self,
        origin: Rect,
        candidates: impl Iterator<Item = (K, Rect)>,
    ) -> Option<K> {
        self.nearest(None, origin, candidates)
    }

    fn nearest<K>(
        self,
        clip: Option<Rect>,
        origin: Rect,
        candidates: impl Iterator<Item = (K, Rect)>,
    ) -> Option<K> {
        let [near, far, low, high] = self.project(origin, clip)?;
        candidates
            .filter_map(|(key, frame)| {
                let [a, b, c, d] = self.project(frame, clip)?;
                // A screen must lie beyond the requested edge. With mixed
                // resolutions the screen to the right can also have a lower
                // center, but it should never steal a Down key.
                if clip.is_none() && a < far {
                    return None;
                }
                // Doubled centers preserve half pixels. Ignore ties so that
                // monocle windows at identical positions don't cycle.
                let forward = a + b - near - far;
                if forward <= 0 {
                    return None;
                }
                let cross = (c + d - low - high).abs();
                let side_gap = (c - high).max(low - d);
                let gap = (a - far).max(0) + side_gap.max(0);
                Some(((side_gap >= 0, gap, forward + cross, cross), key))
            })
            .min_by_key(|(score, _)| *score)
            .map(|(_, key)| key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_directions_use_edges_and_skip_mirrors_and_invalid_extents() {
        let origin = Rect::new(-1920, -100, 1920, 1080);
        let outputs = [
            (0, origin),
            (1, Rect::new(0, 980, 1280, 720)),
            (2, Rect::new(100, 0, 2560, 1440)),
            (3, Rect::new(-3840, -120, 1920, 1080)),
            (4, Rect::new(-1920, -1100, 1280, 1000)),
            (5, Rect::new(-800, 1000, 800, 600)),
            (6, Rect::new(0, 60, 0, 100)),
        ];
        for (direction, expected) in [
            (Direction::Right, 2),
            (Direction::Left, 3),
            (Direction::Up, 4),
            (Direction::Down, 5),
        ] {
            assert_eq!(
                direction.monitor_neighbor(origin, outputs.into_iter()),
                Some(expected)
            );
        }
        assert_eq!(
            Direction::Down.monitor_neighbor(origin, [outputs[2]].into_iter()),
            None
        );
        assert_eq!(
            Direction::Right.monitor_neighbor(origin, [outputs[1]].into_iter()),
            Some(1)
        );
        assert_eq!(
            Direction::Left.monitor_neighbor(outputs[3].1, outputs.into_iter()),
            None
        );
    }

    #[test]
    fn aligned_windows_win_over_diagonals_and_never_wrap() {
        let screen = Rect::new(-900, -100, 900, 900);
        let start = Rect::new(-600, 200, 100, 100);
        let windows = [
            (0, start),
            (1, Rect::new(-500, 300, 40, 40)),
            (2, Rect::new(-300, 205, 100, 100)),
            (3, Rect::new(-850, 200, 100, 100)),
            (4, Rect::new(-650, -40, 100, 100)),
            (5, Rect::new(-640, 520, 100, 100)),
            (6, Rect::new(-300, 205, 100, 100)),
        ];
        for (dir, key) in [
            (Direction::Left, 3),
            (Direction::Right, 2),
            (Direction::Up, 4),
            (Direction::Down, 5),
        ] {
            assert_eq!(dir.neighbor(screen, start, windows.into_iter()), Some(key));
        }
        assert_eq!(
            Direction::Right.neighbor(screen, start, windows[..2].iter().copied()),
            Some(1)
        );
        assert_eq!(
            Direction::Left.neighbor(screen, start, windows[..2].iter().copied()),
            None
        );
    }

    #[test]
    fn focus_uses_clipped_edges_and_widened_coordinates() {
        let screen = Rect::new(i32::MAX - 99, i32::MIN, 200, 200);
        let origin = Rect::new(i32::MAX - 95, i32::MIN, 50, 100);
        let choices = [
            (1, Rect::new(i32::MAX - 40, i32::MIN, 0, 100)),
            (2, Rect::new(i32::MIN, i32::MIN, i32::MAX, 100)),
            (3, Rect::new(i32::MAX, i32::MIN, 100, 100)),
            (4, Rect::new(i32::MAX - 35, i32::MIN, i32::MAX, 100)),
        ];
        assert_eq!(
            Direction::Right.neighbor(screen, origin, choices.into_iter()),
            Some(4)
        );
        assert_eq!(
            Direction::Down.neighbor(screen, origin, [(1, origin)].into_iter()),
            None
        );
        assert_eq!(
            Direction::Right.neighbor(screen, Rect::default(), choices.into_iter()),
            None
        );
    }
}
