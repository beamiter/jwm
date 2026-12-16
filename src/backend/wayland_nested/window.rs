//! Window and property operations for the two nested Wayland hosts.
//! The KMS backend has different configure, focus and decoration policies.

use crate::backend::api::{
    CloseResult, Geometry, LayerSurfaceInfo, MaximizeAxes, NetWmState, NormalHints, PropertyOps,
    WindowAttributes, WindowChanges, WindowOps, WindowType, WmHints,
};
use crate::backend::common_define::{Pixel, WindowId};
use crate::backend::error::BackendError;
use crate::backend::wayland::state::JwmWaylandState;
use smithay::reexports::wayland_server::Resource;
use smithay::utils::{Rectangle, SERIAL_COUNTER};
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
    fn focus(state: &mut JwmWaylandState, win: Option<WindowId>) {
        if let Some(win) = win {
            if let Some(surface) = state.surface_for_window(win) {
                state.set_keyboard_focus(Some(surface), SERIAL_COUNTER.next_serial());
            }
        } else if let Some(kbd) = state.seat.get_keyboard() {
            kbd.set_focus(state, None, SERIAL_COUNTER.next_serial());
        }
        state.request_client_flush();
    }

    #[inline]
    fn place(&self, win: WindowId, mut geometry: Geometry, force: bool) {
        let state = &mut *self.state.borrow_mut();
        geometry.x += geometry.border as i32;
        geometry.y += geometry.border as i32;
        state.window_geometry.insert(win, geometry);
        Self::send_configure(state, win, geometry, force);
    }

    fn send_configure(state: &mut JwmWaylandState, win: WindowId, geometry: Geometry, force: bool) {
        // The pending set is normally empty after a window's first configure.
        if !state.pending_initial_configure.is_empty() {
            state.pending_initial_configure.remove(&win);
        }
        let Geometry { x, y, w, h, .. } = geometry;
        // Match udev's placeholder convention: a new native transient
        // chooses its size before the first visible placement.
        let choose_natural_size = !state.initial_dialog_buffer_reported.contains(&win)
            && w == 800
            && h == 600
            && state.is_dialog_like_toplevel(win);
        if let Some(toplevel) = state.try_lookup_toplevel(win) {
            toplevel.with_pending_state(|s| {
                s.size = (!choose_natural_size).then_some((w as i32, h as i32).into());
            });
        }
        // Explicit configures always resend. An animation needs a wire
        // configure only for initial state, an owed reply or a real change.
        state.send_toplevel_configure(win, force);
        if let Some(x11) = state.x11_surfaces.get(&win) {
            let _ = x11.configure(Some(Rectangle::new(
                (x, y).into(),
                (w as i32, h as i32).into(),
            )));
        }
        state.reconstrain_popups_for_toplevel(win);
        state.needs_redraw = true;
        state.request_client_flush();
    }
}

impl WindowOps for PolicyOps {
    fn set_position(&self, win: WindowId, x: i32, y: i32) -> Result<(), BackendError> {
        let state = &mut *self.state.borrow_mut();
        if let Some(geo) = state.window_geometry.get_mut(&win) {
            let bw = geo.border as i32;
            geo.x = x + bw;
            geo.y = y + bw;
            // Keep XWayland popup positions and ConfigureNotify in root coordinates.
            if let Some(x11) = state.x11_surfaces.get(&win) {
                let _ = x11.configure(Some(Rectangle::new(
                    (geo.x, geo.y).into(),
                    (geo.w as i32, geo.h as i32).into(),
                )));
            }
        }
        state.needs_redraw = true;
        state.request_client_flush();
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
        self.place(win, Geometry { x, y, w, h, border }, true);
        Ok(())
    }

    fn configure_animation_frame(
        &self,
        win: WindowId,
        frame: Geometry,
    ) -> Result<(), BackendError> {
        self.place(win, frame, false);
        Ok(())
    }

