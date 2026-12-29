//! A single return position per snapped floating window. Track the actual
//! constrained result, since size increments can leave gaps at the edges.
use super::assist::live_rect;
use crate::backend::api::{Backend, MaximizeAxes};
use crate::backend::common_define::WindowId;
use crate::core::maximize::MaximizeOrigin;
use crate::core::models::{ClientKey, MonitorKey};
use crate::core::types::Rect;
use crate::jwm::{Jwm, WMArgEnum};
use std::collections::HashMap;

pub(crate) type SnapReturns = HashMap<ClientKey, SnapReturn>;

#[derive(Debug, Clone, Copy)]
pub(crate) struct SnapReturn {
    window: WindowId,
    monitor: MonitorKey,
    origin: Rect,
    target: Rect,
}

impl Jwm {
    /// The destination work area already supplied the origin. The ordinary
    /// resize path clamps to the client's *source* monitor, which it still
    /// owns until the backend settles a cross-screen drop.
    pub(super) fn configure_snap_geometry(
        &mut self,
        backend: &mut dyn Backend,
        key: ClientKey,
        mut rect: Rect,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.apply_size_hints_constraints(backend, key, &mut rect.w, &mut rect.h)?;
        let old = self.state.clients[key].geometry.clone();
        if let Err(error) = self.resizeclient(backend, key, rect.x, rect.y, rect.w, rect.h) {
            self.state.clients[key].geometry = old;
            self.animations.remove(key);
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn save_snap_geometry(&mut self, key: ClientKey) {
        if let Some(client) = self.state.clients.get_mut(key) {
            let g = &mut client.geometry;
            (g.floating_x, g.floating_y, g.floating_w, g.floating_h) = (g.x, g.y, g.w, g.h);
        }
    }

    pub(crate) fn remember_float_snap(&mut self, key: ClientKey, source: MonitorKey, before: Rect) {
        let previous = self.features.snap_returns.remove(&key);
        let Some(client) = self.state.clients.get(key) else {
            return;
        };
        let Some(monitor) = client.mon else { return };
        if !client.state.is_floating
            || client.state.is_pip
            || client.state.is_fullscreen
            || client.state.is_maximize_realized()
            || before.w <= 0
            || before.h <= 0
        {
            return;
        }
        let window = client.win;
        let target = live_rect(client);
        // Left -> Right -> third is one positioning operation. A manual
        // move in between makes the new starting rectangle authoritative.
        let origin = previous
            .filter(|old| old.window == window && old.monitor == source && old.target == before)
            .map_or(before, |old| old.origin);
        // A pointer drop can already have transferred the window. Preserve
        // its free position relative to the work area on the receiving screen.
        let origin = if source == monitor {
            origin
        } else {
            let (Some(from), Some(to)) = (
                self.maximize_work_area(source),
                self.maximize_work_area(monitor),
            ) else {
                return;
            };
            crate::jwm::monitor::translate_and_clamp_restore_rect(
                origin,
                Some(from),
                to,
                client.geometry.border_w,
            )
        };
        if origin != target {
            self.features.snap_returns.insert(
                key,
                SnapReturn {
                    window,
                    monitor,
                    origin,
                    target,
                },
            );
        }
    }

    /// Restore a real maximize first, or undo an independent floating snap.
    /// Never zoom an ordinary window or disturb a confirmed pair.
    pub(crate) fn restore_snap(
        &mut self,
        backend: &mut dyn Backend,
        _arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(mon) = self.state.sel_mon else {
            return Ok(());
        };
        let Some(key) = self.get_selected_client_key() else {
            return Ok(());
        };
        let Some(client) = self.state.clients.get(key) else {
            return Ok(());
        };
        if client.mon != Some(mon)
            || !client.state.is_floating
            || client.state.is_fullscreen
            || client.state.is_pip
            || !self.is_application_focus_eligible(key)
            || !self.is_client_visible_on_monitor(key, mon)
            || backend.compositor_session_locked()
            || self.monitor_key_is_locked(mon)
            || self.grab_holding_mode_on_screen().is_some()
            || self.features.peek_active
            || self.drag_ctl.is_some()
            || self.tab_drag.is_some()
            || self.wallpaper_drag.is_some()
            || self
                .snap_pair_current(backend)
                .is_some_and(|p| p.members().contains(&key))
        {
            return Ok(());
        }
        if client.state.is_maximize_realized() {
            self.set_client_maximized(backend, key, MaximizeAxes::NONE, MaximizeOrigin::User)?;
            return Ok(());
        }
        let Some(saved) = self.features.snap_returns.get(&key).copied() else {
            return Ok(());
        };
        if saved.window != client.win || saved.monitor != mon || saved.target != live_rect(client) {
            self.features.snap_returns.remove(&key);
            return Ok(());
        }
        let Some(work) = self.maximize_work_area(mon) else {
            return Ok(());
        };
        let rect = crate::jwm::monitor::translate_and_clamp_restore_rect(
            saved.origin,
            None,
            work,
            client.geometry.border_w,
        );
        self.configure_snap_geometry(backend, key, rect)?;
        self.features.snap_returns.remove(&key);
        self.snap_restore_guards.remove(&key);
        self.save_snap_geometry(key);
        self.sync_floating_restore_property(backend, key);
        self.remember_scratchpad_size(key);
        self.broadcast_window_state_ipc(backend, key);
        Ok(())
    }
}
