//! Host adapters for the shared Wayland drag. Both hosts draw the grab
//! cursor inside the output and retire the snap preview on release.
macro_rules! drag_methods {
    () => {
        fn begin_track(
            &mut self,
            win: WindowId,
            intent: crate::backend::api::InteractionAction,
        ) -> Result<bool, BackendError> {
            if self.state.get_mut().session_locked {
                return Ok(false);
            }
            let point = self.input_ops.get_pointer_position()?;
            let Some(drag) = nested::Drag::track(self.window_ops(), win, point)? else {
                return Ok(false);
            };
            self.drag = Some(drag);
            self.scene.drag_cursor = Some(intent.cursor_kind());
            self.request_render();
            Ok(true)
        }
        fn begin_move(&mut self, win: WindowId) -> Result<(), BackendError> {
            let action = crate::backend::api::InteractionAction::Move;
            self.drag = Some(nested::Drag::start(
                self.drag,
                self.window_ops(),
                win,
                self.input_ops.get_pointer_position()?,
                action,
            )?);
            self.scene.drag_cursor = Some(action.cursor_kind());
            self.request_render();
            Ok(())
        }
        fn begin_resize(
            &mut self,
            win: WindowId,
            edge: crate::backend::api::ResizeEdge,
        ) -> Result<(), BackendError> {
            let action = crate::backend::api::InteractionAction::Resize(edge);
            self.drag = Some(nested::Drag::start(
                self.drag,
                self.window_ops(),
                win,
                self.input_ops.get_pointer_position()?,
                action,
            )?);
            self.scene.drag_cursor = Some(action.cursor_kind());
            self.request_render();
            Ok(())
        }
        fn handle_motion(&mut self, x: f64, y: f64, _time: u32) -> Result<bool, BackendError> {
            let Some(drag) = &mut self.drag else {
                return Ok(false);
            };
            if self.state.get_mut().session_locked {
                return Ok(false);
            }
            drag.motion(self.state.ops(), x, y)?;
            Ok(true)
        }
        fn interaction_geometry(&self) -> Option<(WindowId, i32, i32, u32, u32)> {
            self.drag?.current(self.window_ops())
        }
        fn interaction_action(&self) -> Option<crate::backend::api::InteractionAction> {
            self.drag.map(nested::Drag::action)
        }
        fn handle_button_release(&mut self, _time: u32) -> Result<bool, BackendError> {
            if self.drag.take().is_none() {
                return Ok(false);
            }
            self.scene.drag_cursor = None;
            self.scene.snap.clear();
            self.request_render();
            Ok(true)
        }
    };
}
pub(crate) use drag_methods;
