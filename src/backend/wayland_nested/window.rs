//! Window and property operations for the two nested Wayland hosts.
//! The KMS backend has different configure, focus and decoration policies.

use crate::backend::api::{
    CloseResult, Geometry, MaximizeAxes, NetWmState, PropertyOps, WindowAttributes, WindowChanges,
    WindowOps, WindowType,
};
use crate::backend::common_define::{Pixel, WindowId};
use crate::backend::error::BackendError;
use crate::backend::wayland::state::JwmWaylandState;
use std::cell::{Ref, RefCell};
use std::marker::PhantomData;

/// Both traits take `&self` even for mutations. Keep their state in one place
/// instead of storing pointers back into the backend. Dispatch and rendering
/// have exclusive access and use `get_mut` without a dynamic borrow.
pub(crate) struct NestedState {
    policy: PolicyOps,
    // Preserve the actual compositor state's thread affinity.
    _thread: PhantomData<JwmWaylandState>,
}

struct PolicyOps {
    state: RefCell<JwmWaylandState>,
}

// SAFETY: WindowOps and PropertyOps require Send. This private adapter is
// owned exclusively by NestedState and never exposed by value. Callers get
// only shared references, which cannot cross threads because it is !Sync.
unsafe impl Send for PolicyOps {}

impl NestedState {
    pub(crate) fn new(state: JwmWaylandState) -> Self {
        Self {
            policy: PolicyOps {
                state: RefCell::new(state),
            },
            _thread: PhantomData,
        }
    }

    pub(crate) fn ops(&self) -> &(impl WindowOps + PropertyOps) {
        &self.policy
    }

    pub(crate) fn get_mut(&mut self) -> &mut JwmWaylandState {
        self.policy.state.get_mut()
    }

    pub(crate) fn borrow(&self) -> Ref<'_, JwmWaylandState> {
        self.policy.state.borrow()
    }

    pub(crate) fn focused_client_changed(&mut self, win: Option<WindowId>) {
        let state = self.get_mut();
        PolicyOps::focus(state, win);
        state.set_active_toplevel(win);
        state.needs_redraw = true;
    }
}

impl PolicyOps {
    fn with_property_state<R>(&self, f: impl FnOnce(&JwmWaylandState) -> R) -> R {
        f(&self.state.borrow())
    }

    fn focus(state: &mut JwmWaylandState, win: Option<WindowId>) {
        state.focus_policy_window(win);
        state.request_client_flush();
    }
}

impl WindowOps for PolicyOps {
    fn set_position(&self, win: WindowId, x: i32, y: i32) -> Result<(), BackendError> {
        self.state.borrow_mut().position_window(win, x, y);
        Ok(())
    }

    fn configure(
        &self,
        win: WindowId,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        border: u32,
    ) -> Result<(), BackendError> {
        self.state
            .borrow_mut()
            .configure_policy_window(win, Geometry { x, y, w, h, border }, true);
        Ok(())
    }

    fn configure_animation_frame(
        &self,
        win: WindowId,
        frame: Geometry,
    ) -> Result<(), BackendError> {
        self.state
            .borrow_mut()
            .configure_policy_window(win, frame, false);
        Ok(())
    }

    fn set_decoration_style(
        &self,
        win: WindowId,
        border_width: u32,
        border_color: Pixel,
    ) -> Result<(), BackendError> {
        self.state
            .borrow_mut()
            .set_policy_decoration(win, border_width, border_color);
        Ok(())
    }

    fn raise_window(&self, win: WindowId) -> Result<(), BackendError> {
        let mut state = self.state.borrow_mut();
        state.raise_window(win)?;
        state.request_client_flush();
        Ok(())
    }

    fn map_window(&self, win: WindowId) -> Result<(), BackendError> {
        let mut state = self.state.borrow_mut();
        state.set_manager_window_mapped(win, true);
        state.request_client_flush();
        Ok(())
    }

    fn unmap_window(&self, win: WindowId) -> Result<(), BackendError> {
        let mut state = self.state.borrow_mut();
        state.set_manager_window_mapped(win, false);
        state.request_client_flush();
        Ok(())
    }

    fn get_window_shaped(&self, win: WindowId) -> bool {
        self.state.borrow().bounding_shape(win).is_some()
    }

    fn supports_take_focus(&self, win: WindowId) -> Result<bool, BackendError> {
        Ok(self.state.borrow().x11_supports_take_focus(win))
    }

    fn set_input_focus(&self, win: WindowId) -> Result<(), BackendError> {
        Self::focus(&mut self.state.borrow_mut(), Some(win));
        Ok(())
    }

