//! Corrections to a committed crop keep its annotation history. Moving the
//! selection carries that history with it. Resizing reveals or clips the same
//! desktop-space marks, so expanding the crop recovers clipped strokes.

use super::ScreenshotState;
use super::ScreenshotTool;
use crate::core::types::Rect;
use crate::jwm::features::capture_plan::MIN_SCREENSHOT_SIZE;
use crate::jwm::features::capture_region::{
    EDGE_BOTTOM, EDGE_LEFT, EDGE_RIGHT, EDGE_TOP, RegionDrag, RegionPointerIntent,
};

// A slightly shaky second click on the crop must still confirm it. An edge
// has no such dead zone: a one-pixel resize is a useful operation.
const MOVE_SLOP: u32 = 3;

impl ScreenshotState {
    pub(crate) fn crop_intent(&self, x: i32, y: i32) -> Option<RegionPointerIntent> {
        if self.tool != ScreenshotTool::Select || !self.committed || self.scrolling {
            return None;
        }
        let intent = RegionPointerIntent::at(self.get_selection_rect(), x, y);
        (intent != RegionPointerIntent::New).then_some(intent)
    }

    pub(crate) fn dragging_crop(&self) -> Option<RegionPointerIntent> {
        match self.crop_drag {
            RegionDrag::Move { .. } => Some(RegionPointerIntent::Move),
            RegionDrag::Resize { edges, .. } => Some(RegionPointerIntent::Resize(edges)),
            _ => None,
        }
    }

    pub(crate) fn begin_crop_edit(&mut self, x: i32, y: i32) {
        if self.crop_intent(x, y).is_some() {
            self.crop_drag = RegionDrag::begin(self.get_selection_rect(), None, x, y);
            self.crop_moved = false;
        }
    }

    pub(crate) fn update_crop_edit(
        &mut self,
        x: i32,
        y: i32,
        screen_width: i32,
        screen_height: i32,
    ) -> bool {
        if screen_width < MIN_SCREENSHOT_SIZE || screen_height < MIN_SCREENSHOT_SIZE {
            return false;
        }
        if !self.crop_moved
            && let RegionDrag::Move {
                pointer_x,
                pointer_y,
                ..
            } = self.crop_drag
            && x.abs_diff(pointer_x) < MOVE_SLOP
            && y.abs_diff(pointer_y) < MOVE_SLOP
        {
            return false;
        }
        let Some(next) =
            self.crop_drag
                .update(x, y, screen_width, screen_height, MIN_SCREENSHOT_SIZE)
        else {
            return false;
        };
        let changed = self.apply_crop(next, matches!(self.crop_drag, RegionDrag::Move { .. }));
        self.crop_moved |= changed;
        changed
    }

    pub(crate) fn end_crop_edit(
        &mut self,
        cancel: bool,
        screen_width: i32,
        screen_height: i32,
    ) -> bool {
        let drag = std::mem::take(&mut self.crop_drag);
        if !std::mem::take(&mut self.crop_moved) || !cancel {
            return false;
        }
        let (x, y) = match drag {
            RegionDrag::Move {
                pointer_x,
                pointer_y,
                ..
            }
            | RegionDrag::Resize {
                pointer_x,
                pointer_y,
                ..
            } => (pointer_x, pointer_y),
            _ => return false,
        };
        // Refit the original if a display disappeared during the drag.
        drag.update(x, y, screen_width, screen_height, MIN_SCREENSHOT_SIZE)
            .is_some_and(|rect| self.apply_crop(rect, matches!(drag, RegionDrag::Move { .. })))
    }

    pub(crate) fn resize_crop_by(
        &mut self,
        dx: i32,
        dy: i32,
        near_edges: bool,
        screen_width: i32,
        screen_height: i32,
    ) -> bool {
        let Some(initial) = self.get_selection_rect() else {
            return false;
        };
        if !self.committed || self.drawing_annotation || self.scrolling {
            return false;
        }
        let drag = RegionDrag::Resize {
            edges: if near_edges {
                EDGE_LEFT | EDGE_TOP
            } else {
                EDGE_RIGHT | EDGE_BOTTOM
            },
            pointer_x: 0,
            pointer_y: 0,
            initial,
        };
        drag.update(dx, dy, screen_width, screen_height, MIN_SCREENSHOT_SIZE)
            .is_some_and(|rect| self.apply_crop(rect, false))
    }

    fn apply_crop(&mut self, next: Rect, carry_marks: bool) -> bool {
        let Some(previous) = self.get_selection_rect() else {
            return false;
        };
        if next == previous {
            return false;
        }
        if carry_marks {
            self.translate_selection(
                f64::from(next.x) - f64::from(previous.x),
                f64::from(next.y) - f64::from(previous.y),
            );
        }
        self.set_crop_rect(next);
        true
    }

