//! Hit testing and press-relative geometry shared by the screenshot editor
//! and the recording region picker. Each tool owns its own commit policy.

use crate::core::types::Rect;

const RESIZE_HANDLE_RADIUS: i32 = 10;
pub(super) const EDGE_LEFT: u8 = 1;
pub(super) const EDGE_RIGHT: u8 = 2;
pub(super) const EDGE_TOP: u8 = 4;
pub(super) const EDGE_BOTTOM: u8 = 8;

/// What the pointer is doing over an editable capture region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionPointerIntent {
    /// Outside the region — a press starts a new drag.
    New,
    /// Interior — move the region.
    Move,
    /// Near an edge / corner — resize. Bits use the EDGE_* flags.
    Resize(u8),
}

impl RegionPointerIntent {
    /// Hit bands are symmetric about an edge, including the exterior.
    pub(super) fn at(region: Option<Rect>, pointer_x: i32, pointer_y: i32) -> Self {
        let Some(region) = region else {
            return RegionPointerIntent::New;
        };

        if region.w <= 0 || region.h <= 0 {
            return RegionPointerIntent::New;
        }
        // Leave an interior for moving/confirming even on the smallest
        // crop. Fixed 10px bands overlapped there and selected opposite edges
        // at once. Fit each axis independently for long, narrow selections.
        let radius_x = i64::from((region.w / 4).min(RESIZE_HANDLE_RADIUS));
        let radius_y = i64::from((region.h / 4).min(RESIZE_HANDLE_RADIUS));
        let left = i64::from(region.x);
        let top = i64::from(region.y);
        let right = left + i64::from(region.w);
        let bottom = top + i64::from(region.h);
        let pointer_x = i64::from(pointer_x);
        let pointer_y = i64::from(pointer_y);
        let within_horizontal = pointer_x >= left - radius_x && pointer_x <= right + radius_x;
        let within_vertical = pointer_y >= top - radius_y && pointer_y <= bottom + radius_y;
        let mut edges = 0;
        if within_vertical && (pointer_x - left).abs() <= radius_x {
            edges |= EDGE_LEFT;
        }
        if within_vertical && (pointer_x - right).abs() <= radius_x {
            edges |= EDGE_RIGHT;
        }
        if within_horizontal && (pointer_y - top).abs() <= radius_y {
            edges |= EDGE_TOP;
        }
        if within_horizontal && (pointer_y - bottom).abs() <= radius_y {
            edges |= EDGE_BOTTOM;
        }

        if edges != 0 {
            RegionPointerIntent::Resize(edges)
        } else if pointer_x >= left && pointer_x <= right && pointer_y >= top && pointer_y <= bottom
        {
            RegionPointerIntent::Move
        } else {
            RegionPointerIntent::New
        }
    }

