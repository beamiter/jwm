/// Maximum number of scene damage rectangles submitted to EGL.
const MAX_REGIONS: usize = 16;

/// A rectangular dirty region
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirtyRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl DirtyRect {
    pub fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    fn right(&self) -> i64 {
        i64::from(self.x) + i64::from(self.width)
    }

    fn bottom(&self) -> i64 {
        i64::from(self.y) + i64::from(self.height)
    }

    /// Check if this rect intersects with another
    pub fn intersects(&self, other: &DirtyRect) -> bool {
        self.width > 0
            && self.height > 0
            && other.width > 0
            && other.height > 0
            && i64::from(self.x) < other.right()
            && self.right() > i64::from(other.x)
            && i64::from(self.y) < other.bottom()
            && self.bottom() > i64::from(other.y)
    }

    /// Union two rects. Screen-clipped rectangles always fit in u32.
    pub fn union(&self, other: &DirtyRect) -> DirtyRect {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let width = self.right().max(other.right()) - i64::from(x);
        let height = self.bottom().max(other.bottom()) - i64::from(y);

        DirtyRect {
            x,
            y,
            width: u32::try_from(width).unwrap_or(u32::MAX),
            height: u32::try_from(height).unwrap_or(u32::MAX),
        }
    }

    /// Get area in pixels
    pub fn area(&self) -> u64 {
        self.width as u64 * self.height as u64
    }

    /// Expand this rect by a margin
    pub fn expand(&self, margin: i32) -> DirtyRect {
        let expanded = |size: u32| {
            (i64::from(size) + 2 * i64::from(margin)).clamp(0, i64::from(u32::MAX)) as u32
        };
        DirtyRect {
            x: self.x.saturating_sub(margin).max(0),
            y: self.y.saturating_sub(margin).max(0),
            width: expanded(self.width),
            height: expanded(self.height),
        }
    }
}

/// Half-open screen coordinates after clipping. All edges fit in u32 and
/// the left and top origins came from nonnegative i32 coordinates.
#[derive(Clone, Copy, Default)]
struct Bounds {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

impl Bounds {
    fn union(self, other: Self) -> Self {
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    fn rect(self) -> DirtyRect {
        DirtyRect::new(
            self.left as i32,
            self.top as i32,
            self.right - self.left,
            self.bottom - self.top,
        )
    }

    fn area(self) -> u64 {
        self.rect().area()
    }

    fn should_merge(self, other: Self, threshold: i32) -> bool {
        (self.left.abs_diff(other.left) as i32 <= threshold
            && self.top.abs_diff(other.top) as i32 <= threshold)
            || (self.left < other.right
                && other.left < self.right
                && self.top < other.bottom
                && other.top < self.bottom)
    }
}

/// Tracks dirty regions for partial screen redraws
pub struct DirtyRegionTracker {
    regions: Vec<Bounds>,
    /// Valid whenever regions is nonempty. The first mark after clear replaces it.
    merged_region: Bounds,
    screen_w: u32,
    screen_h: u32,
    /// Minimum rect size to track (filter noise)
    min_rect_area: u64,
    /// Merge threshold (merge rects closer than this distance)
    merge_distance_threshold: i32,
    /// Lifetime count of mark_dirty calls that coalesced into an existing region.
    merge_count: u64,
}

impl DirtyRegionTracker {
    pub fn new(screen_w: u32, screen_h: u32) -> Self {
        // Even a single changed pixel must survive alongside another
        // window's damage on a partial frame.
        Self::with_thresholds(screen_w, screen_h, 1, 50)
    }

    /// Create with an explicit area filter and merge threshold.
    pub fn with_thresholds(
        screen_w: u32,
        screen_h: u32,
        min_area: u64,
        merge_distance: i32,
    ) -> Self {
        Self {
            regions: Vec::with_capacity(MAX_REGIONS),
            merged_region: Bounds::default(),
            screen_w,
            screen_h,
            min_rect_area: min_area,
            merge_distance_threshold: merge_distance,
            merge_count: 0,
        }
    }

