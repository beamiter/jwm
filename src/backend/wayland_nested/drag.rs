//! Backend side of a nested pointer interaction. Policy decides when a
//! tracking gesture becomes a move and owns cancellation and placement.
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
}

impl Drag {
    pub(crate) fn start(
        previous: Option<Self>,
        window: WindowId,
        geometry: Geometry,
        pointer: (f64, f64),
        action: InteractionAction,
    ) -> Self {
        // Crossing the WM threshold promotes the same physical press. Never
        // start measuring from the first motion that cleared the threshold.
        let origin = previous
            .filter(|old| {
                old.window == window
                    && matches!(old.action, InteractionAction::Track)
                    && !matches!(action, InteractionAction::Track)
            })
            .map_or(pointer, |old| old.origin);
        Self {
            window,
            geometry,
            origin,
            action,
        }
    }

    pub(crate) fn action(self) -> InteractionAction {
        self.action
    }

    pub(crate) fn motion(
        self,
        windows: &dyn WindowOps,
        x: f64,
        y: f64,
    ) -> Result<(), BackendError> {
        let (dx, dy) = ((x - self.origin.0) as i32, (y - self.origin.1) as i32);
        match self.action {
            InteractionAction::Track => Ok(()),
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

macro_rules! drag_methods {
    () => {
        fn begin_track(
            &mut self,
            win: WindowId,
            _intent: crate::backend::api::InteractionAction,
        ) -> Result<bool, BackendError> {
            let g = self.window_ops().get_geometry(win)?;
            if g.w == 0 || g.h == 0 || self.state.get_mut().session_locked {
                return Ok(false);
            }
            let point = self.input_ops.get_pointer_position()?;
            self.drag = Some(nested::Drag::start(
                None,
                win,
                g,
                point,
                crate::backend::api::InteractionAction::Track,
            ));
            Ok(true)
        }
        fn begin_move(&mut self, win: WindowId) -> Result<(), BackendError> {
            self.drag = Some(nested::Drag::start(
                self.drag,
                win,
                self.window_ops().get_geometry(win)?,
                self.input_ops.get_pointer_position()?,
                crate::backend::api::InteractionAction::Move,
            ));
            Ok(())
        }
        fn begin_resize(
            &mut self,
            win: WindowId,
            edge: crate::backend::api::ResizeEdge,
        ) -> Result<(), BackendError> {
            self.drag = Some(nested::Drag::start(
                self.drag,
                win,
                self.window_ops().get_geometry(win)?,
                self.input_ops.get_pointer_position()?,
                crate::backend::api::InteractionAction::Resize(edge),
            ));
            Ok(())
        }
        fn handle_motion(&mut self, x: f64, y: f64, _time: u32) -> Result<bool, BackendError> {
            let Some(drag) = self.drag else {
                return Ok(false);
            };
            if self.state.get_mut().session_locked {
                return Ok(false);
            }
            drag.motion(self.window_ops(), x, y)?;
            Ok(true)
        }
        fn interaction_geometry(&self) -> Option<(WindowId, i32, i32, u32, u32)> {
            self.drag?.current(self.window_ops())
        }
        fn interaction_action(&self) -> Option<crate::backend::api::InteractionAction> {
            self.drag.map(nested::Drag::action)
        }
        fn handle_button_release(&mut self, _time: u32) -> Result<bool, BackendError> {
            let handled = self.drag.take().is_some();
            if handled && self.scene.snap.clear() {
                self.request_render();
            }
            Ok(handled)
        }
    };
}
pub(crate) use drag_methods;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn promoting_a_tracker_preserves_the_press_only_for_its_original_window() {
        let id = WindowId::from_raw(1);
        let other = WindowId::from_raw(2);
        let press = (3., 5.);
        let current = (27., 42.);
        let tracker = Drag::start(
            None,
            id,
            Geometry::default(),
            press,
            InteractionAction::Track,
        );
        let begin = |w, action| Drag::start(Some(tracker), w, Geometry::default(), current, action);
        assert_eq!(begin(id, InteractionAction::Move).origin, press);
        assert_eq!(begin(other, InteractionAction::Move).origin, current);
        assert_eq!(begin(id, InteractionAction::Track).origin, current);
    }
}
