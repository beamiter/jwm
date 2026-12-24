//! Apply WM stacking decisions to both Wayland hit testing and the XWM.
//! A stacking-only change must not schedule a new xdg size configure.

use super::state::JwmWaylandState;
use crate::backend::api::{Geometry, StackMode, WindowChanges};
use crate::backend::common_define::WindowId;
use crate::backend::error::BackendError;

fn overlaps(a: Geometry, b: Geometry) -> bool {
    // Stored positions are client origins. Use the outer rectangles and
    // widen before arithmetic so even hostile hints cannot wrap a bound.
    let bounds = |g: Geometry| {
        let x = i64::from(g.x);
        let y = i64::from(g.y);
        let border = i64::from(g.border);
        (
            x - border,
            y - border,
            x + i64::from(g.w) + border,
            y + i64::from(g.h) + border,
        )
    };
    let (al, at, ar, ab) = bounds(a);
    let (bl, bt, br, bb) = bounds(b);
    al < br && bl < ar && at < bb && bt < ab
}

impl JwmWaylandState {
    /// Translate both root frame XIDs and client XIDs to policy IDs. A
    /// vanished sibling must never turn a relative restack into a global one.
    pub(crate) fn set_xwayland_reorder(
        &self,
        win: WindowId,
        reorder: smithay::xwayland::xwm::Reorder,
        changes: &mut WindowChanges,
    ) -> u16 {
        use crate::backend::common_define::ConfigWindowBits;
        use smithay::xwayland::xwm::Reorder;
        let (mode, sibling) = match reorder {
            Reorder::Top => (StackMode::Above, None),
            Reorder::Bottom => (StackMode::Below, None),
            Reorder::Above(xid) => (StackMode::Above, Some(xid)),
            Reorder::Below(xid) => (StackMode::Below, Some(xid)),
        };
        let mut mask = ConfigWindowBits::STACK_MODE;
        if let Some(xid) = sibling {
            let Some(target) = self
                .x11_surface_to_window
                .get(&xid)
                .copied()
                .or_else(|| {
                    self.x11_surfaces
                        .iter()
                        .find_map(|(&id, x11)| (x11.mapped_window_id() == Some(xid)).then_some(id))
                })
                .filter(|target| *target != win)
            else {
                return 0;
            };
            changes.sibling = Some(target);
            mask |= ConfigWindowBits::SIBLING;
        }
        changes.stack_mode = Some(mode);
        mask.bits()
    }

    /// Align the XWM's bottom-to-top subsequence in one server transaction.
    /// Native surfaces have no XID. Do not disturb override-redirect menus.
    fn commit_stack(&mut self, next: Vec<WindowId>) -> Result<(), BackendError> {
        if next == self.window_stack {
            return Ok(());
        }
        if !self.x11_surfaces.is_empty() {
            let managed = |win: &WindowId| {
                self.x11_surfaces
                    .get(win)
                    .filter(|x| !x.is_override_redirect())
            };
            let mut order = next.iter().filter_map(managed);
            if !order
                .clone()
                .eq(self.window_stack.iter().filter_map(managed))
            {
                let xwm = self.x11_wm.as_mut().ok_or_else(|| {
                    BackendError::Message(
                        "XWayland surface has no active X11 window manager".into(),
                    )
                })?;
                // Smithay moves each out-of-order entry ABOVE its predecessor.
                xwm.update_stacking_order_upwards(&mut order)
                    .map_err(|error| BackendError::Other(Box::new(error)))?;
            }
        }
        self.window_stack = next;
        self.invalidate_presentation_generation();
        self.needs_redraw = true;
        Ok(())
    }

    /// Same result as raising the bottom entry and placing each following
    /// entry just above its predecessor. Retired windows are ignored.
    pub(crate) fn restack_policy_windows(
        &mut self,
        ordered: &[WindowId],
    ) -> Result<(), BackendError> {
        if let Some(next) = crate::backend::api::restacked_order(&self.window_stack, ordered) {
            self.commit_stack(next)?;
        }
        Ok(())
    }

    fn move_in_stack(
        &mut self,
        win: WindowId,
        sibling: Option<WindowId>,
        mode: StackMode,
    ) -> Result<(), BackendError> {
        let Some(index) = self.window_stack.iter().position(|&id| id == win) else {
            return Ok(());
        };
        if sibling == Some(win) || sibling.is_some_and(|id| !self.window_stack.contains(&id)) {
            return Ok(());
        }
        let mut next = self.window_stack.clone();
        next.remove(index);
        let position = match mode {
            StackMode::Above | StackMode::Below => {
                let above = mode == StackMode::Above;
                sibling
                    .and_then(|s| next.iter().position(|&id| id == s))
                    .map(|i| i + usize::from(above))
                    .unwrap_or(if above { next.len() } else { 0 })
            }
            StackMode::TopIf | StackMode::BottomIf | StackMode::Opposite => {
                let Some(&geometry) = self.window_geometry.get(&win) else {
                    return Ok(());
                };
                if !self.mapped_windows.contains(&win) {
                    return Ok(());
                }
                let obscures = |other: &WindowId| {
                    sibling.is_none_or(|s| s == *other)
                        && self.mapped_windows.contains(other)
                        && self
                            .window_geometry
                            .get(other)
                            .is_some_and(|&g| overlaps(geometry, g))
                };
                if mode != StackMode::BottomIf && next[index..].iter().any(obscures) {
                    next.len()
                } else if mode != StackMode::TopIf && next[..index].iter().any(obscures) {
                    0
                } else {
                    return Ok(());
                }
            }
        };
        next.insert(position, win);
        self.commit_stack(next)
    }

    pub(crate) fn apply_policy_changes(
        &mut self,
        win: WindowId,
        changes: WindowChanges,
        force: bool,
    ) -> Result<(), BackendError> {
        if changes.x.is_some()
            || changes.y.is_some()
            || changes.width.is_some()
            || changes.height.is_some()
            || changes.border_width.is_some()
        {
            let current = self.window_geometry.get(&win).copied().unwrap_or_default();
            let border = current.border as i32;
            let geometry = Geometry {
                x: changes
                    .x
                    .unwrap_or_else(|| current.x.saturating_sub(border)),
                y: changes
                    .y
                    .unwrap_or_else(|| current.y.saturating_sub(border)),
                w: changes.width.unwrap_or(current.w),
                h: changes.height.unwrap_or(current.h),
                border: changes.border_width.unwrap_or(current.border),
            };
            self.configure_policy_window(win, geometry, force);
        }
        if let Some(mode) = changes.stack_mode {
            self.move_in_stack(win, changes.sibling, mode)?;
        }
        Ok(())
    }
}