    fn set_decoration_style(
        &self,
        _win: WindowId,
        _border_width: u32,
        _border_color: Pixel,
    ) -> Result<(), BackendError> {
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

    fn set_input_focus(&self, win: WindowId) -> Result<(), BackendError> {
        Self::focus(&mut self.state.borrow_mut(), Some(win));
        Ok(())
    }

    fn set_input_focus_root(&self) -> Result<(), BackendError> {
        Self::focus(&mut self.state.borrow_mut(), None);
        Ok(())
    }

    fn close_window(&self, win: WindowId) -> Result<CloseResult, BackendError> {
        let mut state = self.state.borrow_mut();
        if let Some(toplevel) = state.try_lookup_toplevel(win) {
            toplevel.send_close();
        } else if let Some(x11) = state.x11_surfaces.get(&win) {
            let _ = x11.close();
        }
        state.request_client_flush();
        Ok(CloseResult::Graceful)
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
        self.close_window(win).map(|_| ())
    }

    fn apply_window_changes(
        &self,
        win: WindowId,
        changes: WindowChanges,
    ) -> Result<(), BackendError> {
        let state = &mut *self.state.borrow_mut();
        // Keep the outside position when only the border changes. Resolve
        // missing fields in place, with one lookup for the whole update.
        let current = state.window_geometry.entry(win).or_default();
        let old_border = current.border as i32;
        let border = changes.border_width.unwrap_or(current.border);
        let geometry = Geometry {
            x: changes.x.unwrap_or(current.x - old_border) + border as i32,
            y: changes.y.unwrap_or(current.y - old_border) + border as i32,
            w: changes.width.unwrap_or(current.w),
            h: changes.height.unwrap_or(current.h),
            border,
        };
        *current = geometry;
        Self::send_configure(state, win, geometry, true);
        Ok(())
    }
}

impl PropertyOps for PolicyOps {
    fn get_title(&self, win: WindowId) -> String {
        let state = self.state.borrow();
        state
            .window_title
            .get(&win)
            .filter(|s| !s.is_empty())
            .or_else(|| state.window_app_id.get(&win).filter(|s| !s.is_empty()))
            .cloned()
            .unwrap_or_else(|| "Wayland Window".to_owned())
    }

    fn get_class(&self, win: WindowId) -> (String, String) {
        let value = self
            .state
            .borrow()
            .window_app_id
            .get(&win)
            .filter(|id| !id.is_empty())
            .cloned()
            .unwrap_or_else(|| "app".to_owned());
        (value.clone(), value)
    }

    fn get_window_types(&self, win: WindowId) -> Vec<WindowType> {
        let state = self.state.borrow();
        if state.xwayland_dialog_parent(win).is_some() {
            return vec![WindowType::Dialog];
        }
        let title = state.window_title.get(&win).map_or("", String::as_str);
        let app_id = state.window_app_id.get(&win).map_or("", String::as_str);
        // Auto-hidden shell panels and their edge sensors remain docks even
        // when they deliberately reserve no exclusive zone.
        if let Some(info) = state.window_layer_info.get(&win)
            && (info.exclusive_zone != 0
                || title.starts_with("jwm-shell-")
                || app_id.starts_with("jwm-shell-"))
        {
            return vec![WindowType::Dock];
        }
        let cfg = crate::config::CONFIG.load();
        let bar_name = cfg.status_bar_name();
        if !bar_name.is_empty() && (title == bar_name || app_id == bar_name) {
            return vec![WindowType::Dock];
        }
        vec![WindowType::Normal]
    }

    fn get_layer_surface_info(&self, win: WindowId) -> Option<LayerSurfaceInfo> {
        self.state.borrow().window_layer_info.get(&win).copied()
    }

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

    fn transient_for(&self, win: WindowId) -> Option<WindowId> {
        let state = self.state.borrow();
        if let Some(parent) = state.toplevels.get(&win).and_then(|toplevel| toplevel.parent()) {
            state.surface_to_window.get(&parent.id()).copied()
        } else {
            state.xwayland_dialog_parent(win)
        }
    }

    fn xwayland_dialog_parent(&self, win: WindowId) -> Option<WindowId> {
        self.state.borrow().xwayland_dialog_parent(win)
    }

    fn get_wm_hints(&self, _win: WindowId) -> Option<WmHints> {
        None
    }

    fn set_urgent_hint(&self, _win: WindowId, _urgent: bool) -> Result<(), BackendError> {
        Ok(())
    }

    fn fetch_normal_hints(&self, _win: WindowId) -> Result<Option<NormalHints>, BackendError> {
        Ok(None)
    }

    fn set_window_strut_top(
        &self,
        _win: WindowId,
        _top: u32,
        _start_x: u32,
        _end_x: u32,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    fn set_window_type_dock(&self, _win: WindowId) -> Result<(), BackendError> {
        Ok(())
    }

    fn clear_window_strut(&self, _win: WindowId) -> Result<(), BackendError> {
        Ok(())
    }

    fn get_wm_state(&self, _win: WindowId) -> Result<i64, BackendError> {
        Ok(1)
    }

    fn set_wm_state(&self, _win: WindowId, _state: i64) -> Result<(), BackendError> {
        Ok(())
    }

    fn set_client_info_props(
        &self,
        _win: WindowId,
        _tags: u32,
        _monitor_num: u32,
    ) -> Result<(), BackendError> {
        Ok(())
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