    /// Cursor that advertises this intent.
    #[must_use]
    pub fn cursor(self) -> crate::backend::common_define::StdCursorKind {
        use crate::backend::common_define::StdCursorKind;
        match self {
            Self::New => StdCursorKind::Crosshair,
            Self::Move => StdCursorKind::Fleur,
            Self::Resize(edges) => {
                let left = edges & EDGE_LEFT != 0;
                let right = edges & EDGE_RIGHT != 0;
                let top = edges & EDGE_TOP != 0;
                let bottom = edges & EDGE_BOTTOM != 0;
                match (left, right, top, bottom) {
                    (true, false, true, false) => StdCursorKind::TopLeftCorner,
                    (false, true, true, false) => StdCursorKind::TopRightCorner,
                    (true, false, false, true) => StdCursorKind::BottomLeftCorner,
                    (false, true, false, true) => StdCursorKind::BottomRightCorner,
                    (true, false, false, false) | (false, true, false, false) => {
                        StdCursorKind::HDoubleArrow
                    }
                    (false, false, true, false) | (false, false, false, true) => {
                        StdCursorKind::VDoubleArrow
                    }
                    _ => StdCursorKind::Sizing,
                }
            }
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum RegionDrag {
    #[default]
    None,
    New {
        anchor_x: i32,
        anchor_y: i32,
        previous_region: Option<Rect>,
    },
    Move {
        pointer_x: i32,
        pointer_y: i32,
        initial: Rect,
    },
    Resize {
        edges: u8,
        pointer_x: i32,
        pointer_y: i32,
        initial: Rect,
    },
}

impl RegionDrag {
    pub(super) fn begin(
        region: Option<Rect>,
        previous_region: Option<Rect>,
        pointer_x: i32,
        pointer_y: i32,
    ) -> Self {
        match (
            region,
            RegionPointerIntent::at(region, pointer_x, pointer_y),
        ) {
            (Some(initial), RegionPointerIntent::Resize(edges)) => Self::Resize {
                edges,
                pointer_x,
                pointer_y,
                initial,
            },
            (Some(initial), RegionPointerIntent::Move) => Self::Move {
                pointer_x,
                pointer_y,
                initial,
            },
            _ => Self::New {
                anchor_x: pointer_x,
                anchor_y: pointer_y,
                previous_region,
            },
        }
    }

    /// The press owns the edge and anchor until release, even if a motion
    /// crosses the opposite edge or a display changes size.
    pub(super) fn update(
        self,
        pointer_x: i32,
        pointer_y: i32,
        screen_width: i32,
        screen_height: i32,
        minimum: i32,
    ) -> Option<Rect> {
        let screen_width = screen_width.max(minimum);
        let screen_height = screen_height.max(minimum);
        // A monitor can shrink or disappear while this interaction is armed.
        // Refit its saved rectangle before calculating edge clamp bounds.
        let fit_initial = |initial: Rect| {
            let width = initial.w.clamp(minimum, screen_width);
            let height = initial.h.clamp(minimum, screen_height);
            Rect::new(
                initial.x.clamp(0, screen_width - width),
                initial.y.clamp(0, screen_height - height),
                width,
                height,
            )
        };
        let updated = match self {
            RegionDrag::None => return None,
            RegionDrag::New {
                anchor_x, anchor_y, ..
            } => {
                let x1 = anchor_x.clamp(0, screen_width);
                let y1 = anchor_y.clamp(0, screen_height);
                let x2 = pointer_x.clamp(0, screen_width);
                let y2 = pointer_y.clamp(0, screen_height);
                Rect::new(x1.min(x2), y1.min(y2), (x1 - x2).abs(), (y1 - y2).abs())
            }
            RegionDrag::Move {
                pointer_x: start_x,
                pointer_y: start_y,
                initial,
            } => {
                let initial = fit_initial(initial);
                let max_x = (screen_width - initial.w).max(0);
                let max_y = (screen_height - initial.h).max(0);
                Rect::new(
                    initial
                        .x
                        .saturating_add(pointer_x.saturating_sub(start_x))
                        .clamp(0, max_x),
                    initial
                        .y
                        .saturating_add(pointer_y.saturating_sub(start_y))
                        .clamp(0, max_y),
                    initial.w.min(screen_width),
                    initial.h.min(screen_height),
                )
            }
            RegionDrag::Resize {
                edges,
                pointer_x: start_x,
                pointer_y: start_y,
                initial,
            } => {
                let initial = fit_initial(initial);
                // The press may be anywhere in a handle's hit band. Resize
                // by its displacement so a plain click never snaps the edge
                // to the pointer, and keep the same anchor after clamping.
                let dx = pointer_x.saturating_sub(start_x);
                let dy = pointer_y.saturating_sub(start_y);
                let mut left = initial.x;
                let mut top = initial.y;
                let mut right = initial.x + initial.w;
                let mut bottom = initial.y + initial.h;
                if edges & EDGE_LEFT != 0 {
                    left = left.saturating_add(dx).clamp(0, right - minimum);
                }
                if edges & EDGE_RIGHT != 0 {
                    right = right.saturating_add(dx).clamp(left + minimum, screen_width);
                }
                if edges & EDGE_TOP != 0 {
                    top = top.saturating_add(dy).clamp(0, bottom - minimum);
                }
                if edges & EDGE_BOTTOM != 0 {
                    bottom = bottom
                        .saturating_add(dy)
                        .clamp(top + minimum, screen_height);
                }
                Rect::new(left, top, right - left, bottom - top)
            }
        };
        Some(updated)
    }
}