    fn set_input_focus_root(&self) -> Result<(), BackendError> {
        Self::focus(&mut self.state.borrow_mut(), None);
        Ok(())
    }

    fn close_window(&self, win: WindowId) -> Result<CloseResult, BackendError> {
        self.state.borrow().close_policy_window(win, false)
    }

    fn get_window_attributes(&self, win: WindowId) -> Result<WindowAttributes, BackendError> {
        let state = self.state.borrow();
        let map_state_viewable = state.mapped_windows.contains(&win);
        Ok(WindowAttributes {
            override_redirect: state
                .x11_surfaces
                .get(&win)
                .is_some_and(|x11| x11.is_override_redirect()),
            map_state_viewable,
        })
    }

    fn get_geometry(&self, win: WindowId) -> Result<Geometry, BackendError> {
        let state = self.state.borrow();
        Ok(state
            .window_geometry
            .get(&win)
            .map(|geo| Geometry {
                x: geo.x - geo.border as i32,
                y: geo.y - geo.border as i32,
                ..*geo
            })
            .unwrap_or_default())
    }

    fn scan_windows(&self) -> Result<Vec<WindowId>, BackendError> {
        Ok(self.state.borrow().window_stack.clone())
    }

    fn flush(&self) -> Result<(), BackendError> {
        self.state.borrow().request_client_flush();
        Ok(())
    }

    fn kill_client(&self, win: WindowId) -> Result<(), BackendError> {
        self.state
            .borrow()
            .close_policy_window(win, true)
            .map(|_| ())
    }

    fn restack_windows(&self, windows: &[WindowId]) -> Result<(), BackendError> {
        self.state.borrow_mut().restack_policy_windows(windows)
    }

    fn apply_window_changes(
        &self,
        win: WindowId,
        changes: WindowChanges,
    ) -> Result<(), BackendError> {
        self.state
            .borrow_mut()
            .apply_policy_changes(win, changes, true)
    }
}

impl PropertyOps for PolicyOps {
    fn is_explicit_native_modeless_dialog(&self, win: WindowId) -> bool {
        self.state.borrow().is_explicit_native_modeless_dialog(win)
    }

    crate::backend::wayland::properties::delegate_surface_properties!();

    fn set_net_wm_state_flag(
        &self,
        win: WindowId,
        flag: NetWmState,
        on: bool,
    ) -> Result<(), BackendError> {
        let mut state = self.state.borrow_mut();
        state.set_window_net_state(win, flag, on)?;
        state.request_client_flush();
        Ok(())
    }

    fn set_maximized_state(&self, win: WindowId, axes: MaximizeAxes) -> Result<(), BackendError> {
        // Stage only. The policy's next configure delivers the size and state together.
        let mut state = self.state.borrow_mut();
        state.set_window_maximized(win, axes)?;
        state.request_client_flush();
        Ok(())
    }

    fn is_fullscreen(&self, win: WindowId) -> bool {
        self.state
            .borrow()
            .window_is_fullscreen
            .get(&win)
            .copied()
            .unwrap_or(false)
    }

    fn set_fullscreen_state(&self, win: WindowId, on: bool) -> Result<(), BackendError> {
        let mut state = self.state.borrow_mut();
        state.set_window_fullscreen(win, on);
        state.request_client_flush();
        Ok(())
    }

    fn send_ping(&self, win: WindowId, timestamp: u32) -> Result<bool, BackendError> {
        self.state.borrow_mut().ping_client(win, timestamp)
    }

    fn get_wm_state(&self, win: WindowId) -> Result<i64, BackendError> {
        use crate::backend::api::{ICCCM_ICONIC_STATE, ICCCM_NORMAL_STATE};
        Ok(i64::from(
            if self
                .state
                .borrow()
                .has_x11_net_state(win, NetWmState::Hidden)
            {
                ICCCM_ICONIC_STATE
            } else {
                ICCCM_NORMAL_STATE
            },
        ))
    }

    fn set_wm_state(&self, win: WindowId, state: i64) -> Result<(), BackendError> {
        self.set_net_wm_state_flag(
            win,
            NetWmState::Hidden,
            state == i64::from(crate::backend::api::ICCCM_ICONIC_STATE),
        )
    }

    fn has_net_wm_state_flag(&self, win: WindowId, flag: NetWmState) -> Result<bool, BackendError> {
        Ok(self.state.borrow().has_window_net_state(win, flag))
    }

    fn get_window_pid(&self, win: WindowId) -> Option<u32> {
        self.state.borrow().get_window_pid(win)
    }
}

#[cfg(test)]
impl NestedState {
    pub(crate) fn into_inner(self) -> JwmWaylandState {
        self.policy.state.into_inner()
    }
}