    /// Mark a region as dirty
    pub fn mark_dirty(&mut self, rect: DirtyRect) {
        if rect.area() < self.min_rect_area {
            return;
        }

        // Clamp to screen bounds by intersecting [rect.x, rect.x+width) with
        // [0, screen_w). A negative x must shrink width too, otherwise clamping
        // x to 0 while keeping width pushes the right edge past the original and
        // over-redraws. Same for y/height.
        let x0 = rect.x.max(0);
        let y0 = rect.y.max(0);
        let right = rect.right().min(i64::from(self.screen_w));
        let bottom = rect.bottom().min(i64::from(self.screen_h));
        if right <= i64::from(x0) || bottom <= i64::from(y0) {
            return;
        }
        let clamped = Bounds {
            left: x0 as u32,
            top: y0 as u32,
            right: right as u32,
            bottom: bottom as u32,
        };

        if clamped.left == 0
            && clamped.top == 0
            && clamped.right == self.screen_w
            && clamped.bottom == self.screen_h
        {
            self.merge_count = self.merge_count.saturating_add(self.regions.len() as u64);
            self.mark_all_dirty();
            return;
        }

        // Merging any two regions into their bounding box cannot change
        // the union's outer edges. Update those once per accepted input.
        self.merged_region = if self.regions.is_empty() {
            clamped
        } else {
            self.merged_region.union(clamped)
        };
        let target = if self.regions.len() == MAX_REGIONS {
            // Keep sparse changes sparse for EGL swap-with-damage. Grow just
            // the least expensive rectangle instead of allocating a temporary
            // list and collapsing all regions into the GL repair bounding box.
            self.regions
                .iter_mut()
                .min_by_key(|r| r.union(clamped).area() - r.area())
        } else {
            self.regions
                .iter_mut()
                .find(|r| r.should_merge(clamped, self.merge_distance_threshold))
        };
        if let Some(existing) = target {
            *existing = existing.union(clamped);
            self.merge_count = self.merge_count.saturating_add(1);
        } else {
            self.regions.push(clamped);
        }
    }

    /// Mark the entire screen as dirty
    pub fn mark_all_dirty(&mut self) {
        self.regions.clear();
        let full_screen = Bounds {
            left: 0,
            top: 0,
            right: self.screen_w,
            bottom: self.screen_h,
        };
        // Keep the concrete region as well as the cached union.  Consumers such
        // as EGL swap-with-damage need the original rectangles, and a later
        // mark_dirty() must not accidentally replace a pending full redraw.
        self.regions.push(full_screen);
        self.merged_region = full_screen;
    }

    /// Get the merged bounding rect of all dirty regions
    pub fn merged(&mut self) -> Option<DirtyRect> {
        (!self.regions.is_empty()).then(|| self.merged_region.rect())
    }

    /// Get all dirty regions
    pub fn regions(&self) -> Vec<DirtyRect> {
        self.iter().collect()
    }

    /// Iterate over dirty rectangles without allocating a temporary Vec.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = DirtyRect> + '_ {
        self.regions.iter().copied().map(Bounds::rect)
    }

    /// Clear all dirty regions
    pub fn clear(&mut self) {
        self.regions.clear();
    }

    /// Calculate the fraction of screen that is dirty
    pub fn dirty_fraction(&mut self) -> f32 {
        if self.screen_w == 0 || self.screen_h == 0 {
            return 0.0;
        }
        if let Some(merged) = self.merged() {
            merged.area() as f32 / (self.screen_w as u64 * self.screen_h as u64) as f32
        } else {
            0.0
        }
    }

    /// Check if a specific region is affected by any dirty rect
    pub fn is_region_dirty(&self, rect: &DirtyRect) -> bool {
        self.iter().any(|r| r.intersects(rect))
    }

    /// Resize the screen and mark all as dirty
    pub fn resize(&mut self, new_w: u32, new_h: u32) {
        self.screen_w = new_w;
        self.screen_h = new_h;
        self.mark_all_dirty();
    }