    pub(super) fn set_crop_rect(&mut self, rect: Rect) {
        self.start = (f64::from(rect.x), f64::from(rect.y));
        self.end = (
            f64::from(rect.x.saturating_add(rect.w)),
            f64::from(rect.y.saturating_add(rect.h)),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::common_define::StdCursorKind;
    use crate::jwm::features::screenshot::ScreenshotAnnotation;

    fn crop(rect: Rect) -> ScreenshotState {
        let mut state = ScreenshotState::new();
        state.start();
        state.select_rect(rect);
        state
    }

    fn arrow(state: &mut ScreenshotState) {
        state.set_tool(ScreenshotTool::Arrow);
        state.begin_annotation(44.0, 55.0);
        state.update_annotation(87.0, 93.0);
        state.commit_annotation();
        state.set_tool(ScreenshotTool::Select);
    }

    #[test]
    fn edge_press_has_no_jump_and_even_one_pixel_is_meaningful() {
        let initial = Rect::new(40, 50, 80, 90);
        for (x, y, cursor, expected) in [
            (
                43,
                48,
                StdCursorKind::TopLeftCorner,
                Rect::new(41, 51, 79, 89),
            ),
            (
                115,
                59,
                StdCursorKind::TopRightCorner,
                Rect::new(40, 51, 81, 89),
            ),
            (
                30,
                144,
                StdCursorKind::BottomLeftCorner,
                Rect::new(41, 50, 79, 91),
            ),
            (
                120,
                136,
                StdCursorKind::BottomRightCorner,
                Rect::new(40, 50, 81, 91),
            ),
            (
                41,
                100,
                StdCursorKind::HDoubleArrow,
                Rect::new(41, 50, 79, 90),
            ),
            (
                121,
                100,
                StdCursorKind::HDoubleArrow,
                Rect::new(40, 50, 81, 90),
            ),
            (
                86,
                51,
                StdCursorKind::VDoubleArrow,
                Rect::new(40, 51, 80, 89),
            ),
            (
                86,
                141,
                StdCursorKind::VDoubleArrow,
                Rect::new(40, 50, 80, 91),
            ),
        ] {
            let mut state = crop(initial);
            state.begin_crop_edit(x, y);
            assert_eq!(state.dragging_crop().unwrap().cursor(), cursor);
            assert!(!state.update_crop_edit(x, y, 300, 200));
            assert!(state.update_crop_edit(x + 1, y + 1, 300, 200));
            assert_eq!(state.get_selection_rect(), Some(expected));
            assert!(state.end_crop_edit(true, 300, 200));
            assert_eq!(state.get_selection_rect(), Some(initial));
            assert!(state.dragging_crop().is_none());
        }
    }

    #[test]
    fn edge_resize_clips_marks_and_preserves_redo_even_at_the_minimum() {
        let mut state = crop(Rect::new(40, 50, 80, 90));
        arrow(&mut state);
        arrow(&mut state);
        state.undo_annotation();
        state.begin_crop_edit(40, 50);
        assert!(state.update_crop_edit(i32::MAX, i32::MAX, 300, 200));
        assert_eq!(state.get_selection_rect(), Some(Rect::new(117, 137, 3, 3)));
        assert_eq!(state.crop_intent(118, 138), Some(RegionPointerIntent::Move));
        assert_eq!(
            state.dragging_crop().unwrap().cursor(),
            StdCursorKind::TopLeftCorner
        );
        assert!(state.update_crop_edit(10, 20, 300, 200));
        state.end_crop_edit(false, 300, 200);
        assert_eq!(
            state.get_selection_rect(),
            Some(Rect::new(10, 20, 110, 120))
        );
        state.redo_annotation();
        assert_eq!(state.annotations.len(), 2);
        for mark in state.annotations {
            assert!(matches!(
                mark,
                ScreenshotAnnotation::Arrow {
                    from: (44.0, 55.0),
                    to: (87.0, 93.0),
                    ..
                }
            ));
        }
    }

    #[test]
    fn move_uses_press_anchor_after_clamp_and_esc_restores_undo() {
        let mut state = crop(Rect::new(40, 50, 80, 90));
        arrow(&mut state);
        state.undo_annotation();
        state.begin_crop_edit(88, 99);
        assert!(!state.update_crop_edit(90, 101, 300, 200));
        assert!(state.update_crop_edit(700, 300, 300, 200));
        assert_eq!(
            state.get_selection_rect(),
            Some(Rect::new(220, 110, 80, 90))
        );
        assert!(state.update_crop_edit(90, 101, 300, 200));
        assert_eq!(state.get_selection_rect(), Some(Rect::new(42, 52, 80, 90)));
        assert!(state.end_crop_edit(true, 300, 200));
        state.redo_annotation();
        assert!(matches!(
            state.annotations[0],
            ScreenshotAnnotation::Arrow {
                from: (44.0, 55.0),
                to: (87.0, 93.0),
                ..
            }
        ));
    }

    #[test]
    fn only_a_committed_idle_selection_owns_adjustments() {
        let mut state = crop(Rect::new(40, 50, 80, 90));
        for (tool, x, y) in [
            (ScreenshotTool::Pencil, 40, 50),
            (ScreenshotTool::Arrow, 80, 100),
            (ScreenshotTool::Select, 2, 2),
        ] {
            state.set_tool(tool);
            state.begin_crop_edit(x, y);
            assert!(state.dragging_crop().is_none());
        }
        state.scrolling = true;
        state.begin_crop_edit(110, 110);
        assert!(state.dragging_crop().is_none());
        state.scrolling = false;
        state.begin_crop_edit(110, 110);
        assert!(state.dragging_crop().is_some());
        state.reset_selection();
        assert!(state.dragging_crop().is_none());
    }
}
