//! Wayland window interactions. Policy decides when a tracked press becomes
//! a move or resize, and owns cancellation, tiled placement and snap previews.
use crate::backend::{
    api::{Geometry, InteractionAction, WindowOps},
    common_define::WindowId,
    error::BackendError,
    interactive_resize::{interactive_move_origin, interactive_resize_geometry},
};

#[derive(Clone, Copy)]
pub(crate) struct Drag {
    window: WindowId,
    origin: (f64, f64),
    geometry: Geometry,
    action: InteractionAction,
    /// The event that crossed the threshold might be the only motion before
    /// release. Querying the seat when policy promotes the tracker can
    /// return a different point if the host already dispatched more input.
    tracked: Option<(f64, f64)>,
}

impl Drag {
    pub(crate) fn track(
        windows: &dyn WindowOps,
        window: WindowId,
        origin: (f64, f64),
    ) -> Result<Option<Self>, BackendError> {
        let geometry = windows.get_geometry(window)?;
        Ok((geometry.w > 0 && geometry.h > 0).then_some(Self {
            window,
            geometry,
            origin,
            action: InteractionAction::Track,
            tracked: None,
        }))
    }

    pub(crate) fn start(
        previous: Option<Self>,
        windows: &dyn WindowOps,
        window: WindowId,
        pointer: (f64, f64),
        action: InteractionAction,
    ) -> Result<Self, BackendError> {
        let tracker = previous
            .filter(|old| old.window == window && matches!(old.action, InteractionAction::Track));
        let mut drag = Self {
            window,
            // Policy may have floated or unmaximized this window in place.
            geometry: windows.get_geometry(window)?,
            origin: tracker.map_or(pointer, |old| old.origin),
            action,
            tracked: None,
        };
        if let Some((x, y)) = tracker.and_then(|old| old.tracked) {
            drag.motion(windows, x, y)?;
        }
        Ok(drag)
    }

    pub(crate) fn action(self) -> InteractionAction {
        self.action
    }

    pub(crate) fn motion(
        &mut self,
        windows: &dyn WindowOps,
        x: f64,
        y: f64,
    ) -> Result<(), BackendError> {
        let (dx, dy) = ((x - self.origin.0) as i32, (y - self.origin.1) as i32);
        match self.action {
            InteractionAction::Track => {
                self.tracked = Some((x, y));
                Ok(())
            }
            InteractionAction::Move => {
                let (x, y) = interactive_move_origin(self.geometry, dx, dy);
                windows.set_position(self.window, x, y)
            }
            InteractionAction::Resize(edge) => {
                let g = interactive_resize_geometry(self.geometry, edge, dx, dy);
                windows.configure(self.window, g.x, g.y, g.w, g.h, g.border)
            }
        }
    }

    pub(crate) fn current(self, windows: &dyn WindowOps) -> Option<(WindowId, i32, i32, u32, u32)> {
        if matches!(self.action, InteractionAction::Track) {
            return None;
        }
        let g = windows.get_geometry(self.window).ok()?;
        (g.w > 0 && g.h > 0).then_some((self.window, g.x, g.y, g.w, g.h))
    }
}

#[cfg(all(test, feature = "backend-wayland-nested"))]
mod tests {
    use super::*;
    use crate::backend::{
        api::ResizeEdge, wayland::nested::NestedState,
        wayland_udev::image_copy_capture::wire_test_client::Server,
    };

    #[test]
    fn promotion_uses_the_press_and_crossing_event_even_if_the_seat_moved_again() {
        let state = NestedState::new(Server::new().state);
        let windows = state.ops();
        let id = WindowId::from_raw(1);
        let other = WindowId::from_raw(2);
        assert!(Drag::track(windows, id, (3., 5.)).unwrap().is_none());
        windows.configure(id, 10, 20, 300, 200, 3).unwrap();
        windows.configure(other, 35, 40, 100, 100, 0).unwrap();
        let mut tracker = Drag::track(windows, id, (3., 5.)).unwrap().unwrap();
        tracker.motion(windows, 4., 5.).unwrap();
        tracker.motion(windows, 27., 42.).unwrap();
        assert!(tracker.current(windows).is_none());
        assert_eq!(windows.get_geometry(id).unwrap().x, 10);

        let start = |w, action| Drag::start(Some(tracker), windows, w, (80., 85.), action).unwrap();
        let mut moved = start(id, InteractionAction::Move);
        assert_eq!(moved.current(windows), Some((id, 34, 57, 300, 200)));
        moved.motion(windows, 80., 85.).unwrap();
        assert_eq!(moved.current(windows), Some((id, 87, 100, 300, 200)));
        let independent = start(other, InteractionAction::Move);
        assert_eq!(
            independent.current(windows),
            Some((other, 35, 40, 100, 100))
        );

        // Use the fresh post-float geometry and pin the opposite corner.
        let mut resized = start(id, InteractionAction::Resize(ResizeEdge::TopLeft));
        assert_eq!(resized.current(windows), Some((id, 111, 137, 276, 163)));
        resized.motion(windows, 800., 900.).unwrap();
        assert_eq!(resized.current(windows), Some((id, 386, 299, 1, 1)));
        assert_eq!(windows.get_geometry(id).unwrap().border, 3);
    }
}