    /// Get number of tracked regions
    pub fn region_count(&self) -> usize {
        self.regions.len()
    }

    /// Lifetime count of dirty rectangles that coalesced into an existing region.
    pub fn merge_count(&self) -> u64 {
        self.merge_count
    }

    /// Check if we should just redraw the entire screen
    /// Returns true if dirty area exceeds threshold
    pub fn should_redraw_full_screen(&mut self, threshold: f32) -> bool {
        self.dirty_fraction() > threshold
    }
}

impl Default for DirtyRegionTracker {
    fn default() -> Self {
        Self::new(1920, 1080)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merged_bounds_follow_clipping_merges_and_clear() {
        let mut tracker = DirtyRegionTracker::new(u32::MAX, u32::MAX);
        // The right edge is outside i32 even after clipping.
        let far = DirtyRect::new(i32::MAX, 25, u32::MAX, 30);
        tracker.mark_dirty(far);
        assert_eq!(
            tracker.merged(),
            Some(DirtyRect::new(i32::MAX, 25, 1 << 31, 30))
        );
        tracker.mark_dirty(DirtyRect::new(i32::MAX - 20, 15, 40, 60));
        tracker.mark_dirty(DirtyRect::new(-10, 30, 20, 10));
        assert_eq!(tracker.region_count(), 2);
        assert_eq!(tracker.merged(), Some(DirtyRect::new(0, 15, u32::MAX, 60)));

        tracker.clear();
        tracker.mark_dirty(DirtyRect::new(-20, 0, 10, 10));
        assert_eq!(tracker.merged(), None);
        let single = DirtyRect::new(80, 90, 4, 4);
        tracker.mark_dirty(single);
        assert_eq!(tracker.merged(), Some(single));
    }

    #[test]
    fn negative_merge_distance_still_allows_intersections_only() {
        let mut tracker = DirtyRegionTracker::with_thresholds(1920, 1080, 0, -1);
        tracker.mark_dirty(DirtyRect::new(10, 10, 10, 10));
        tracker.mark_dirty(DirtyRect::new(20, 10, 10, 10));
        tracker.mark_dirty(DirtyRect::new(25, 10, 10, 10));
        assert_eq!(
            tracker.regions(),
            [
                DirtyRect::new(10, 10, 10, 10),
                DirtyRect::new(20, 10, 15, 10),
            ]
        );
    }

    #[test]
    fn tiny_window_damage_survives_beside_a_larger_change() {
        let large = DirtyRect::new(100, 100, 800, 600);
        let tiny = DirtyRect::new(1919, 1079, 1, 1);
        let mut tracker = DirtyRegionTracker::new(1920, 1080);
        tracker.mark_dirty(large);
        assert_eq!(tracker.merged(), Some(large));
        tracker.mark_dirty(tiny);
        assert_eq!(tracker.merged(), Some(large.union(&tiny)));
        assert!(tracker.iter().any(|r| r == tiny));

        let mut filtered = DirtyRegionTracker::with_thresholds(1920, 1080, 100, 50);
        filtered.mark_dirty(tiny);
        assert_eq!(filtered.merged(), None);
    }

    #[test]
    fn sparse_damage_overflow_grows_only_the_closest_region_in_place() {
        let mut tracker = DirtyRegionTracker::new(1920, 1080);
        let capacity = tracker.regions.capacity();
        for i in 0..16 {
            tracker.mark_dirty(DirtyRect::new(i % 8 * 230, i / 8 * 300, 10, 10));
        }
        let bounds = tracker.merged().unwrap();
        tracker.mark_dirty(DirtyRect::new(0, 600, 10, 10));
        assert_eq!(tracker.regions.capacity(), capacity);
        assert_eq!(tracker.region_count(), MAX_REGIONS);
        assert_eq!(tracker.merge_count(), 1);
        assert_eq!(tracker.iter().map(|r| r.area()).sum::<u64>(), 4600);
        assert_eq!(
            tracker.merged(),
            Some(DirtyRect {
                height: 610,
                ..bounds
            })
        );
    }

    #[test]
    fn clipping_large_coordinates_neither_wraps_nor_discards_visible_pixels() {
        let mut tracker = DirtyRegionTracker::new(1920, 1080);
        tracker.mark_dirty(DirtyRect::new(i32::MAX, i32::MAX, 10, 10));
        assert_eq!(tracker.merged(), None);

        let wide = DirtyRect::new(i32::MIN, 1, u32::MAX, u32::MAX);
        tracker.mark_dirty(wide);
        let clipped = DirtyRect::new(0, 1, 1920, 1079);
        assert_eq!(tracker.merged(), Some(clipped));
        assert!(wide.intersects(&clipped));
        assert_eq!(wide.union(&clipped), wide);
        assert_eq!(
            wide.expand(i32::MAX),
            DirtyRect::new(0, 0, u32::MAX, u32::MAX)
        );

        tracker.resize(0, 0);
        assert_eq!(tracker.dirty_fraction(), 0.0);
    }

    #[test]
    fn disjoint_damage_stays_bounded_without_losing_coverage() {
        let mut tracker = DirtyRegionTracker::new(1920, 1080);
        let inputs: Vec<_> = (0..32)
            .map(|i| DirtyRect::new((i % 16) * 100, (i / 16) * 100, 10, 10))
            .collect();
        for rect in &inputs {
            tracker.mark_dirty(*rect);
            assert!(
                tracker.region_count() <= 16,
                "pending regions={}",
                tracker.region_count()
            );
        }
        for rect in &inputs {
            assert!(tracker.is_region_dirty(rect));
            for x in [rect.x, rect.x + rect.width as i32 - 1] {
                for y in [rect.y, rect.y + rect.height as i32 - 1] {
                    assert!(tracker.iter().any(|region| x >= region.x
                        && y >= region.y
                        && i64::from(x) < i64::from(region.x) + i64::from(region.width)
                        && i64::from(y) < i64::from(region.y) + i64::from(region.height)));
                }
            }
        }
        assert!(tracker.merge_count() > 0);
        tracker.clear();
        assert_eq!(tracker.region_count(), 0);
        assert_eq!(tracker.merged(), None);
    }

    #[test]
    fn test_dirty_rect_intersection() {
        let r1 = DirtyRect::new(0, 0, 100, 100);
        let r2 = DirtyRect::new(50, 50, 100, 100);
        assert!(r1.intersects(&r2));

        let r3 = DirtyRect::new(200, 200, 100, 100);
        assert!(!r1.intersects(&r3));
    }

    #[test]
    fn test_dirty_rect_intersection_edge_cases() {
        let r1 = DirtyRect::new(0, 0, 100, 100);

        let r2 = DirtyRect::new(100, 0, 100, 100);
        assert!(!r1.intersects(&r2), "Adjacent rects should not intersect");

        let r3 = DirtyRect::new(99, 0, 100, 100);
        assert!(
            r1.intersects(&r3),
            "Overlapping by 1 pixel should intersect"
        );
    }

    #[test]
    fn test_dirty_rect_intersection_contained() {
        let r1 = DirtyRect::new(0, 0, 100, 100);
        let r2 = DirtyRect::new(25, 25, 50, 50);
        assert!(r1.intersects(&r2), "Contained rect should intersect");
        assert!(r2.intersects(&r1), "Intersection should be symmetric");
    }

    #[test]
    fn test_dirty_rect_union() {
        let r1 = DirtyRect::new(0, 0, 100, 100);
        let r2 = DirtyRect::new(50, 50, 100, 100);
        let union = r1.union(&r2);

        assert_eq!(union.x, 0);
        assert_eq!(union.y, 0);
        assert_eq!(union.width, 150);
        assert_eq!(union.height, 150);
    }

    #[test]
    fn test_dirty_rect_union_disjoint() {
        let r1 = DirtyRect::new(0, 0, 100, 100);
        let r2 = DirtyRect::new(200, 200, 100, 100);
        let union = r1.union(&r2);

        assert_eq!(union.x, 0);
        assert_eq!(union.y, 0);
        assert_eq!(union.width, 300);
        assert_eq!(union.height, 300);
    }

    #[test]
    fn test_dirty_rect_area() {
        let r1 = DirtyRect::new(0, 0, 100, 100);
        assert_eq!(r1.area(), 10000);

        let r2 = DirtyRect::new(0, 0, 0, 100);
        assert_eq!(r2.area(), 0);

        let r3 = DirtyRect::new(0, 0, 1920, 1080);
        assert_eq!(r3.area(), 1920 * 1080);
    }

    #[test]
    fn test_dirty_rect_expand() {
        let r = DirtyRect::new(10, 10, 100, 100);
        let expanded = r.expand(5);

        assert_eq!(expanded.x, 5);
        assert_eq!(expanded.y, 5);
        assert_eq!(expanded.width, 110);
        assert_eq!(expanded.height, 110);
    }

    #[test]
    fn test_dirty_rect_expand_at_origin() {
        let r = DirtyRect::new(0, 0, 100, 100);
        let expanded = r.expand(10);

        assert_eq!(expanded.x, 0, "Should be clamped to 0");
        assert_eq!(expanded.y, 0, "Should be clamped to 0");
        assert_eq!(expanded.width, 120);
        assert_eq!(expanded.height, 120);
    }

    #[test]
    fn test_dirty_rect_expand_large_margin() {
        let r = DirtyRect::new(50, 50, 10, 10);
        let expanded = r.expand(100);

        assert_eq!(expanded.x, 0, "Should be clamped to 0");
        assert_eq!(expanded.y, 0, "Should be clamped to 0");
        assert!(expanded.width > 200);
        assert!(expanded.height > 200);
    }

    #[test]
    fn test_dirty_region_tracking() {
        let mut tracker = DirtyRegionTracker::new(1920, 1080);

        tracker.mark_dirty(DirtyRect::new(0, 0, 100, 100));
        tracker.mark_dirty(DirtyRect::new(1900, 1000, 100, 100));

        assert_eq!(tracker.region_count(), 2);

        let merged = tracker.merged();
        assert!(merged.is_some());
    }

    #[test]
    fn test_dirty_region_clear() {
        let mut tracker = DirtyRegionTracker::new(1920, 1080);

        tracker.mark_dirty(DirtyRect::new(0, 0, 100, 100));
        assert_eq!(tracker.region_count(), 1);

        tracker.clear();
        assert_eq!(tracker.region_count(), 0);
        assert!(tracker.merged().is_none());
    }

    #[test]
    fn test_dirty_fraction() {
        let mut tracker = DirtyRegionTracker::new(1920, 1080);

        // Mark a small region
        tracker.mark_dirty(DirtyRect::new(0, 0, 100, 100));
        let fraction = tracker.dirty_fraction();
        assert!(fraction < 0.01); // Less than 1%

        // Mark the whole screen
        tracker.mark_all_dirty();
        let fraction = tracker.dirty_fraction();
        assert!((fraction - 1.0).abs() < 0.01); // Nearly 100%
    }

    #[test]
    fn test_dirty_region_is_region_dirty() {
        let mut tracker = DirtyRegionTracker::new(1920, 1080);

        tracker.mark_dirty(DirtyRect::new(100, 100, 200, 200));

        let test_r1 = DirtyRect::new(150, 150, 50, 50);
        assert!(
            tracker.is_region_dirty(&test_r1),
            "Overlapping region should be dirty"
        );

        let test_r2 = DirtyRect::new(0, 0, 50, 50);
        assert!(
            !tracker.is_region_dirty(&test_r2),
            "Non-overlapping region should not be dirty"
        );
    }

    #[test]
    fn test_dirty_region_merge_on_overflow() {
        let mut tracker = DirtyRegionTracker::new(1920, 1080);

        // Add overlapping regions so they will merge
        for i in 0..20 {
            tracker.mark_dirty(DirtyRect::new(i * 50, 0, 100, 100));
        }

        // After merging, we should have fewer regions than added
        let final_count = tracker.region_count();
        assert!(
            final_count <= 20,
            "Should have reasonable number of regions after merge: {}",
            final_count
        );
    }

    #[test]
    fn test_dirty_region_resize() {
        let mut tracker = DirtyRegionTracker::new(1920, 1080);

        tracker.mark_dirty(DirtyRect::new(0, 0, 100, 100));
        tracker.resize(2560, 1440);

        let merged = tracker.merged();
        assert!(merged.is_some());
        let r = merged.unwrap();
        assert_eq!(r.width, 2560);
        assert_eq!(r.height, 1440);
    }

    #[test]
    fn test_dirty_region_default() {
        let mut tracker = DirtyRegionTracker::default();
        assert_eq!(tracker.region_count(), 0);
        tracker.mark_dirty(DirtyRect::new(0, 0, 100, 100));
        assert_eq!(tracker.region_count(), 1);
    }

    #[test]
    fn test_dirty_region_should_redraw_full_screen() {
        let mut tracker = DirtyRegionTracker::new(1920, 1080);

        tracker.mark_dirty(DirtyRect::new(0, 0, 100, 100));
        assert!(
            !tracker.should_redraw_full_screen(0.5),
            "Small region should not trigger full redraw"
        );

        tracker.mark_dirty(DirtyRect::new(0, 0, 1000, 1000));
        assert!(
            tracker.should_redraw_full_screen(0.4),
            "Large region should trigger full redraw"
        );
    }

    #[test]
    fn test_dirty_region_get_regions() {
        let mut tracker = DirtyRegionTracker::new(1920, 1080);

        let r1 = DirtyRect::new(0, 0, 100, 100);
        let r2 = DirtyRect::new(200, 200, 100, 100);

        tracker.mark_dirty(r1);
        tracker.mark_dirty(r2);

        let regions = tracker.regions();
        assert_eq!(regions.len(), 2);
    }

    #[test]
    fn full_redraw_remains_pending_after_later_damage() {
        let mut tracker = DirtyRegionTracker::new(1920, 1080);
        tracker.mark_all_dirty();
        tracker.mark_dirty(DirtyRect::new(100, 100, 200, 200));

        assert_eq!(tracker.iter().count(), 1);
        assert_eq!(tracker.merged(), Some(DirtyRect::new(0, 0, 1920, 1080)));
    }

    #[test]
    fn fullscreen_change_supersedes_scattered_updates() {
        let mut tracker = DirtyRegionTracker::new(1920, 1080);
        tracker.mark_dirty(DirtyRect::new(0, 0, 100, 100));
        tracker.mark_dirty(DirtyRect::new(700, 900, 10, 10));
        tracker.mark_dirty(DirtyRect::new(-50, 0, 2000, 1080));
        assert_eq!(tracker.regions(), [DirtyRect::new(0, 0, 1920, 1080)]);
    }

    #[test]
    fn test_dirty_region_clamping() {
        let mut tracker = DirtyRegionTracker::new(1920, 1080);

        tracker.mark_dirty(DirtyRect::new(-100, -100, 200, 200));
        let regions = tracker.regions();
        assert!(!regions.is_empty());
        let r = regions[0];
        assert!(r.x >= 0);
        assert!(r.y >= 0);
    }

    #[test]
    fn test_dirty_rect_union_commutativity() {
        let r1 = DirtyRect::new(0, 0, 100, 100);
        let r2 = DirtyRect::new(50, 50, 100, 100);

        let u1 = r1.union(&r2);
        let u2 = r2.union(&r1);

        assert_eq!(u1, u2, "Union should be commutative");
    }

    #[test]
    fn test_dirty_rect_union_associativity() {
        let r1 = DirtyRect::new(0, 0, 100, 100);
        let r2 = DirtyRect::new(50, 50, 100, 100);
        let r3 = DirtyRect::new(150, 150, 100, 100);

        let u1 = r1.union(&r2).union(&r3);
        let u2 = r1.union(&(r2.union(&r3)));

        assert_eq!(u1, u2, "Union should be associative");
    }
}
