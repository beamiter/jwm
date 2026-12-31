//! 事件分发器模块
//!
//! 这个模块包含 WMController 和 EventHandler trait 的实现，
//! 负责分发所有来自 Backend 的事件到对应的处理函数

use crate::backend::api::{
    Backend, BackendEvent, EventHandler, ExposeNavDirection, HitTarget, InteractionAction,
    MaximizeAxes, NetWmAction, NetWmState, PropertyKind, ResizeEdge, SearchScope, SystemUiButton,
    SystemUiButtonState, WindowChanges,
};
use crate::backend::common_define::{KeySym, Mods, OutputId, WindowId, keys};
use crate::backend::error::BackendError;
use crate::config::{BackendFamily, CONFIG, ClientMoveResize, get_backend_family};
use crate::core::animation::AnimationKind;
use crate::core::controller::{PointerPressDisposition, WMController};
use crate::core::models::ClientKey;
use crate::jwm::Jwm;
use crate::jwm::features::CaptureTarget;
use crate::jwm::mouse_handler::DragMode;
use crate::jwm::statusbar::StatusBarBuilder;
use crate::jwm::types::WMArgEnum;
use log::{debug, error, info};
use std::sync::atomic::Ordering;

/// Wakeup pacing for the panels that animate on their own, roughly one frame
/// at 60 Hz.
const FRAME_INTERVAL: std::time::Duration = std::time::Duration::from_millis(16);
const PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
const PING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn audio_recording_maintenance_interval(
    active: bool,
    finalizing: bool,
) -> Option<std::time::Duration> {
    if finalizing {
        Some(FRAME_INTERVAL)
    } else if active {
        Some(std::time::Duration::from_secs(1))
    } else {
        None
    }
}

fn min_optional_duration(
    left: Option<std::time::Duration>,
    right: Option<std::time::Duration>,
) -> Option<std::time::Duration> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

fn ping_schedule_next_wakeup(
    last_ping: Option<std::time::Instant>,
    has_target: bool,
    pending: impl IntoIterator<Item = std::time::Instant>,
    now: std::time::Instant,
) -> Option<std::time::Duration> {
    let send = has_target.then(|| {
        last_ping.map_or(std::time::Duration::ZERO, |last| {
            PING_INTERVAL.saturating_sub(now.saturating_duration_since(last))
        })
    });
    let timeout = pending
        .into_iter()
        .map(|sent| PING_TIMEOUT.saturating_sub(now.saturating_duration_since(sent)))
        .min();
    min_optional_duration(send, timeout)
}

/// How far past the wall-clock minute boundary the lock-screen clock wakeup
/// lands: a timer may fire a hair early, and landing exactly on :00.000 risks
/// recomputing the minute that is still ending and scheduling a second wake a
/// second later.
const LOCK_SCREEN_CLOCK_MARGIN: std::time::Duration = std::time::Duration::from_millis(250);

/// The next moment the lock screen's clock row must repaint: the upcoming
/// wall-clock minute boundary plus the margin. Unlike the other maintenance
/// terms this is a wall-clock deadline, so it reads `SystemTime` rather than
/// the loop's `Instant`. `None` while the lock screen is not up — the minute
/// wakeups stop with it.
fn lock_screen_clock_wakeup(
    locked: bool,
    now: std::time::SystemTime,
) -> Option<std::time::Duration> {
    if !locked {
        return None;
    }
    let seconds_into_minute = now.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() % 60;
    Some(std::time::Duration::from_secs(60 - seconds_into_minute) + LOCK_SCREEN_CLOCK_MARGIN)
}

fn requested_hidden_state(action: NetWmAction, currently_hidden: bool) -> bool {
    match action {
        NetWmAction::Add => true,
        NetWmAction::Remove => false,
        NetWmAction::Toggle => !currently_hidden,
    }
}

/// Apply a taskbar/pager request without letting a de-minimized client remain
/// parked on an inactive tag. A repeated "not minimized" request for an
/// already-visible client is deliberately only a protocol repair; it must not
/// steal focus.
fn apply_external_minimized_request(
    wm: &mut Jwm,
    backend: &mut dyn Backend,
    client_key: ClientKey,
    win: WindowId,
    minimized: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let was_hidden = wm
        .state
        .clients
        .get(client_key)
        .is_some_and(|client| client.state.is_hidden);
    if !minimized && was_hidden {
        let _revealed = wm.reveal_and_focus(backend, win)?;
    } else {
        let _changed = wm.set_client_minimized(backend, client_key, minimized)?;
    }
    Ok(())
}

fn publish_stacking_flags(
    backend: &dyn Backend,
    win: WindowId,
    above: bool,
    below: bool,
) -> Result<(), BackendError> {
    // Clear the opposing atom before enabling a layer so clients never
    // observe an accepted Above+Below combination during the transition.
    let updates = if above {
        [(NetWmState::Below, below), (NetWmState::Above, above)]
    } else {
        [(NetWmState::Above, above), (NetWmState::Below, below)]
    };
    for (flag, on) in updates {
        backend
            .property_ops()
            .set_net_wm_state_flag(win, flag, on)?;
    }
    Ok(())
}

pub(crate) fn apply_external_stacking_request(
    wm: &mut Jwm,
    backend: &mut dyn Backend,
    client_key: ClientKey,
    action: NetWmAction,
    flag: NetWmState,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(client) = wm.state.clients.get(client_key) else {
        return Ok(());
    };
    let (win, monitor) = (client.win, client.mon);
    let previous = (client.state.is_above, client.state.is_below);
    let current = if flag == NetWmState::Above {
        previous.0
    } else {
        previous.1
    };
    let on = match action {
        NetWmAction::Add => true,
        NetWmAction::Remove => false,
        NetWmAction::Toggle => !current,
    };
    let next = if flag == NetWmState::Above {
        (on, !on && previous.1)
    } else {
        (!on && previous.0, on)
    };

    if let Err(error) = publish_stacking_flags(backend, win, next.0, next.1) {
        if let Err(rollback) = publish_stacking_flags(backend, win, previous.0, previous.1) {
            log::warn!("could not restore stacking properties for {win:?}: {rollback}");
        }
        return Err(error.into());
    }
    if let Some(client) = wm.state.clients.get_mut(client_key) {
        (client.state.is_above, client.state.is_below) = next;
    }
    if let Some(monitor) = monitor {
        if let Err(error) = wm.restack(backend, Some(monitor)) {
            if let Some(client) = wm.state.clients.get_mut(client_key) {
                (client.state.is_above, client.state.is_below) = previous;
            }
            if let Err(rollback) = publish_stacking_flags(backend, win, previous.0, previous.1) {
                log::warn!("could not restore stacking properties for {win:?}: {rollback}");
            }
            // A failed backend call may have partially raised the windows;
            // the old cached order is no longer evidence of physical order.
            wm.last_stacking.remove(monitor);
            if let Err(rollback) = wm.restack(backend, Some(monitor)) {
                log::warn!("could not restore stacking order for {win:?}: {rollback}");
            }
            return Err(error);
        }
    }
    if previous != next {
        wm.broadcast_window_state_ipc(backend, client_key);
        if let Some(mk) = monitor {
            wm.broadcast_monitor_bar_ipc(backend, mk);
        }
    }
    Ok(())
}

fn requested_attention_state(action: NetWmAction, currently_requested: bool) -> bool {
    match action {
        NetWmAction::Add => true,
        NetWmAction::Remove => false,
        NetWmAction::Toggle => !currently_requested,
    }
}

/// The `_NET_WM_STATE_DEMANDS_ATTENTION` flag a request leaves behind: what
/// the client asked for, except that a window that already has the user's
/// attention (it is focused) or asks under Do Not Disturb gets none. That is
/// the suppression `updatewmhints` applies to the ICCCM urgency hint, and
/// EWMH has the WM clear the state once the window got attention.
fn attention_request_outcome(
    action: NetWmAction,
    currently_requested: bool,
    is_focused: bool,
    do_not_disturb: bool,
) -> bool {
    requested_attention_state(action, currently_requested) && !is_focused && !do_not_disturb
}

/// Whether policy, not the client, owns a window's rectangle: fullscreen
/// fills its output, PiP sits in its corner with the return rectangle in
/// `floating_*`, and a minimized or tag-hidden window is parked off screen
/// with its visible rectangle in a restore slot. A client-chosen rectangle
/// reported for such a window must not be adopted into the model.
fn configured_geometry_is_policy_owned(client: &crate::core::models::WMClient) -> bool {
    client.state.is_fullscreen
        || client.state.is_pip
        || client.state.is_hidden
        || client.geometry.hidden_x.is_some()
}

fn sync_configured_client_geometry(
    wm: &mut Jwm,
    backend: &mut dyn Backend,
    win: WindowId,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) {
    let Some(client_key) = wm.wintoclient(win) else {
        return;
    };

    let width_i = i32::try_from(width).unwrap_or(i32::MAX);
    let height_i = i32::try_from(height).unwrap_or(i32::MAX);
    // A queued first native size commit can still carry the pre-anchor
    // coordinates. After anchor placement only JWM moves this xdg child.
    let (x, y) = wm
        .state
        .clients
        .get(client_key)
        .filter(|client| client.state.native_dialog_anchor_applied)
        .map_or((x, y), |client| (client.geometry.x, client.geometry.y));

    let refused = {
        let Some(client) = wm.state.clients.get(client_key) else {
            return;
        };

        // A realized maximize owns both the live rectangle and the restore
        // slot. A late commit that still carries the pre-maximize buffer size
        // must neither pull the window out of its work-area fill nor
        // overwrite floating_* (the restore rectangle) with that stale size.
        // The backend already answers such a request with JWM's rectangle,
        // so there is nothing to push back here.
        if client.state.is_maximize_realized() {
            return;
        }

        if client.geometry.x == x
            && client.geometry.y == y
            && client.geometry.w == width_i
            && client.geometry.h == height_i
        {
            return;
        }

        // These reports are client-initiated (an XWayland ConfigureRequest
        // the backend granted, a dialog committing its own size). For a
        // window whose rectangle policy owns, adopting one would shrink a
        // fullscreen window in the model, overwrite PiP's return rectangle
        // or pull a parked window on screen. Keep the model and push its
        // rectangle back, as the X11 path refuses such requests outright.
        let refused = configured_geometry_is_policy_owned(client);
        if refused {
            info!(
                "[wayland_configure_sync] win={:?} refused {}x{}+{}+{}; keeping {}x{}+{}+{}",
                win,
                width,
                height,
                x,
                y,
                client.geometry.w,
                client.geometry.h,
                client.geometry.x,
                client.geometry.y
            );
        }
        refused
    };
    if refused {
        if let Err(error) = wm.configure_client(backend, client_key) {
            log::warn!("[wayland_configure_sync] could not reassert {win:?}: {error}");
        }
        return;
    }

    {
        let Some(client) = wm.state.clients.get_mut(client_key) else {
            return;
        };

        info!(
            "[wayland_configure_sync] win={:?} {}x{}+{}+{} -> {}x{}+{}+{}",
            win,
            client.geometry.w,
            client.geometry.h,
            client.geometry.x,
            client.geometry.y,
            width,
            height,
            x,
            y
        );

        client.geometry.x = x;
        client.geometry.y = y;
        client.geometry.w = width_i;
        client.geometry.h = height_i;

        if client.state.is_floating {
            client.geometry.floating_x = x;
            client.geometry.floating_y = y;
            client.geometry.floating_w = width_i;
            client.geometry.floating_h = height_i;
        }
    }

    if wm
        .animations
        .active
        .get(&client_key)
        .is_some_and(|anim| anim.kind == AnimationKind::Appear)
    {
        info!("[wayland_configure_sync] cancel stale appear animation win={win:?}");
        wm.animations.remove(client_key);
    }

    // Layer-shell controls its own position. This commit may be the
    // panel's first nonzero size, or a move caused by another exclusive
    // surface. configurenotify sees the new rectangle as already synced.
    if let Some(client) = wm.state.clients.get(client_key)
        && client
            .state
            .dock_layer_info
            .is_some_and(|layer| layer.exclusive_zone > 0 && layer.exclusive_edge.is_some())
    {
        wm.arrange(backend, client.mon);
    }
}

// =================================================================================
// WMController trait 实现 - 事件处理器接口
// =================================================================================
impl WMController for Jwm {
    // === 硬件与输出 ===
    fn on_output_added(
        &mut self,
        backend: &mut dyn Backend,
        info: crate::backend::api::OutputInfo,
    ) {
        if let Err(e) = self.handle_output_added(backend, info) {
            error!("Error handling OutputAdded: {:?}", e);
        }
        self.reconcile_external_struts_after_topology_change(backend);
        self.reconcile_overview_output(backend);
    }

    fn on_output_removed(&mut self, backend: &mut dyn Backend, id: OutputId) {
        if let Err(e) = self.handle_output_removed(backend, id) {
            error!("Error handling OutputRemoved: {:?}", e);
        }
        self.reconcile_external_struts_after_topology_change(backend);
        self.reconcile_overview_output(backend);
    }

    fn on_output_changed(
        &mut self,
        backend: &mut dyn Backend,
        info: crate::backend::api::OutputInfo,
    ) {
        if let Err(e) = self.handle_output_changed(backend, info) {
            error!("Error handling OutputChanged: {:?}", e);
        }
        self.reconcile_external_struts_after_topology_change(backend);
        self.reconcile_overview_output(backend);
    }

    fn on_screen_layout_changed(&mut self, backend: &mut dyn Backend) {
        info!("[WMController] Screen Layout Changed (Hotplug detected), refreshing geometry...");
        if self.updategeom(backend) {
            self.reconcile_external_struts_after_topology_change(backend);
            self.reconcile_overview_output(backend);
            if let Err(e) = self.handle_screen_geometry_change(backend) {
                error!("Error handling ScreenLayoutChanged: {:?}", e);
            }
        }
        // Wayland output scale can change without moving or resizing the
        // physical monitor rectangle, so updategeom() can report no change.
        // Re-publish any active unlocked card panel before the next pointer
        // event uses its old layout: this also covers restoring the output to 1×.
        if self.features.system_ui.uses_output_scale() {
            self.sync_system_ui(backend);
        }
    }

    fn on_child_process_exited(&mut self, backend: &mut dyn Backend) {
        debug!("Received SIGCHLD, polling JWM-owned children...");
        // SIGCHLD is only a latency optimization on backends that expose it.
        // Bypass the one-second backend-neutral insurance poll so failed
        // scratchpad launches release their pending-name gate immediately.
        self.reap_transient_children_immediately();
        self.poll_secondary_bar_children(backend, std::time::Instant::now(), true);
    }

    // === 窗口生命周期 ===
    fn on_map_request(&mut self, backend: &mut dyn Backend, win: WindowId) {
        if let Err(e) = self.maprequest(backend, win) {
            error!("Error handling MapRequest for {:?}: {:?}", win, e);
        }
    }

    fn on_unmap_notify(&mut self, backend: &mut dyn Backend, win: WindowId, from_configure: bool) {
        if let Some(key) = self.wintoclient(win) {
            self.remote_resize_grants.revoke_client(key);
        }
        self.override_redirect_windows.remove(&win);
        self.or_window_geometries.remove(&win);
        if backend.capabilities().supports_client_list && self.wintoclient(win).is_none() {
            self.remove_strut_on_unmanage(backend, win);
        }
        if let Err(e) = self.unmapnotify(backend, win, from_configure) {
            error!("Error handling UnmapNotify for {:?}: {:?}", win, e);
        }
        self.expose_window_withdrawn(win);
    }

    fn on_destroy_notify(&mut self, backend: &mut dyn Backend, win: WindowId) {
        if let Some(key) = self.wintoclient(win) {
            self.remote_resize_grants.revoke_client(key);
        }
        self.override_redirect_windows.remove(&win);
        self.or_window_geometries.remove(&win);
        if let Err(e) = self.destroynotify(backend, win) {
            error!("Error handling DestroyNotify for {:?}: {:?}", win, e);
        }
        self.expose_window_withdrawn(win);
    }

    fn on_window_configured(
        &mut self,
        backend: &mut dyn Backend,
        win: WindowId,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    ) {
        if get_backend_family() == BackendFamily::Wayland {
            self.place_native_dialog_at_first_commit(backend, win, width, height);
            sync_configured_client_geometry(self, backend, win, x, y, width, height);
        }

        // A panel can cross outputs without changing its strut property. Do
        // this before OR-event coalescing so every physical host transition
        // updates legacy whole-screen strut attribution.
        if self.refresh_external_strut_host_from_geometry(backend, win, x, y, width, height) {
            info!("[strut] Rehosted external strut for {win:?} after ConfigureNotify");
            self.apply_strut_reservations();
            self.arrange(backend, None);
            self.broadcast_monitor_bar_all_monitors(backend);
        }

        // Keep the OR geometry cache up to date so build_compositor_scene
        // doesn't need a synchronous GetGeometry round-trip per frame.
        if self.override_redirect_windows.contains(&win) {
            // Always update the cache with the latest geometry
            // This prevents flicker from stale geometry during coalescing window
            let new_geom = (x, y, width, height);
            if let Some(&old) = self.or_window_geometries.get(&win) {
                if old != new_geom {
                    info!(
                        "[or_geom_update] win={:?} ({},{} {}x{}) -> ({},{} {}x{})",
                        win, old.0, old.1, old.2, old.3, x, y, width, height
                    );
                }
            }
            self.or_window_geometries.insert(win, new_geom);

            // Use event coalescer to rate-limit downstream processing (configurenotify)
            // but always update cache above to keep compositor in sync
            if self
                .event_coalescer
                .coalesce_geometry(x, y, width, height)
                .is_none()
            {
                // Event was coalesced (rate-limited), skip downstream processing
                return;
            }
        }
        let root_configured = backend.root_window() == Some(win);
        if let Err(e) = self.configurenotify(backend, win, x, y, width, height) {
            error!("Error handling ConfigureNotify: {:?}", e);
        }
        if root_configured {
            self.reconcile_external_struts_after_topology_change(backend);
        }
    }

    fn on_mapping_notify(&mut self, backend: &mut dyn Backend) {
        self.trace_terminal_focus("mapping-refresh-begin", None, 0);
        backend.key_ops_mut().clear_cache();
        if let Err(e) = self.grabkeys(backend) {
            self.trace_terminal_focus("mapping-refresh-error", None, 0);
            error!("Error refreshing keys on MappingNotify: {:?}", e);
        }
        // The focused client's ClkClientWin button grabs resolved NumLock to
        // the modifier bit it had when focus arrived. A mapping change can
        // move Num_Lock to another bit, and those passive grabs would then
        // miss every click made with NumLock on until focus moved away and
        // back. Unfocused clients hold AnyButton/AnyModifier grabs, which do
        // not depend on NumLock, so only the selected client is regrabbed.
        if let Some(client_key) = self.get_selected_client_key() {
            self.grabbuttons(backend, client_key, true);
        }
        self.trace_terminal_focus("mapping-refresh-complete", None, 0);
    }

    // === 输入事件 ===
    fn on_key_press(
        &mut self,
        backend: &mut dyn Backend,
        keycode: u8,
        mods: u16,
        _time: u32,
        repeat: bool,
    ) {
        if self.features.pair_input.menu_open() {
            self.pair_menu_key(backend, keycode, mods, repeat);
            return;
        }
        if self.features.pair_input.dragging() {
            if backend.key_ops_mut().keysym_from_keycode(keycode).ok() == Some(keys::KEY_Escape) {
                self.cancel_pair_drag(backend);
            }
            return;
        }
        let debug_keys = std::env::var("JWM_DEBUG_KEYS")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);

        if debug_keys {
            let keysym = backend
                .key_ops_mut()
                .keysym_from_keycode(keycode)
                .unwrap_or(0);
            let mods_clean = backend.key_ops().clean_mods(mods);
            info!(
                "[key] keycode={} keysym=0x{:x} mods_raw=0x{:x} mods_clean=0x{:x}",
                keycode,
                keysym,
                mods,
                mods_clean.bits()
            );
        }
        let precision_move = self.drag_ctl.as_ref().is_some_and(|ctl| {
            ctl.activated && matches!(ctl.mode, DragMode::MoveFloat | DragMode::ClientMove)
        });
        if precision_move
            && matches!(
                backend.key_ops_mut().keysym_from_keycode(keycode).ok(),
                Some(keys::KEY_Shift_L | keys::KEY_Shift_R)
            )
        {
            let snap_mods = backend.key_ops().clean_mods(mods) | Mods::SHIFT;
            self.refresh_precision_snap_preview(backend, snap_mods);
        }
        if let Err(e) = self.on_key_press_internal_with_repeat(backend, keycode, mods, repeat) {
            error!("Error handling KeyPress: {:?}", e);
        }
    }

    fn on_key_release(
        &mut self,
        backend: &mut dyn Backend,
        keycode: u8,
        state_after: Option<u16>,
        _time: u32,
    ) {
        if self.features.pair_input.menu_open() {
            self.pair_menu_key_up(backend, keycode);
            return;
        }
        let precision_move = self.drag_ctl.as_ref().is_some_and(|ctl| {
            ctl.activated && matches!(ctl.mode, DragMode::MoveFloat | DragMode::ClientMove)
        });
        if precision_move
            && matches!(
                backend.key_ops_mut().keysym_from_keycode(keycode).ok(),
                Some(keys::KEY_Shift_L | keys::KEY_Shift_R)
            )
        {
            let mask = state_after.or_else(|| {
                backend
                    .input_ops()
                    .query_pointer_root()
                    .ok()
                    .map(|(_, _, mask, _)| mask)
            });
            let mods = mask
                .map(|mask| backend.key_ops().clean_mods(mask))
                .unwrap_or_else(Mods::empty);
            self.refresh_precision_snap_preview(backend, mods);
        }
        // Keep X11's grab through the physical release of the Escape
        // which closes a workspace overview.
        if self.release_tags_overview_escape(backend, keycode) {
            return;
        }
        if let Some((held, owner)) = self.features.system_ui_escape {
            if self.features.system_ui.escape_release_owner() != Some(owner) {
                self.features.system_ui_escape = None;
            } else if held == keycode {
                // Classic X11 repeat pairs release and press while still down.
                if !backend.key_ops().modal_key_still_down(keycode) {
                    self.close_system_ui(backend);
                }
                return;
            }
        }
        if self.switcher_decision_release(backend, keycode) {
            return;
        }
        if self.release_expose_key(backend, keycode) {
            return;
        }
        // The window switcher commits when the modifier which started its
        // gesture is released.
        if !self.features.system_ui.is_window_switcher() {
            return;
        }
        let Ok(keysym) = backend.key_ops_mut().keysym_from_keycode(keycode) else {
            return;
        };
        // Use the mask captured with the release when available; a later
        // Wayland event may already have changed the seat state. For X11,
        // query the live mask only when this release could end the gesture.
        let held = self.features.window_switcher_mods;
        let commits = crate::jwm::features::switcher::release_commits(held, keysym, || {
            let mask = state_after.or_else(|| {
                let (_, _, mask, _) = backend.input_ops().query_pointer_root().ok()?;
                Some(mask)
            })?;
            Some(
                backend.key_ops().clean_mods(mask)
                    & crate::jwm::features::switcher::release_commit_mods(),
            )
        });
        if commits && !self.cancel_switcher_app_press(backend) {
            if let Err(e) = self.commit_window_switcher(backend) {
                error!(
                    "Error committing window switcher on modifier release: {:?}",
                    e
                );
            }
        }
    }

    fn on_button_press(
        &mut self,
        backend: &mut dyn Backend,
        target: HitTarget,
        state: u16,
        detail: u8,
        time: u32,
    ) {
        self.features.system_ui_escape = None;
        let disposition = self.dispatch_pointer_press(backend, target, state, detail, time);
        // Resolve a synchronous focus grab exactly once, including
        // consumed/error/early-return paths. A second thaw after a
        // replay could affect another queued passive grab.
        let mode = match disposition {
            PointerPressDisposition::Consumed => crate::backend::api::AllowMode::AsyncPointer,
            PointerPressDisposition::Replay => crate::backend::api::AllowMode::ReplayPointer,
        };
        let _ = backend.input_ops().allow_events(mode, time);
    }

    fn on_button_release(
        &mut self,
        backend: &mut dyn Backend,
        _target: HitTarget,
        detail: u8,
        time: u32,
    ) {
        if self.features.pair_input.menu_open() {
            self.pair_menu_button(backend, detail, false);
            return;
        }
        if self.release_pair_drag(backend, detail, time) {
            return;
        }
        if self.wallpaper_drag.is_some() {
            self.release_wallpaper_drag(backend, detail);
            return;
        }
        if self.consume_extra_tab_button(detail) {
            return;
        }
        if detail == 1 && self.features.system_ui.query_drag_anchor().is_some() {
            let (x, y) = self.last_mouse_root;
            let hit = backend.compositor_system_ui_hit_test(x, y);
            self.update_query_drag(backend, hit);
            self.features.system_ui.end_query_drag();
            return;
        }
        // Retire the left drag before a modal can swallow its release.
        let tab_drag = self.tab_drag.take();
        // A modal can consume this release before the ordinary grab path.
        // Cancel only the layout-owned resize first; never leave its snapshot
        // armed for an unrelated later release.
        if matches!(
            self.drag_ctl.map(|c| c.mode),
            Some(DragMode::ResizeTiled(_, _))
        ) && (self.features.system_ui.is_active()
            || self.features.screenshot.active
            || self.features.recording.selecting_region
            || self.features.expose_active
            || self.features.annotation_active)
        {
            self.cancel_pointer_drag(backend);
        }
        // A control-center slider drag applies its value live on press and
        // motion, so a release only disarms it. Taken ahead of the early
        // returns for the same reason as the tab drag: a modal entered
        // mid-drag must not leave it armed for a later release.
        let had_glass_rail_drag = self.control_slider_drag.take().is_some_and(|drag| {
            matches!(
                drag.kind,
                crate::jwm::features::ControlKind::Brightness
                    | crate::jwm::features::ControlKind::Volume
            )
        });
        let had_scroll_drag = self.system_ui_scroll_drag_x.take().is_some();
        self.system_ui_scroll_drag_t = None;
        let release_glass_rail = had_glass_rail_drag
            && self.features.system_ui.is_control_center()
            && CONFIG.load().motion_enabled()
            && crate::backend::compositor_common::ui_theme::palette()
                .glass
                .is_some();
        if (had_scroll_drag || release_glass_rail) && self.features.system_ui.is_active() {
            self.sync_system_ui(backend);
        }
        // A wheel or secondary release cannot finish an armed left drag
        // or consume its pending release.
        if self.features.screenshot.active
            && self.features.screenshot.committed
            && detail != 1
            && self.features.screenshot.dragging_crop().is_some()
        {
            return;
        }
        let swallowed_capture_release = self.features.capture.take_swallowed_button_release();
        if self.features.screenshot.scrolling {
            return;
        }
        if self.features.screenshot.active && self.features.screenshot.committed {
            let (x, y) = self.last_mouse_root;
            let (x, y) = (x.round() as i32, y.round() as i32);
            if detail == 1 && self.features.screenshot.dragging_crop().is_some() {
                // A fast press and release may not deliver any motion.
                self.update_screenshot_crop_drag(backend, x, y, true);
            }
            let outside = self
                .features
                .screenshot
                .get_selection_rect()
                .is_none_or(|rect| !rect.contains_point(x, y));
            if self.screenshot_toolbar_contains(self.last_mouse_root.0, self.last_mouse_root.1) {
                self.features.capture.clear_confirm_double_click();
            }
            if self
                .features
                .capture
                .screenshot_confirm_release(time, x, y, outside)
            {
                self.finish_screenshot_select(backend, false);
                return;
            }
        }
        if self.features.overview.active {
            self.release_overview_pointer(backend, detail, time);
            return;
        }
        if swallowed_capture_release {
            return;
        }
        if self.features.expose_active {
            if detail == 1 {
                let (x, y) = self.last_mouse_root;
                if let Err(error) = self.release_expose_press(backend, [x as f32, y as f32]) {
                    error!("Exposé release failed: {error}");
                }
            }
            return;
        }
        if self.release_switcher_pointer(backend, detail) {
            return;
        }
        if self.features.system_ui.is_layout_picker() {
            if detail == 1 {
                let (x, y) = self.last_mouse_root;
                self.release_layout_button(backend, x, y);
            }
            return;
        }
        if self.features.system_ui.is_tags_overview() {
            if self.browsing_workspace_windows() {
                if let Err(err) = self.workspace_cards_pointer(backend, detail, true) {
                    error!("Workspace window release: {err}");
                }
                return;
            }
            // Only the left press can arm the gesture. Wheel and secondary
            // releases are swallowed without settling the held click or drag.
            if detail == 1 {
                // A live pointer query can see motion queued after the release.
                let (x, y) = self.last_mouse_root;
                if let Err(error) = self.release_tags_overview(backend, x, y) {
                    error!("Error handling tags overview release: {error}");
                }
            }
            return;
        }
        if self.features.system_ui.is_active() {
            if detail == 1
                && let Some(origin) = self.features.system_ui_button_down.take()
            {
                // Use the release event's endpoint. A synchronous pointer query
                // can already be looking at the user's next gesture.
                let (x, y) = self.last_mouse_root;
                let end = backend.compositor_system_ui_hit_test(x, y).button();
                backend.compositor_set_system_ui_buttons(Default::default());
                if let Some(target) = origin.release_target(end) {
                    use crate::backend::api::PromptAction;
                    match target {
                        SystemUiButton::Timeline(id, action) => {
                            self.activate_wallpaper_timeline(backend, id, action)
                        }
                        SystemUiButton::Prompt(PromptAction::Submit) => {
                            if self.features.system_ui.is_prompting_wifi_passphrase() {
                                self.join_selected_wifi(backend);
                            }
                        }
                        SystemUiButton::Prompt(PromptAction::Cancel) => {
                            if self.features.system_ui.cancel_wifi_passphrase() {
                                self.sync_system_ui(backend);
                            }
                        }
                        SystemUiButton::CopyClipboard(id, format) => {
                            self.apply_clipboard_action(backend, id, format)
                        }
                        SystemUiButton::Calendar(action) => self.activate_calendar(backend, action),
                        SystemUiButton::SwitcherApp => {
                            if self.toggle_switcher_app() {
                                self.sync_system_ui(backend);
                            }
                        }
                        SystemUiButton::SwitcherGroup => {
                            if self.toggle_switcher_groups() {
                                self.sync_system_ui(backend);
                            }
                        }
                        SystemUiButton::SnapRatio(index) => self.choose_snap_ratio(backend, index),
                        SystemUiButton::MovePin(action) => self.move_launcher_pin(backend, action),
                        SystemUiButton::Meeting(action) => {
                            if self.features.system_ui.adjust_meeting(action, false) {
                                self.sync_system_ui(backend);
                            }
                        }
                        SystemUiButton::Preview(action) => {
                            self.finish_appearance_preview(backend, action)
                        }
                        SystemUiButton::QueryClear
                            if self.features.system_ui.has_search_query() =>
                        {
                            self.clear_system_ui_query();
                            self.sync_system_ui(backend);
                        }
                        SystemUiButton::QueryClear => {
                            if self.features.system_ui.clear_wifi_passphrase() {
                                self.sync_system_ui(backend);
                            }
                        }
                        SystemUiButton::SearchScope(SearchScope::Launcher(scope)) => {
                            self.select_launcher_scope(backend, scope)
                        }
                        SystemUiButton::SearchScope(SearchScope::Wallpaper(scope)) => {
                            self.select_wallpaper_scope(backend, scope)
                        }
                        SystemUiButton::SearchScope(SearchScope::Shortcuts(scope)) => {
                            self.select_shortcut_scope(backend, scope)
                        }
                        SystemUiButton::SearchScope(SearchScope::Appearance(scope)) => {
                            self.select_appearance_scope(backend, scope)
                        }
                        SystemUiButton::SearchScope(SearchScope::Clipboard(scope)) => {
                            if self.features.system_ui.clipboard_scope().is_some() {
                                self.select_clipboard_filter(backend, |_| scope);
                            }
                        }
                        SystemUiButton::Notice(button) => {
                            self.activate_notice_button(backend, button)
                        }
                    }
                }
            }
            return;
        }
        // Annotation mode: a button release lifts the pen (ends the current stroke).
        if self.features.annotation_active && self.features.annotation_drawing {
            self.features.annotation_drawing = false;
            return;
        }

        if self.features.recording.selecting_region {
            let was_dragging = self.features.recording.is_region_dragging();
            let pointer = self.last_mouse_root;
            // The release may be newer than the last delivered motion. Finish
            // new selections, moves and resizes at its exact endpoint.
            if was_dragging {
                self.features.recording.update_region_drag(
                    pointer.0.round() as i32,
                    pointer.1.round() as i32,
                    self.s_w,
                    self.s_h,
                );
            }
            self.features.recording.end_region_drag();
            // A near-zero region drag is a click: pick the probed window.
            if was_dragging
                && self.features.recording.region.is_none()
                && !self.features.recording.adjusting_region
                && matches!(
                    self.features.capture.recording,
                    CaptureTarget::Region | CaptureTarget::Window
                )
            {
                let _ = self.commit_probed_window_recording(backend, pointer);
            }
            self.sync_recording_region_source(backend);
            self.sync_recording_region_overlay(backend);
            return;
        }

        // Screenshot region selection: on mouse release, commit the selection
        // and wait for the user to choose save action (Enter=file, c=clipboard).
        if self.features.screenshot.active && self.features.screenshot.drawing_annotation {
            // Button coordinates can be newer than the last motion event.
            // Keep the final segment without adding a duplicate freehand
            // point (or turning an unmoved click into a stroke).
            let endpoint = (self.last_mouse_root.0 as f32, self.last_mouse_root.1 as f32);
            if self.features.screenshot.annotation_end != endpoint {
                self.features
                    .screenshot
                    .update_annotation(endpoint.0, endpoint.1);
            }
            self.features.screenshot.commit_annotation();
            if backend.has_compositor() {
                backend.compositor_set_snap_preview(
                    self.features
                        .screenshot
                        .get_selection_rect()
                        .map(|r| (r.x as f32, r.y as f32, r.w as f32, r.h as f32)),
                );
                self.sync_screenshot_annotation_overlay(backend, false);
                // A finished mark is what makes undo available, so the strip
                // has to be rebuilt before the next click can reach it.
                self.sync_screenshot_toolbar(backend);
            }
            return;
        }

        if self.features.screenshot.active && self.features.screenshot.dragging {
            self.features
                .screenshot
                .update_drag(self.last_mouse_root.0, self.last_mouse_root.1);
            let pointer = self.last_mouse_root;
            let Some(rect) = self.features.screenshot.get_selection_rect() else {
                // Empty drag: try click-to-pick the window under the pointer.
                self.features.screenshot.dragging = false;
                if self.commit_probed_window_screenshot(backend, pointer) {
                    return;
                }
                if backend.has_compositor() {
                    backend.compositor_set_snap_preview(None);
                    backend.compositor_set_snap_hint(None);
                    self.preview_screenshot_capture_target(backend, _target, pointer);
                }
                return;
            };
            if rect.w < 3 || rect.h < 3 {
                // Near-zero drag is a click: pick the hovered window instead of
                // aborting the whole interactive capture.
                self.features.screenshot.dragging = false;
                if self.commit_probed_window_screenshot(backend, pointer) {
                    return;
                }
                if backend.has_compositor() {
                    backend.compositor_set_snap_preview(None);
                    backend.compositor_set_snap_hint(None);
                    self.preview_screenshot_capture_target(backend, _target, pointer);
                }
                return;
            }
            self.features.screenshot.commit();
            // Match the frozen crop to the release endpoint as well as the
            // saved selection; the last motion preview may be older.
            backend.compositor_set_snap_preview(Some((
                rect.x as f32,
                rect.y as f32,
                rect.w as f32,
                rect.h as f32,
            )));
            self.features
                .screenshot
                .set_tool(crate::jwm::features::screenshot::ScreenshotTool::Select);
            self.sync_screenshot_annotation_style(backend);
            backend.compositor_set_annotation_mode(true);
            self.sync_screenshot_annotation_overlay(backend, false);
            // The selection is now an editor, so it gets its tools.
            self.sync_screenshot_toolbar(backend);
            self.sync_screenshot_editor_cursor(backend, self.last_mouse_root);
            self.sync_capture_hint(backend);
            // Keep the snap preview visible so the user can see the selection
            return;
        }

        // Modal capture clicks must never leak through to the selected client.
        if self.features.screenshot.active {
            return;
        }

        // A fast flick may have no intervening motion event. Use the
        // release position as a final sample without losing an earlier
        // threshold crossing when the pointer has moved back.
        if let Some(drag) = tab_drag {
            let (rx, ry) = self.last_mouse_root;
            let dx = rx - drag.start_root.0;
            let dy = ry - drag.start_root.1;
            let threshold = f64::from(CONFIG.load().drag_threshold_px());
            if (drag.activated || dx * dx + dy * dy >= threshold * threshold)
                && let Err(e) = self.commit_window_tab_reorder(backend, drag, rx, ry)
            {
                error!("Error committing window tab reorder: {:?}", e);
            }
            return;
        }

        // A tag transfer keeps the pre-grab tiling, maximize and floating
        // geometry. Retire the grab exactly once, without settling its
        // temporary position on top of the bar or following the window.
        if detail == 1
            && let Some(ctl) = self.drag_ctl
            && let Some((monitor, tag, _)) =
                self.header_tag_drop(self.last_mouse_root.0, self.last_mouse_root.1)
        {
            self.cancel_pointer_drag(backend);
            if let Err(error) = self.move_client_to_monitor_tag(backend, ctl.client, monitor, tag) {
                error!("Could not drop {:?} on tag {tag:#x}: {error}", ctl.win);
            }
            return;
        }

        // Finish a layout-owned grab before the backend floating path. The
        // release endpoint can be newer than the last delivered motion.
        if let Some(ctl) = self.drag_ctl
            && let DragMode::ResizeTiled(_, scope) = ctl.mode
        {
            if ctl.activated && self.tiled_resize_valid(ctl.client, ctl.mon, scope) {
                let (x, y) = self.last_mouse_root;
                self.motion_tiled_resize(backend, x, y);
            }
            let cancel = !self.tiled_resize_valid(ctl.client, ctl.mon, scope);
            self.drag_ctl = None;
            let _ = backend.handle_button_release(0);
            self.finish_tiled_resize(backend, ctl.mon, scope, cancel);
            return;
        }
        // Query before handle_button_release: the backends drop their
        // interaction state inside that call.
        let interaction_action = backend.interaction_action();
        let precision_move = match self.drag_ctl.as_ref() {
            Some(ctl) => {
                ctl.activated && matches!(ctl.mode, DragMode::MoveFloat | DragMode::ClientMove)
            }
            None => matches!(interaction_action, Some(InteractionAction::Move)),
        };
        let snap_mods = if precision_move {
            backend
                .input_ops()
                .query_pointer_root()
                .map(|(_, _, mask, _)| backend.key_ops().clean_mods(mask))
                .unwrap_or_else(|_| Mods::empty())
        } else {
            Mods::empty()
        };
        let ctl = self.take_pointer_drag(backend);
        match backend.handle_button_release(0) {
            Ok(handled) => {
                if handled {
                    match ctl {
                        // Below the drag threshold the press was a plain
                        // click: the window was never floated, moved or
                        // resized, so there is nothing to commit or undo.
                        Some(ctl) if !ctl.activated => {
                            debug!(
                                "Pointer drag on {:?} released below threshold; treating as click",
                                ctl.win
                            );
                            if backend.has_snap_preview_renderer() {
                                backend.compositor_set_snap_preview(None);
                                backend.compositor_set_snap_hint(None);
                            }
                        }
                        Some(ctl) => {
                            // Notify compositor of window move end (for wobbly windows effect)
                            if matches!(ctl.mode, DragMode::MoveFloat | DragMode::ClientMove)
                                && backend.has_compositor()
                            {
                                backend.compositor_notify_window_move_end(ctl.win);
                            }

                            let (rx, ry) = self.last_mouse_root;
                            let rx = rx.floor() as i32;
                            let ry = ry.floor() as i32;
                            let mut offer_pair = false;
                            match ctl.mode {
                                // Snap: releasing a move-drag near a monitor edge
                                // re-attaches the window into the current layout at
                                // the slot under the pointer; design floats and the
                                // float layout keep the classic floating half-screen
                                // snap.
                                //
                                // Planned for the dragged window itself, not the
                                // selection: the keyboard stays free during a drag,
                                // and a mapped window or an activation can take
                                // focus mid-drag. The held window still snaps where
                                // it was dropped.
                                DragMode::MoveFloat | DragMode::ClientMove => {
                                    if let Some(mk) = self.recttomon(backend, rx, ry)
                                        && let Some(plan) = self.plan_drag_snap_with_mods(
                                            ctl.client, mk, rx, ry, snap_mods,
                                        )
                                    {
                                        offer_pair =
                                            self.apply_drag_snap(backend, ctl.client, plan);
                                    }
                                }
                                // Reorder: the window stayed tiled the whole drag;
                                // the drop commits the layout slot under the pointer.
                                DragMode::Reorder => {
                                    if let Some(mk) = self.recttomon(backend, rx, ry) {
                                        if let Some(plan) =
                                            self.plan_drag_reorder(ctl.client, mk, rx, ry)
                                        {
                                            self.apply_drag_snap(backend, ctl.client, plan);
                                        }
                                    }
                                }
                                // Resize drags never snap.
                                DragMode::Resize(_) | DragMode::ResizeTiled(_, _) => {}
                            }

                            // Clear snap preview
                            if backend.has_snap_preview_renderer() {
                                backend.compositor_set_snap_preview(None);
                                backend.compositor_set_snap_hint(None);
                            }

                            if !matches!(ctl.mode, DragMode::Reorder) {
                                self.settle_released_drag(backend, ctl.client);
                                self.remember_scratchpad_size(ctl.client);
                            }
                            if offer_pair {
                                if ctl.was_floating
                                    && let Some(source) = ctl.mon
                                {
                                    let (x, y, w, h) = ctl.orig_geom;
                                    let before = ctl
                                        .orig_maximize
                                        .restore_rect
                                        .unwrap_or(crate::core::types::Rect::new(x, y, w, h));
                                    self.remember_float_snap(ctl.client, source, before);
                                }
                                self.offer_snap_assist(backend, ctl.client);
                            }
                        }
                        // Legacy path: a backend interaction without a drag
                        // controller (backend without track support, e.g. a
                        // fallback begin_move started elsewhere).
                        None => {
                            // A backend-driven move or resize of a realized
                            // maximized window ends its maximize first, the
                            // way an armed drag does on activation: the snap
                            // plan and the geometry sync below must treat it
                            // as an ordinary floating window.
                            if let Some(ck) = self.get_selected_client_key()
                                && self
                                    .state
                                    .clients
                                    .get(ck)
                                    .is_some_and(|client| client.state.is_maximize_realized())
                                && let Err(e) = self.unmaximize_in_place(backend, ck)
                            {
                                error!("Error unmaximizing window after backend drag: {:?}", e);
                            }

                            // Notify compositor of window move end (for wobbly windows effect)
                            if backend.has_compositor() {
                                if let Some(ck) = self.get_selected_client_key() {
                                    if let Some(client) = self.state.clients.get(ck) {
                                        backend.compositor_notify_window_move_end(client.win);
                                    }
                                }
                            }

                            // Snap: releasing a move-drag near a monitor edge re-attaches
                            // the window into the current layout at the slot under the
                            // pointer; design floats and the float layout keep the classic
                            // floating half-screen snap. Resize drags never snap.
                            let is_resize =
                                matches!(interaction_action, Some(InteractionAction::Resize(_)));
                            if !is_resize {
                                let (rx, ry) = self.last_mouse_root;
                                let rx = rx.floor() as i32;
                                let ry = ry.floor() as i32;
                                if let Some(mk) = self.recttomon(backend, rx, ry) {
                                    if let Some(ck) = self.get_selected_client_key() {
                                        if let Some(plan) =
                                            self.plan_drag_snap_with_mods(ck, mk, rx, ry, snap_mods)
                                        {
                                            self.apply_drag_snap(backend, ck, plan);
                                        }
                                    }
                                }
                            }

                            // Clear snap preview
                            if backend.has_snap_preview_renderer() {
                                backend.compositor_set_snap_preview(None);
                                backend.compositor_set_snap_hint(None);
                            }

                            // Sync floating window geometry after drag ends
                            self.sync_focused_floating_geometry(backend);
                            if let Some(key) = self.get_selected_client_key() {
                                self.remember_scratchpad_size(key);
                            }

                            if let Err(e) = self.check_monitor_consistency(backend) {
                                error!(
                                    "Error checking monitor consistency after button release: {:?}",
                                    e
                                );
                            }
                        }
                    }
                }
            }
            Err(e) => error!("Error in backend handle_button_release: {:?}", e),
        }
    }

    fn on_motion_notify(
        &mut self,
        backend: &mut dyn Backend,
        target: HitTarget,
        root_x: f64,
        root_y: f64,
        time: u32,
    ) {
        if self.features.overview.active {
            // Moving to another output must not retarget the prism or
            // focus a client underneath it before confirmation.
            self.last_mouse_root = (root_x, root_y);
            self.move_overview_pointer(backend);
            return;
        }
        if self.features.pair_input.menu_open() {
            self.last_mouse_root = (root_x, root_y);
            self.pair_menu_motion(backend);
            return;
        }
        if self.features.pair_input.dragging() {
            self.last_mouse_root = (root_x, root_y);
            self.move_pair_drag(backend);
            return;
        }
        if self.features.pair_input.covers((root_x, root_y)) {
            self.last_mouse_root = (root_x, root_y);
            return;
        }
        if self.wallpaper_drag.is_some() {
            self.last_mouse_root = (root_x, root_y);
            self.move_wallpaper_drag(backend, root_x, root_y);
            return;
        }
        if self.features.expose_active {
            self.last_mouse_root = (root_x, root_y);
            backend.compositor_set_mouse_position(root_x as f32, root_y as f32);
            self.move_expose_pointer(backend, [root_x as f32, root_y as f32]);
            return;
        }
        if self.features.system_ui.is_active() {
            let pointer_moved = self.last_mouse_root != (root_x, root_y);
            self.last_mouse_root = (root_x, root_y);
            // A font or geometry preview can produce an unchanged-position
            // MotionNotify. It must not replace the keyboard's selection cue.
            if self.features.system_ui.is_theme_picker() && !pointer_moved {
                backend.compositor_set_system_ui_hover(None);
                return;
            }
            // The film strip follows the pointer, so the cell under it is the
            // one a click would take.
            if self.features.system_ui.is_layout_picker() {
                // A synthetic motion at the old position must not pause a
                // one-tap layout change or replace a keyboard preview.
                if pointer_moved {
                    self.hover_layout_picker(backend, root_x, root_y);
                }
            } else if self.features.system_ui.is_tags_overview() {
                // A stationary notification on open is not a tag choice.
                if self.browsing_workspace_windows() {
                    self.hover_workspace_cards(backend);
                } else if pointer_moved {
                    self.hover_tags_overview(backend, root_x, root_y);
                }
            } else {
                let hit = backend.compositor_system_ui_hit_test(root_x, root_y);
                if self.features.system_ui.query_drag_anchor().is_some() {
                    self.update_query_drag(backend, hit);
                    return;
                }
                // An armed slider drag owns the pointer until the release:
                // the bar tracks x, and rows the pointer crosses are not
                // hovered.
                if self.control_slider_drag.is_some() {
                    let text_x = match hit {
                        crate::backend::api::SystemUiHitTarget::Item(_, text_x) => Some(text_x),
                        _ => None,
                    };
                    if self.drag_control_center_slider(backend, root_x, text_x) {
                        return;
                    }
                }
                if let Some(_track_x) = self.system_ui_scroll_drag_x {
                    let t =
                        backend.compositor_system_ui_scroll_t(root_y).or_else(|| {
                            match backend.compositor_system_ui_hit_test(_track_x, root_y) {
                                crate::backend::api::SystemUiHitTarget::Scrollbar(t) => Some(t),
                                _ => None,
                            }
                        });
                    if let Some(t) = t {
                        let jumped = self.features.system_ui.seek_scroll(t);
                        if jumped || self.system_ui_scroll_drag_t != Some(t) {
                            self.system_ui_scroll_drag_t = Some(t);
                            self.sync_system_ui(backend);
                        }
                    }
                    return;
                }
                let pressed = self.features.system_ui_button_down;
                backend.compositor_set_system_ui_buttons(SystemUiButtonState {
                    hovered: hit.button(),
                    pressed,
                });
                if pressed.is_some() {
                    // Dragging off a button never selects an adjacent row.
                    return;
                }
                if let crate::backend::api::SystemUiHitTarget::Notice(
                    crate::backend::api::NoticeButton::Action(id, index),
                ) = hit
                    && !self.system_ui_dirty
                    && self
                        .features
                        .system_ui
                        .selected_notification_cursor()
                        .is_some_and(|(selected, _)| selected == id)
                    && self.features.system_ui.hover_notification_action(index)
                {
                    self.sync_system_ui(backend);
                }
                // The hover wants the row and, for the notification action
                // strip's chips, the pointer's x inside the row's text.
                let hover = match hit {
                    crate::backend::api::SystemUiHitTarget::Item(row, text_x) => {
                        Some((row, text_x))
                    }
                    _ => None,
                };
                self.hover_system_ui_pointer_row(backend, hover);
            }
            return;
        }
        if self.features.recording.selecting_region {
            self.last_mouse_root = (root_x, root_y);
            if self.recording_toolbar_motion(backend, root_x, root_y) {
                self.sync_recording_selection_cursor(backend, (root_x, root_y));
                return;
            }
            backend.compositor_set_mouse_position(root_x as f32, root_y as f32);
            if self.features.capture.recording == CaptureTarget::Region
                && self.features.recording.is_region_dragging()
            {
                self.features.recording.update_region_drag(
                    root_x.round() as i32,
                    root_y.round() as i32,
                    self.s_w,
                    self.s_h,
                );
                self.sync_recording_region_source(backend);
                self.sync_recording_region_overlay(backend);
            } else {
                self.preview_recording_capture_target(backend, target, (root_x, root_y));
                self.sync_recording_selection_cursor(backend, (root_x, root_y));
            }
            return;
        }
        if self.features.screenshot.scrolling {
            self.last_mouse_root = (root_x, root_y);
            return;
        }
        if self.features.screenshot.active && self.features.screenshot.committed {
            let (x, y) = (root_x.round() as i32, root_y.round() as i32);
            let outside = self
                .features
                .screenshot
                .get_selection_rect()
                .is_none_or(|rect| !rect.contains_point(x, y));
            if self.screenshot_toolbar_contains(root_x, root_y) {
                self.features.capture.clear_confirm_double_click();
            } else {
                self.features
                    .capture
                    .screenshot_confirm_motion(x, y, outside);
            }
            if self.features.screenshot.dragging_crop().is_some() {
                self.last_mouse_root = (root_x, root_y);
                backend.compositor_set_mouse_position(root_x as f32, root_y as f32);
                self.update_screenshot_crop_drag(backend, x, y, false);
                return;
            }
        }
        if self.features.screenshot.active
            && !self.features.screenshot.committed
            && !self.features.screenshot.dragging
        {
            self.last_mouse_root = (root_x, root_y);
            backend.compositor_set_mouse_position(root_x as f32, root_y as f32);
            self.preview_screenshot_capture_target(backend, target, (root_x, root_y));
            self.sync_screenshot_selection_cursor(backend, (root_x, root_y));
            return;
        }

        // Screenshot region selection: update overlay rectangle while dragging
        if self.features.screenshot.active && self.features.screenshot.dragging {
            self.last_mouse_root = (root_x, root_y);
            self.features.screenshot.update_drag(root_x, root_y);
            if backend.has_compositor() {
                backend.compositor_set_mouse_position(root_x as f32, root_y as f32);
                let preview = self.features.screenshot.get_selection_rect().map(|rect| {
                    (
                        rect.x as f32,
                        rect.y as f32,
                        rect.w.max(1) as f32,
                        rect.h.max(1) as f32,
                    )
                });
                backend.compositor_set_snap_preview(preview);
                backend.compositor_force_full_redraw();
            }
            return;
        }

        if self.features.screenshot.active && self.features.screenshot.drawing_annotation {
            self.last_mouse_root = (root_x, root_y);
            self.features
                .screenshot
                .update_annotation(root_x as f32, root_y as f32);
            if backend.has_compositor() {
                use crate::jwm::features::screenshot::ScreenshotTool;
                match self.features.screenshot.tool {
                    // Freehand strokes grow a point at a time — rebuilding the
                    // whole overlay per motion event would re-upload every
                    // finished mark on every pixel of the drag.
                    ScreenshotTool::Pencil | ScreenshotTool::Marker => {
                        backend.compositor_annotation_add_point(root_x as f32, root_y as f32);
                    }
                    // Everything else is defined by its two endpoints, so the
                    // in-flight shape has to be redrawn from scratch.
                    ScreenshotTool::Rectangle
                    | ScreenshotTool::FilledRectangle
                    | ScreenshotTool::Ellipse
                    | ScreenshotTool::Line
                    | ScreenshotTool::Arrow
                    | ScreenshotTool::Pixelate
                    | ScreenshotTool::Invert => {
                        backend.compositor_set_snap_preview(
                            self.features
                                .screenshot
                                .get_selection_rect()
                                .map(|r| (r.x as f32, r.y as f32, r.w as f32, r.h as f32)),
                        );
                        self.sync_screenshot_annotation_overlay(backend, true);
                    }
                    // Click-placed tools and the selection mode draw nothing
                    // while the pointer moves.
                    ScreenshotTool::Select | ScreenshotTool::Text | ScreenshotTool::Counter => {}
                }
                backend.compositor_force_full_redraw();
            }
            return;
        }

        // A finished selection with nothing being drawn is the state the
        // toolbar lives in, so this is where its hover highlight is tracked.
        // Without this branch the pointer would fall through to the generic
        // motion path and the strip would never light up.
        if self.features.screenshot.active && self.features.screenshot.committed {
            self.last_mouse_root = (root_x, root_y);
            let hovered = self.screenshot_toolbar_hit(root_x, root_y);
            if self.features.screenshot.hovered_button != hovered {
                self.features.screenshot.hovered_button = hovered;
                self.sync_screenshot_toolbar(backend);
            }
            self.sync_screenshot_editor_cursor(backend, (root_x, root_y));
            if self.screenshot_toolbar_contains(root_x, root_y) {
                backend.compositor_set_mouse_position(root_x as f32, root_y as f32);
                return;
            }
        }

        // Annotation drawing: while the pen is down, feed points into the current stroke.
        if self.features.annotation_active && self.features.annotation_drawing {
            self.last_mouse_root = (root_x, root_y);
            if backend.has_compositor() {
                backend.compositor_annotation_add_point(root_x as f32, root_y as f32);
                backend.compositor_force_full_redraw();
            }
            return;
        }

        // Forward mouse position to compositor for effects (magnifier, etc.)
        if backend.has_compositor() {
            // When pointer is on the desktop (no window), clear edge-glow suppression
            // so the glow can activate at screen edges again.
            if matches!(target, HitTarget::Background { .. }) {
                backend.compositor_unsuppress_edge_glow();
            }
            backend.compositor_set_mouse_position(root_x as f32, root_y as f32);
        }

        let win_opt = match target {
            HitTarget::Surface(w) => Some(w),
            HitTarget::Background { .. } => None,
        };
        match backend.handle_motion(root_x, root_y, time) {
            Ok(true) => {
                // Deferred drags: below the drag threshold nothing engages —
                // a click-and-hold without movement stays a plain click and
                // the window is left untouched.
                if let Some(ctl) = self.drag_ctl
                    && !ctl.activated
                {
                    let (sx, sy) = ctl.start_root;
                    let thr = CONFIG.load().drag_threshold_px() as f64;
                    let (dx, dy) = (root_x - sx, root_y - sy);
                    if dx * dx + dy * dy < thr * thr {
                        self.last_mouse_root = (root_x, root_y);
                        return;
                    }
                    if let Err(e) = self.activate_pointer_drag(backend) {
                        error!("Error activating pointer drag: {:?}", e);
                    } else if matches!(
                        ctl.mode,
                        DragMode::MoveFloat | DragMode::ClientMove | DragMode::Resize(_)
                    ) && let Err(e) = backend.apply_drag_start_motion(
                        ctl.win,
                        ctl.start_root,
                        (root_x, root_y),
                        time,
                    ) {
                        error!("Error applying initial drag motion: {:?}", e);
                    }
                }
                if self.motion_tiled_resize(backend, root_x, root_y) {
                    return;
                }
                let reorder_drag = matches!(
                    self.drag_ctl.as_ref().map(|c| c.mode),
                    Some(DragMode::Reorder)
                );
                // Backend is handling a drag — notify compositor of move delta
                // (wobbly windows). A reorder drag never moves the window.
                if backend.has_compositor() && !reorder_drag {
                    let (prev_x, prev_y) = self.last_mouse_root;
                    let dx = (root_x - prev_x) as f32;
                    let dy = (root_y - prev_y) as f32;
                    // The window under the pointer is the dragged one, which
                    // the selection need not be any more; only a backend drag
                    // without a controller falls back to the selection.
                    let moved = self.drag_ctl.as_ref().map(|ctl| ctl.win).or_else(|| {
                        self.get_selected_client_key()
                            .and_then(|ck| self.state.clients.get(ck))
                            .map(|client| client.win)
                    });
                    if let Some(win) = moved {
                        backend.compositor_notify_window_move_delta(win, dx, dy);
                    }
                }
                // Sync client geometry so build_compositor_scene uses the live
                // drag position instead of the stale pre-drag geometry.
                // Also force a compositor redraw since the ConfigureNotify from
                // set_position is asynchronous and may not arrive this frame.
                let geometry = backend.interaction_geometry();
                if !reorder_drag && let Some((win, x, y, w, h)) = geometry {
                    if let Some(&ck) = self.state.win_to_client.get(&win) {
                        if let Some(client) = self.state.clients.get_mut(ck) {
                            client.geometry.x = x;
                            client.geometry.y = y;
                            client.geometry.w = w as i32;
                            client.geometry.h = h as i32;
                        }
                    }
                    backend.compositor_reset_window_reflow(win);
                    backend.compositor_force_full_redraw();
                }
                // A native reorder is a track-only gesture. It does not need
                // a moving client rectangle to identify the target slot.
                backend.compositor_set_snap_hint(None);
                if let Some((_, _, r)) = self.header_tag_drop(root_x, root_y) {
                    backend.compositor_set_snap_preview(Some((
                        r.x as f32, r.y as f32, r.w as f32, r.h as f32,
                    )));
                } else if geometry.is_some() || reorder_drag {
                    let rx = root_x.floor() as i32;
                    let ry = root_y.floor() as i32;
                    let drag = self
                        .drag_ctl
                        .as_ref()
                        .map(|ctl| ctl.client)
                        .or_else(|| self.get_selected_client_key());
                    let resizing = matches!(
                        self.drag_ctl.as_ref().map(|ctl| ctl.mode),
                        Some(DragMode::Resize(_) | DragMode::ResizeTiled(_, _))
                    ) || matches!(
                        backend.interaction_action(),
                        Some(InteractionAction::Resize(_))
                    );
                    let target = if resizing {
                        None
                    } else {
                        drag.zip(self.recttomon(backend, rx, ry))
                    };
                    if let Some((key, mk)) = target
                        && let Some((plan, tile)) = if reorder_drag {
                            self.plan_drag_reorder_preview(key, mk, rx, ry)
                        } else {
                            self.plan_drag_snap_preview_with_mods(
                                key,
                                mk,
                                rx,
                                ry,
                                backend
                                    .input_ops()
                                    .query_pointer_root()
                                    .map(|(_, _, mask, _)| backend.key_ops().clean_mods(mask))
                                    .unwrap_or_else(|_| Mods::empty()),
                            )
                        }
                    {
                        let r = plan.preview_rect();
                        if let Some(tile) = tile {
                            use crate::backend::api::{LayoutPreview, LayoutPreviewKind};
                            let display =
                                (self.state.clients.get(key).and_then(|client| client.mon)
                                    != Some(mk))
                                .then(|| self.state.monitors[mk].num);
                            backend.compositor_set_layout_preview(LayoutPreview {
                                target: super::layout_feedback::outer_rect(r),
                                peers: tile
                                    .peers
                                    .into_iter()
                                    .map(super::layout_feedback::outer_rect)
                                    .collect(),
                                kind: LayoutPreviewKind::Insert {
                                    slot: tile.slot,
                                    total: tile.total,
                                    display,
                                },
                            });
                        } else {
                            backend.compositor_set_snap_preview(Some((
                                r.x as f32, r.y as f32, r.w as f32, r.h as f32,
                            )));
                            if let Some(hint) = self.float_snap_hint(&plan, mk) {
                                backend.compositor_set_snap_hint(Some(hint));
                            }
                        }
                    } else {
                        backend.compositor_set_snap_preview(None);
                        backend.compositor_set_snap_hint(None);
                    }
                } else if matches!(self.drag_ctl.map(|ctl| ctl.mode), Some(DragMode::MoveFloat)) {
                    backend.compositor_set_snap_preview(None);
                    backend.compositor_set_snap_hint(None);
                }
                self.last_mouse_root = (root_x, root_y);
                return;
            }
            Ok(false) => {}
            Err(e) => {
                error!("Error in backend handle_motion: {:?}", e);
                return;
            }
        }

        self.last_mouse_root = (root_x, root_y);
        // Use the containing pixel so a point just inside a half-open output
        // cannot round onto its neighbor (or truncate across a negative seam).
        if let Err(e) = self.on_motion_notify_internal(
            backend,
            win_opt,
            root_x.floor() as i32,
            root_y.floor() as i32,
            time,
        ) {
            error!("Error handling MotionNotify: {:?}", e);
        }
    }

    fn on_enter_notify(
        &mut self,
        backend: &mut dyn Backend,
        win: WindowId,
        root_x: f64,
        root_y: f64,
        mode: crate::backend::api::NotifyMode,
    ) {
        if mode != crate::backend::api::NotifyMode::Normal {
            return;
        }
        self.last_mouse_root = (root_x, root_y);
        if self.features.pair_input.menu_open()
            || self.features.pair_input.dragging()
            || self.features.pair_input.covers(self.last_mouse_root)
        {
            return;
        }

        if backend.has_compositor() {
            backend.compositor_set_mouse_position(root_x as f32, root_y as f32);
            backend.compositor_deactivate_edge_glow();
        }

        if let Err(e) = self.enter_notify(backend, win) {
            error!("Error handling EnterNotify: {:?}", e);
        }
    }

    fn on_leave_notify(&mut self, _backend: &mut dyn Backend, _win: WindowId) {
        // Jwm 目前对 LeaveNotify 没做特殊处理，预留接口
    }

    fn on_focus_in(&mut self, backend: &mut dyn Backend, win: WindowId) {
        if let Err(e) = self.focusin(backend, win) {
            error!("Error handling FocusIn: {:?}", e);
        }
    }

    fn on_focus_out(&mut self, _backend: &mut dyn Backend, _win: WindowId) {
        // Jwm 目前主要处理 FocusIn
    }

    fn on_expose(&mut self, backend: &mut dyn Backend, win: WindowId) {
        if let Err(e) = self.expose(backend, win, 0) {
            error!("Error handling Expose: {:?}", e);
        }
    }

    // === 客户端请求 / 协议 ===
    fn on_configure_request(
        &mut self,
        backend: &mut dyn Backend,
        win: WindowId,
        mask_bits: u16,
        changes: WindowChanges,
    ) {
        if let Err(e) = self.on_configure_request_internal(backend, win, mask_bits, changes) {
            error!("Error handling ConfigureRequest: {:?}", e);
        }
    }

    fn on_property_changed(
        &mut self,
        backend: &mut dyn Backend,
        win: WindowId,
        kind: PropertyKind,
    ) {
        // Handle external strut changes (polybar, trayer, etc.) — works for
        // both managed and unmanaged (override-redirect) windows.
        if kind == PropertyKind::Strut {
            if self.refresh_unmanaged_x11_strut(backend, win) {
                return;
            }
            // Skip bar windows managed by jwm (secondary_bars)
            let is_bar_window = self
                .secondary_bars
                .values()
                .any(|bar| bar.window == Some(win));

            if is_bar_window {
                return;
            }

            if let Some(strut) = backend.property_ops().get_window_strut_partial(win) {
                if strut.left > 0 || strut.right > 0 || strut.top > 0 || strut.bottom > 0 {
                    let host = self.strut_host_monitor(backend, win);
                    let changed = self.cache_external_strut(win, strut, host);
                    if changed {
                        info!(
                            "[strut] Updated external strut for {:?}: top={} bottom={} left={} right={}",
                            win, strut.top, strut.bottom, strut.left, strut.right
                        );
                        self.apply_strut_reservations();
                        self.arrange(backend, None);
                        self.broadcast_monitor_bar_all_monitors(backend);
                    }
                } else {
                    // All edges zero — remove
                    if self.external_struts.remove(&win).is_some() {
                        info!("[strut] Removed external strut for {:?}", win);
                        self.apply_strut_reservations();
                        self.arrange(backend, None);
                        self.broadcast_monitor_bar_all_monitors(backend);
                    }
                }
            } else if self.external_struts.remove(&win).is_some() {
                info!("[strut] Property deleted for {:?}", win);
                self.apply_strut_reservations();
                self.arrange(backend, None);
                self.broadcast_monitor_bar_all_monitors(backend);
            }
        }

        if let Some(client_key) = self.wintoclient(win) {
            let res = match kind {
                PropertyKind::TransientFor => self.handle_transient_for_change(backend, client_key),
                PropertyKind::SizeHints => self.handle_normal_hints_change(backend, client_key),
                PropertyKind::Urgency => self.handle_wm_hints_change(backend, client_key),
                PropertyKind::Title => self.handle_title_change(backend, client_key),
                PropertyKind::Class => self.handle_class_change(backend, client_key),
                PropertyKind::WindowType => self.handle_window_type_change(backend, client_key),
                PropertyKind::MotifHints => self.handle_motif_hints_change(backend, client_key),
                PropertyKind::GtkFrameExtents => {
                    self.handle_gtk_frame_extents_change(backend, client_key)
                }
                // The X11 backend consumes this hint before dispatching the
                // event to JWM, so no second synchronous property query is
                // needed here.
                PropertyKind::BypassCompositor => Ok(()),
                _ => Ok(()),
            };
            if let Err(e) = res {
                error!("Error handling PropertyChanged {:?}: {:?}", kind, e);
            }
        }
    }

    fn on_client_message(&mut self, backend: &mut dyn Backend, win: WindowId) {
        // A toolkit can ask for activation when it first presents a bar.
        // Decline this unsolicited request before entering the application
        // reveal path. Explicit focus commands still report an invalid target.
        if self
            .wintoclient(win)
            .is_some_and(|key| !self.is_application_focus_eligible(key))
        {
            debug!("Ignoring activation request from shell surface {win:?}");
            return;
        }
        // 对应 _NET_ACTIVE_WINDOW: activate (focus + raise) the requested window.
        // `focus` deliberately falls back to another client when its target is
        // hidden, on another tag, or on another monitor.  Activation means the
        // opposite: reveal this exact window, then focus and raise it.
        match self.reveal_and_focus(backend, win) {
            Ok(true) => {
                if let Some(mk) = self.state.sel_mon {
                    // Same-tag visible activations skip view/minimize bar emits.
                    self.broadcast_monitor_bar_ipc(backend, mk);
                }
            }
            Ok(false) => {}
            Err(error) => {
                error!("Error activating client on _NET_ACTIVE_WINDOW: {error:?}");
            }
        }
    }

    fn on_window_state_request(
        &mut self,
        backend: &mut dyn Backend,
        win: WindowId,
        action: NetWmAction,
        state: NetWmState,
    ) {
        if let Some(ck) = self.wintoclient(win) {
            match state {
                NetWmState::Fullscreen => {
                    let is_fullscreen = self
                        .state
                        .clients
                        .get(ck)
                        .map(|c| c.state.is_fullscreen)
                        .unwrap_or(false);
                    let fullscreen = match action {
                        NetWmAction::Add => true,
                        NetWmAction::Remove => false,
                        NetWmAction::Toggle => !is_fullscreen,
                    };
                    if let Err(e) = self.setfullscreen(backend, ck, fullscreen) {
                        error!("Error handling WindowStateRequest: {:?}", e);
                    }
                }
                NetWmState::DemandsAttention => {
                    if let Some(current) = self
                        .state
                        .clients
                        .get(ck)
                        .map(|c| c.state.demands_attention)
                    {
                        let on = attention_request_outcome(
                            action,
                            current,
                            self.is_client_selected(ck),
                            self.do_not_disturb,
                        );
                        self.set_client_demands_attention(backend, ck, on);
                    }
                }
                NetWmState::Above | NetWmState::Below => {
                    if let Err(error) =
                        apply_external_stacking_request(self, backend, ck, action, state)
                    {
                        error!("Could not apply stacking state for {win:?}: {error}");
                    }
                }
                NetWmState::Sticky => {
                    if let Some(sticky) = self.state.clients.get(ck).map(|c| c.state.is_sticky) {
                        let on = match action {
                            NetWmAction::Add => true,
                            NetWmAction::Remove => false,
                            NetWmAction::Toggle => !sticky,
                        };
                        self.set_client_sticky(backend, ck, on);
                    }
                }
                NetWmState::SkipTaskbar => {
                    let mut was_dock_eligible = None;
                    let monitor = if let Some(c) = self.state.clients.get_mut(ck) {
                        was_dock_eligible = Some(StatusBarBuilder::is_minimized_dock_eligible(c));
                        let on = match action {
                            NetWmAction::Add => true,
                            NetWmAction::Remove => false,
                            NetWmAction::Toggle => !c.state.skip_taskbar,
                        };
                        c.state.skip_taskbar = on;
                        let _ = backend.property_ops().set_net_wm_state_flag(
                            win,
                            NetWmState::SkipTaskbar,
                            on,
                        );
                        c.mon
                    } else {
                        None
                    };
                    let monitor_num = monitor
                        .and_then(|key| self.state.monitors.get(key))
                        .map(|monitor| monitor.num);
                    if let Some(was_dock_eligible) = was_dock_eligible {
                        self.reconcile_minimized_dock_eligibility(backend, ck, was_dock_eligible);
                    }
                    self.mark_bar_update_needed_if_visible(monitor_num);
                    if let Some(mk) = monitor {
                        self.broadcast_monitor_bar_ipc(backend, mk);
                    }
                }
                NetWmState::SkipPager => {
                    let monitor = if let Some(c) = self.state.clients.get_mut(ck) {
                        let on = match action {
                            NetWmAction::Add => true,
                            NetWmAction::Remove => false,
                            NetWmAction::Toggle => !c.state.skip_pager,
                        };
                        c.state.skip_pager = on;
                        let _ = backend.property_ops().set_net_wm_state_flag(
                            win,
                            NetWmState::SkipPager,
                            on,
                        );
                        c.mon
                    } else {
                        None
                    };
                    if let Some(mk) = monitor {
                        self.broadcast_monitor_bar_ipc(backend, mk);
                    }
                }
                NetWmState::Hidden => {
                    let was_hidden = self
                        .state
                        .clients
                        .get(ck)
                        .map(|client| client.state.is_hidden)
                        .unwrap_or(false);
                    let on = requested_hidden_state(action, was_hidden);
                    if let Err(error) = apply_external_minimized_request(self, backend, ck, win, on)
                    {
                        error!("Could not apply minimized state for {win:?}: {error}");
                    }
                }
                // A legacy one-axis request: the shared maximize transaction
                // resolves it against the current axes, exactly like the
                // coalesced WindowMaximizeRequest.
                NetWmState::MaximizedVert | NetWmState::MaximizedHorz => {
                    if let Some(axes) = MaximizeAxes::from_net_wm_state(state) {
                        // Legacy per-axis path has no EWMH source; treat as
                        // application (cannot promote tiled windows).
                        self.handle_maximize_request(
                            backend,
                            win,
                            action,
                            axes,
                            crate::backend::api::EwmhSourceIndication::Unspecified,
                        );
                    }
                }
            }
        }
    }

    fn on_wm_keyboard_shortcut(&mut self, backend: &mut dyn Backend, keysym: KeySym, mods: Mods) {
        // Find the first matching binding by immutable borrow, then extract the
        // (Copy) fn pointer and clone only the matched arg. Avoids cloning the
        // whole key_bindings Vec on every keystroke.
        let matched = self
            .key_bindings
            .iter()
            .find(|kc| keysym == kc.key_sym && mods == kc.mask)
            .and_then(|kc| kc.func_opt.map(|func| (func, kc.arg.clone())));
        if let Some((func, arg)) = matched {
            if let Err(e) = func(self, backend, &arg) {
                error!("Error executing keyboard shortcut: {:?}", e);
            }
        }
    }
}

// =================================================================================
// _NET_WM_MOVERESIZE 请求处理
// =================================================================================
impl Jwm {
    fn update_query_drag(
        &mut self,
        backend: &mut dyn Backend,
        hit: crate::backend::api::SystemUiHitTarget,
    ) {
        if let crate::backend::api::SystemUiHitTarget::QueryAt(byte) = hit
            && self
                .features
                .system_ui
                .drag_search_cursor(byte, self.system_ui_query_replace)
        {
            self.system_ui_query_replace = false;
            self.sync_system_ui(backend);
        }
    }

    /// A tab drag belongs to button 1. Wheel and secondary clicks must
    /// neither close a tab nor complete the drag. A modal taking the screen
    /// cancels the old drag and receives the event itself.
    fn consume_extra_tab_button(&mut self, detail: u8) -> bool {
        if self.tab_drag.is_none() {
            return false;
        }
        if self.grab_holding_mode_on_screen().is_some() {
            self.tab_drag = None;
            return false;
        }
        detail != 1
    }

    fn dispatch_pointer_press(
        &mut self,
        backend: &mut dyn Backend,
        target: crate::backend::api::HitTarget,
        state: u16,
        detail: u8,
        time: u32,
    ) -> PointerPressDisposition {
        // Wheel axes use the existing navigation bindings. All other edges
        // belong to the prism and must never reach an obscured client.
        if self.features.overview.active && !matches!(detail, 4..=7) {
            self.press_overview_pointer(backend, detail, time);
            return PointerPressDisposition::Consumed;
        }
        // The existing left-button grab owns this gesture until its own
        // release. Extra presses cannot start a tab/window/modal action.
        if self.features.pair_input.menu_open() {
            self.pair_menu_button(backend, detail, true);
            return PointerPressDisposition::Consumed;
        }
        if self.begin_pair_drag(backend, detail, state) {
            return PointerPressDisposition::Consumed;
        }
        if self.wallpaper_drag.is_some() || self.consume_extra_tab_button(detail) {
            return PointerPressDisposition::Consumed;
        }
        // The switcher holds the pointer like every other clickable panel, so
        // every press reaches here rather than the client its rows are drawn
        // over — the wheel included, which X11 delivers as buttons 4-7. A
        // left click on a row picks that window; a middle click closes the
        // pointed row without ending the gesture (Delete's pointer twin);
        // anything else cancels. The wheel browses the list the way it does
        // on every other panel, because a scroll asks for the next row, not
        // for the switch in flight to be thrown away.
        if self.features.system_ui.is_window_switcher() {
            if self.snap_assist_press(backend, detail)
                || self.switcher_pointer_decision(backend, detail)
            {
                return PointerPressDisposition::Consumed;
            }
            use crate::backend::api::SystemUiHitTarget;
            use crate::jwm::features::switcher::SwitcherPress;
            match crate::jwm::features::switcher::switcher_press(detail) {
                SwitcherPress::PickRow => {
                    let (x, y) = backend
                        .input_ops()
                        .get_pointer_position()
                        .unwrap_or(self.last_mouse_root);
                    if let SystemUiHitTarget::Item(row, _) =
                        backend.compositor_system_ui_hit_test(x, y)
                        && self.features.system_ui.select_visible_row(row).is_some()
                    {
                        if let Err(e) = self.commit_window_switcher(backend) {
                            error!("Error committing window switcher from pointer: {:?}", e);
                        }
                        return PointerPressDisposition::Consumed;
                    }
                    self.cancel_window_switcher(backend);
                }
                SwitcherPress::CloseRow => {
                    // Browser-tab / expose shape: close the row under the
                    // pointer, not necessarily the keyboard highlight. A miss
                    // on blank is inert — middle-click must not throw away
                    // the Alt+Tab in flight the way a right-click still does.
                    let (x, y) = backend
                        .input_ops()
                        .get_pointer_position()
                        .unwrap_or(self.last_mouse_root);
                    if let SystemUiHitTarget::Item(row, _) =
                        backend.compositor_system_ui_hit_test(x, y)
                        && self.features.system_ui.select_visible_row(row).is_some()
                    {
                        if let Err(e) = self.close_window_switcher_row(backend) {
                            error!("Error closing window switcher row from pointer: {:?}", e);
                        }
                    }
                }
                SwitcherPress::Browse(step) => {
                    let (x, y) = backend
                        .input_ops()
                        .get_pointer_position()
                        .unwrap_or(self.last_mouse_root);
                    let hit = backend.compositor_system_ui_hit_test(x, y);
                    // The scrim stays inert, exactly as it does for the
                    // panels below: a scroll nowhere near the card must not
                    // move a selection the pointer is not on.
                    if !matches!(
                        hit,
                        SystemUiHitTarget::Outside | SystemUiHitTarget::Unavailable
                    ) {
                        let row = if let SystemUiHitTarget::Item(row, _) = hit {
                            Some(row)
                        } else {
                            None
                        };
                        self.scroll_system_ui_from_pointer(backend, step, row, false);
                    }
                }
                SwitcherPress::Cancel => self.cancel_window_switcher(backend),
            }
            return PointerPressDisposition::Consumed;
        }
        if self.features.system_ui.is_layout_picker() {
            if self
                .features
                .system_ui
                .layout_picker()
                .is_some_and(|picker| picker.button_press.is_some())
            {
                return PointerPressDisposition::Consumed;
            }
            // A live query can already see a later motion over a different cell.
            let (x, y) = self.last_mouse_root;
            match detail {
                // Wheel: browse the strip without committing. Vertical and
                // horizontal wheels both step (Left/Right keyboard twins).
                4 | 6 => {
                    let _ = self.layout_picker(backend, &WMArgEnum::Int(-1));
                }
                5 | 7 => {
                    let _ = self.layout_picker(backend, &WMArgEnum::Int(1));
                }
                // Right-click: Esc twin — restore the origin layout.
                3 => self.cancel_layout_picker(backend),
                // Left-click: apply under the pointer (or the highlight).
                1 => self.click_layout_picker(backend, x, y),
                // Middle: Enter twin — commit the highlighted layout.
                2 => self.confirm_layout_picker(backend),
                _ => {}
            }
            return PointerPressDisposition::Consumed;
        }
        if self.features.system_ui.is_tags_overview() {
            if self.browsing_workspace_windows() {
                if let Err(err) = self.workspace_cards_pointer(backend, detail, false) {
                    error!("Workspace window press: {err}");
                }
                return PointerPressDisposition::Consumed;
            }
            // The compositors register no hit map for the grid, so — like the
            // film strip — the WM hit-tests the shared geometry itself. Left
            // button arms a pending press; vertical wheel browses the
            // highlight (Up/Down twin); middle confirms like Enter; horizontal
            // wheel browses Left/Right; other presses stay swallowed by the
            // grab so clicks never fall through to the desktop.
            if matches!(detail, 2 | 4 | 5) && self.workspace_window_modifier(backend, state) {
                if detail == 2 {
                    if let Err(error) = self.focus_workspace_match(backend) {
                        error!("Error focusing workspace match: {error}");
                    }
                } else {
                    self.cycle_workspace_window(backend, detail == 4);
                }
                return PointerPressDisposition::Consumed;
            }
            match detail {
                1 => {
                    let (x, y) = self.last_mouse_root;
                    self.press_tags_overview(backend, x, y);
                }
                // During a drag, cancellation takes precedence over inspection.
                3 => {
                    if !self.cancel_tags_overview_drag(backend) {
                        self.inspect_workspace(backend, Some(self.last_mouse_root));
                    }
                }
                // Middle confirms the overview just like Enter.
                2 => {
                    if let Err(error) = self.confirm_tags_overview(backend) {
                        error!("Error confirming tags overview: {error}");
                    }
                }
                4 => self.move_tags_overview_selection(backend, ExposeNavDirection::Up),
                5 => self.move_tags_overview_selection(backend, ExposeNavDirection::Down),
                6 => self.move_tags_overview_selection(backend, ExposeNavDirection::Left),
                7 => self.move_tags_overview_selection(backend, ExposeNavDirection::Right),
                _ => {}
            }
            return PointerPressDisposition::Consumed;
        }
        if self.features.system_ui.is_active() {
            // Another button or a wheel tick cannot steal a held decision.
            if self.features.system_ui_button_down.is_some()
                || self.features.system_ui.query_drag_anchor().is_some()
            {
                return PointerPressDisposition::Consumed;
            }
            // The dispatched press and release both carry ordered coordinates.
            let (x, y) = self.last_mouse_root;
            let hit = backend.compositor_system_ui_hit_test(x, y);
            use crate::backend::api::SystemUiHitTarget;
            // An asynchronous refresh may put a different action under
            // the pointer before the new rows are painted. Require a new
            // click for those targets while still allowing dismissal.
            if self.system_ui_dirty {
                let ui = &self.features.system_ui;
                let stale_target = match (detail, hit) {
                    (1 | 2 | 4..=7, SystemUiHitTarget::Item(..)) if ui.is_control_center() => true,
                    (1 | 2, SystemUiHitTarget::Item(..) | SystemUiHitTarget::Preview)
                        if ui.is_wallpaper_picker() && self.features.wallpaper_listing_dirty =>
                    {
                        true
                    }
                    (1 | 2, SystemUiHitTarget::Item(..)) => {
                        ui.is_launcher()
                            || ui.is_clipboard_picker()
                            || ui.is_notification_center()
                            || ui.is_live_activities()
                    }
                    (3, SystemUiHitTarget::Item(..)) => {
                        ui.is_clipboard_picker() || ui.is_launcher()
                    }
                    (1, SystemUiHitTarget::Preview) => ui.is_restore_preview(),
                    (1, SystemUiHitTarget::Notice(_) | SystemUiHitTarget::CopyClipboard(..)) => {
                        true
                    }
                    _ => false,
                };
                if stale_target {
                    self.sync_system_ui(backend);
                    return PointerPressDisposition::Consumed;
                }
            }
            if self.features.system_ui.set_preview_focus(None) {
                self.sync_system_ui(backend);
            }
            let wheel_row = if let SystemUiHitTarget::Item(row, _) = hit {
                Some(row)
            } else {
                None
            };
            match detail {
                // Wheel anywhere on the card browses the current page. The
                // scrim stays inert so an accidental scroll never changes a
                // modal selection the pointer is not near. Vertical (4/5)
                // and horizontal (6/7) wheels both step — layout-picker /
                // tags-overview twin.
                4 | 6
                    if !matches!(
                        hit,
                        SystemUiHitTarget::Outside | SystemUiHitTarget::Unavailable
                    ) =>
                {
                    let shift = backend.key_ops().clean_mods(state).contains(Mods::SHIFT);
                    self.scroll_system_ui_from_pointer(backend, -1, wheel_row, shift);
                }
                5 | 7
                    if !matches!(
                        hit,
                        SystemUiHitTarget::Outside | SystemUiHitTarget::Unavailable
                    ) =>
                {
                    let shift = backend.key_ops().clean_mods(state).contains(Mods::SHIFT);
                    self.scroll_system_ui_from_pointer(backend, 1, wheel_row, shift);
                }
                1 => match hit {
                    SystemUiHitTarget::Item(row, _)
                        if self.features.system_ui.is_clipboard_picker()
                            && !self.features.system_ui.clipboard_clear_pending()
                            && (self.features.system_ui.clipboard_marks().is_some()
                                || backend.key_ops().clean_mods(state).contains(Mods::SHIFT)) =>
                    {
                        if self.features.system_ui.select_visible_row(row).is_some() {
                            self.toggle_clipboard_mark(backend);
                        }
                    }
                    SystemUiHitTarget::Item(row, text_x) => {
                        // Click-to-position: a press that lands on a slider
                        // row's bar sets the value and arms a drag; a press
                        // on the selected notification's action strip fires
                        // the chip under the pointer; the rest keeps the
                        // keyboard's Return behavior (Volume's mute toggle
                        // included).
                        if !self.press_control_center_slider(backend, row, text_x, x) {
                            if let Err(error) =
                                self.activate_system_ui_pointer_row(backend, row, text_x)
                            {
                                error!("Error activating system UI row: {error}");
                            }
                        }
                    }
                    SystemUiHitTarget::Preview => {
                        // Wallpaper side preview: apply the highlighted
                        // candidate — the pointer twin of Enter. A minimized
                        // window thumbnail uses the same guarded activation
                        // as its row; unrelated panels keep this hit inert.
                        if self.features.system_ui.is_wallpaper_picker() {
                            self.apply_selected_wallpaper(backend);
                        } else if self.features.system_ui.is_restore_preview()
                            && let Err(error) = self.activate_launcher_selection(backend)
                        {
                            error!("Error restoring previewed window: {error}");
                        }
                    }
                    SystemUiHitTarget::Outside => {
                        self.dismiss_system_ui_from_pointer(backend);
                    }
                    SystemUiHitTarget::Scrollbar(t) => {
                        self.system_ui_scroll_drag_x = Some(x);
                        self.system_ui_scroll_drag_t = Some(t);
                        let _ = self.features.system_ui.seek_scroll(t);
                        self.sync_system_ui(backend);
                    }
                    SystemUiHitTarget::SwitcherApp
                    | SystemUiHitTarget::SwitcherGroup
                    | SystemUiHitTarget::SnapRatio(_)
                    | SystemUiHitTarget::Meeting(_)
                    | SystemUiHitTarget::MovePin(_)
                    | SystemUiHitTarget::CopyClipboard(..)
                    | SystemUiHitTarget::Notice(_)
                    | SystemUiHitTarget::Calendar(_)
                    | SystemUiHitTarget::Prompt(_)
                    | SystemUiHitTarget::PreviewAction(_)
                    | SystemUiHitTarget::Timeline(..)
                    | SystemUiHitTarget::SearchScope(_)
                    | SystemUiHitTarget::QueryClear => {
                        let pressed = hit.button();
                        self.cancel_pointer_scroll(backend);
                        self.features.system_ui_button_down = pressed;
                        backend.compositor_set_system_ui_hover(None);
                        backend.compositor_set_system_ui_buttons(SystemUiButtonState {
                            hovered: pressed,
                            pressed,
                        });
                    }
                    SystemUiHitTarget::QueryAt(byte) => {
                        let mods = backend.key_ops().clean_mods(state);
                        if let Some(selected) = self.features.system_ui.press_search_cursor(
                            byte,
                            mods,
                            self.system_ui_query_replace,
                        ) {
                            self.system_ui_query_replace = selected;
                            self.cancel_pointer_scroll(backend);
                            self.sync_system_ui(backend);
                        }
                    }
                    SystemUiHitTarget::Query => {
                        let focused = self.features.system_ui.begin_hub_search();
                        self.arm_system_ui_query_replace();
                        if focused || self.system_ui_query_replace {
                            self.sync_system_ui(backend);
                        }
                    }
                    SystemUiHitTarget::Panel | SystemUiHitTarget::Unavailable => {}
                },
                3 if self.features.system_ui.is_launcher() => {
                    if let SystemUiHitTarget::Item(row, _) = hit {
                        self.toggle_launcher_pin(backend, Some(row));
                    }
                }
                // Right-click pins or unpins a copy without offering it.
                3 if self.features.system_ui.is_clipboard_picker()
                    && !self.features.system_ui.clipboard_clear_pending() =>
                {
                    if let SystemUiHitTarget::Item(row, _) = hit
                        && self.features.system_ui.select_visible_row(row).is_some()
                    {
                        self.toggle_clipboard_pin(backend);
                    }
                }
                // List-picker middle-click forget / dismiss / apply. Clipboard
                // and the notification center are one-shot (the twin of `d` /
                // Delete, no arm). Wi-Fi / Bluetooth keep the two-press armed
                // confirm keyboard `d` uses — first press arms, second deletes
                // — and stay inert while a passphrase or pairing prompt owns
                // the surface. Theme / Wallpaper / Audio / Players / Session
                // middle-click apply through the same Enter path as left-click
                // (session keeps its two-press confirm). Hub Volume and Input
                // middle-click mute (the twin of `m` — Volume also of Enter,
                // ignoring the slider bar so it never seeks); Network and
                // Bluetooth middle-click toggle the radio (the twin of
                // Left/Right — BT power-off still arms); Do Not Disturb /
                // Caffeine / Night Light / Power Profile middle-click toggle
                // through Enter (OSD / cycle path); Media middle-click pins
                // the next player through `p`; Shell routes, Audio Output,
                // Session, and Lock* middle-click activate through Enter;
                // launcher middle-click activates through the same Enter path
                // as left-click; Brightness and read-only rows stay inert.
                // Blank is inert on every picker; the notification action
                // strip stays left-only (middle-click there is a miss).
                2 if self.features.system_ui.is_clipboard_picker() => {
                    if let SystemUiHitTarget::Item(row, _) = hit
                        && self.features.system_ui.select_visible_row(row).is_some()
                    {
                        self.forget_selected_clipboard(backend);
                    }
                }
                2 if self.features.system_ui.is_notification_center() => {
                    if let SystemUiHitTarget::Item(row, _) = hit
                        && self.features.system_ui.select_visible_row(row).is_some()
                    {
                        use crate::jwm::features::notifications::CloseReason;
                        if let Some((id, _)) = self.features.system_ui.selected_notification() {
                            self.close_notification(id, CloseReason::Dismissed);
                        }
                        self.sync_system_ui(backend);
                    }
                }
                2 if (self.features.system_ui.is_wifi_picker()
                    || self.features.system_ui.is_bluetooth_picker())
                    && !self.features.system_ui.is_prompting() =>
                {
                    if let SystemUiHitTarget::Item(row, _) = hit
                        && self.features.system_ui.select_visible_row(row).is_some()
                    {
                        if self.features.system_ui.is_wifi_picker() {
                            self.forget_selected_wifi();
                        } else {
                            self.forget_selected_bluetooth();
                        }
                        self.sync_system_ui(backend);
                    }
                }
                2 if self.features.system_ui.is_theme_picker() => {
                    if let SystemUiHitTarget::Item(row, _) = hit
                        && self.features.system_ui.select_visible_row(row).is_some()
                    {
                        self.apply_selected_theme(backend);
                    }
                }
                2 if self.features.system_ui.is_wallpaper_picker() => match hit {
                    SystemUiHitTarget::Item(row, _)
                        if self.features.system_ui.select_visible_row(row).is_some() =>
                    {
                        self.apply_selected_wallpaper(backend);
                    }
                    SystemUiHitTarget::Preview => {
                        self.apply_selected_wallpaper(backend);
                    }
                    _ => {}
                },
                2 if self.features.system_ui.audio_picker_direction().is_some() => {
                    if let SystemUiHitTarget::Item(row, _) = hit
                        && self.features.system_ui.select_visible_row(row).is_some()
                    {
                        self.use_selected_audio_device(backend);
                    }
                }
                2 if self.features.system_ui.is_media_players_picker() => {
                    if let SystemUiHitTarget::Item(row, _) = hit
                        && self.features.system_ui.select_visible_row(row).is_some()
                    {
                        self.apply_selected_media_player(backend);
                    }
                }
                2 if self.features.system_ui.is_session_menu() => {
                    if let SystemUiHitTarget::Item(row, _) = hit
                        && self.features.system_ui.select_visible_row(row).is_some()
                    {
                        use crate::backend::common_define::keys;
                        self.handle_session_menu_key(backend, keys::KEY_Return);
                    }
                }
                2 if self.features.system_ui.is_launcher() => {
                    // Same Enter path left-click uses: select the pointed row
                    // then activate (launch / focus / copy / command).
                    if let SystemUiHitTarget::Item(row, text_x) = hit {
                        if let Err(error) =
                            self.activate_system_ui_pointer_row(backend, row, text_x)
                        {
                            error!("Error activating system UI row: {error}");
                        }
                    }
                }
                2 if self.features.system_ui.is_monitor_layout() => {
                    // Enter twin: apply the planned layout through xrandr.
                    self.apply_monitor_layout(backend);
                }
                2 if self.features.system_ui.is_control_center() => {
                    use crate::backend::common_define::keys;
                    use crate::jwm::features::ControlKind;
                    if let SystemUiHitTarget::Item(row, _) = hit
                        && let Some(kind) = self.features.system_ui.control_at_visible_row(row)
                        && matches!(
                            kind,
                            ControlKind::Volume
                                | ControlKind::AudioInput
                                | ControlKind::Network
                                | ControlKind::Bluetooth
                                | ControlKind::DoNotDisturb
                                | ControlKind::Caffeine
                                | ControlKind::NightLight
                                | ControlKind::PowerProfile
                                | ControlKind::Media
                                | ControlKind::Shell(_)
                                | ControlKind::AudioOutput
                                | ControlKind::Session
                                | ControlKind::LockScreen
                                | ControlKind::LockMonitor
                                | ControlKind::UnlockMonitor
                        )
                        && self.features.system_ui.select_visible_row(row).is_some()
                    {
                        let keysym = match kind {
                            ControlKind::Network | ControlKind::Bluetooth => keys::KEY_Left,
                            ControlKind::DoNotDisturb
                            | ControlKind::Caffeine
                            | ControlKind::NightLight
                            | ControlKind::PowerProfile
                            | ControlKind::Shell(_)
                            | ControlKind::AudioOutput
                            | ControlKind::Session
                            | ControlKind::LockScreen
                            | ControlKind::LockMonitor
                            | ControlKind::UnlockMonitor => keys::KEY_Return,
                            ControlKind::Media => keys::KEY_p,
                            _ => keys::KEY_m,
                        };
                        self.handle_control_center_key(backend, kind, keysym, Mods::empty());
                    }
                }
                _ => {}
            }
            return PointerPressDisposition::Consumed;
        }
        // Annotation mode: a button press starts a new stroke at the cursor.
        if self.features.annotation_active {
            self.features.annotation_drawing = true;
            if backend.has_compositor() {
                let (rx, ry) = self.last_mouse_root;
                backend.compositor_annotation_begin_stroke();
                backend.compositor_annotation_add_point(rx as f32, ry as f32);
                backend.compositor_force_full_redraw();
            }
            return PointerPressDisposition::Consumed;
        }

        match self.on_button_press_internal(backend, target, state, detail, time) {
            Ok(disposition) => disposition,
            Err(e) => {
                error!("Error handling ButtonPress: {:?}", e);
                PointerPressDisposition::Consumed
            }
        }
    }

    /// 处理 _NET_WM_MOVERESIZE 客户端消息
    ///
    /// 允许窗口通过协议请求进行移动或调整大小（例如 GTK 应用的窗口边框拖动）。
    /// `behavior.client_moveresize` 决定哪些窗口可以响应：默认只有已浮动的
    /// 窗口，平铺窗口的布局槽位不会被客户端的拖拽区域打乱；"always" 时平铺
    /// 窗口的拖动变为布局内重排（见 [`DragMode::Reorder`]）。
    pub(crate) fn on_moveresize_request(
        &mut self,
        backend: &mut dyn Backend,
        win: WindowId,
        direction: u32,
    ) {
        const _NET_WM_MOVERESIZE_CANCEL: u32 = 11;
        const _NET_WM_MOVERESIZE_MOVE: u32 = 8;

        if direction == _NET_WM_MOVERESIZE_CANCEL {
            self.cancel_pointer_drag(backend);
            return;
        }
        // Reject re-entry before a different requester can change focus or
        // monitor selection. Explicit cancellation above still ends the owner.
        if self.wallpaper_drag.is_some()
            || self.drag_ctl.is_some()
            || self.grab_holding_mode_on_screen().is_some()
        {
            return;
        }

        let client_key = match self.wintoclient(win) {
            Some(ck) => ck,
            None => return,
        };

        let policy = CONFIG.load().client_moveresize();
        if policy == ClientMoveResize::Never {
            return;
        }

        let (is_floating, is_fullscreen, mon) = match self.state.clients.get(client_key) {
            Some(c) => (c.state.is_floating, c.state.is_fullscreen, c.mon),
            None => return,
        };
        if is_fullscreen {
            return;
        }
        // Default policy: a tiled window's layout slot cannot be disturbed
        // by a client-side drag region (CSD title bar, invisible resize
        // border).
        if !is_floating && policy == ClientMoveResize::FloatingOnly {
            return;
        }

        // The drag helpers (snap planning, geometry sync) work off the
        // selected client, so make sure the dragged window is it.
        if self.get_selected_client_key() != Some(client_key) {
            if let Err(error) = self.focus(backend, Some(client_key)) {
                log::warn!("Could not focus {win:?} for _NET_WM_MOVERESIZE: {error}");
            }
            // focus() answers a window it may not select (on a locked
            // monitor, on a hidden tag, minimized) with another client. A
            // drag armed anyway would carry a window the user cannot see
            // while the drop helpers act on the fallback client.
            if self.get_selected_client_key() != Some(client_key) {
                debug!("Ignoring _NET_WM_MOVERESIZE for {win:?}: it could not be selected");
                return;
            }
        }

        if direction == _NET_WM_MOVERESIZE_MOVE {
            // Dragging a tiled window by its own surface reorders it within
            // a tiling layout instead of popping it out; under a non-tiling
            // layout it moves as a float like before.
            let tiling_layout = mon
                .and_then(|mk| self.state.monitors.get(mk))
                .map(|m| m.lt.is_tile())
                .unwrap_or(false);
            let mode = if !is_floating && tiling_layout {
                DragMode::Reorder
            } else {
                DragMode::ClientMove
            };
            if let Err(e) = self.start_pointer_drag(backend, client_key, mode) {
                error!("Error starting drag for _NET_WM_MOVERESIZE: {:?}", e);
            }
            return;
        }

        if direction <= 7 {
            let edge = match direction {
                0 => ResizeEdge::TopLeft,
                1 => ResizeEdge::Top,
                2 => ResizeEdge::TopRight,
                3 => ResizeEdge::Right,
                4 => ResizeEdge::BottomRight,
                5 => ResizeEdge::Bottom,
                6 => ResizeEdge::BottomLeft,
                7 => ResizeEdge::Left,
                _ => unreachable!(),
            };
            if let Err(e) = self.start_pointer_drag(
                backend,
                client_key,
                self.resize_drag_mode(client_key, edge),
            ) {
                error!("Error starting resize drag for _NET_WM_MOVERESIZE: {:?}", e);
            }
        }
        // direction 9 (SIZE_KEYBOARD) and 10 (MOVE_KEYBOARD) are ignored
    }

    /// Commit the geometry of a floating move or resize drag on release.
    ///
    /// While the dragged window is still selected this is the classic pair:
    /// read its server rectangle back into the model, then hand it to the
    /// monitor under it. The selection can leave the window mid-drag, and
    /// both of those helpers act on the selection, so in that case the same
    /// two steps run here on the dragged window itself, without moving the
    /// selection or the selected monitor.
    pub(super) fn settle_released_drag(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) {
        if self.get_selected_client_key() == Some(client_key) {
            self.sync_focused_floating_geometry(backend);
            if let Err(e) = self.check_monitor_consistency(backend) {
                error!(
                    "Error checking monitor consistency after button release: {:?}",
                    e
                );
            }
            return;
        }

        let win = match self.state.clients.get(client_key) {
            // Maximize owns a realized client's live rectangle, and its
            // floating_* is the restore slot (as in the selected-client sync).
            Some(client) if client.state.is_maximize_realized() => return,
            Some(client) if client.state.is_floating => client.win,
            _ => return,
        };
        let geometry = match self.dropped_geometry(backend, client_key, win) {
            Ok(geometry) => geometry,
            Err(error) => {
                log::warn!("Could not read back dropped window {win:?}: {error}");
                return;
            }
        };
        let (x, y) = (geometry.x, geometry.y);
        let (w, h) = (
            i32::try_from(geometry.w).unwrap_or(i32::MAX),
            i32::try_from(geometry.h).unwrap_or(i32::MAX),
        );
        let Some(client) = self.state.clients.get_mut(client_key) else {
            return;
        };
        let changed = client.geometry.x != x
            || client.geometry.y != y
            || client.geometry.w != w
            || client.geometry.h != h;
        (client.geometry.x, client.geometry.y) = (x, y);
        (client.geometry.w, client.geometry.h) = (w, h);
        if !client.state.is_pip {
            (client.geometry.floating_x, client.geometry.floating_y) = (x, y);
            (client.geometry.floating_w, client.geometry.floating_h) = (w, h);
        }
        let current_monitor = client.mon;

        // Use the dragged window's visible footprint, independently of the
        // selection and its monitor, just as for a still-selected drop.
        let target = self.monitor_for_client_drop(client_key);
        if let Some(target) = target
            && Some(target) != current_monitor
        {
            // Nobody can see a window behind a lock shade, so the drop stays
            // on its own monitor, pulled back inside it.
            if self.monitor_key_is_locked(target) {
                self.pull_back_from_locked_output(backend, client_key);
                return;
            }
            self.sendmon_after_drop(backend, client_key, target);
            return;
        }
        if changed {
            self.broadcast_window_state_ipc(backend, client_key);
        }
    }
}

impl Jwm {
    /// Close a window on behalf of another client (a pager's
    /// `_NET_CLOSE_WINDOW`, a taskbar's foreign-toplevel close). Only managed
    /// clients qualify: on X11 `close_window` falls back to `XKillClient` for
    /// a window without `WM_DELETE_WINDOW`, so a stale or foreign ID would
    /// kill whichever connection owns it, JWM's own check window included.
    fn close_managed_window_on_request(
        &mut self,
        backend: &mut dyn Backend,
        window: WindowId,
        source: &str,
    ) {
        let Some(win) = self
            .wintoclient(window)
            .and_then(|key| self.state.clients.get(key))
            .map(|client| client.win)
        else {
            debug!("[{source}] ignoring close request for unmanaged window {window:?}");
            return;
        };
        if let Err(e) = backend.window_ops().close_window(win) {
            log::warn!("[{source}] close_window failed for {win:?}: {e:?}");
        }
    }

    /// An explicit fullscreen output is a placement hint. Only the focused
    /// application may follow it. In particular a background request must
    /// never reveal a parked window or move focus between workspaces.
    fn follow_fullscreen_output(
        &mut self,
        backend: &mut dyn Backend,
        window: WindowId,
        output_name: &str,
    ) {
        let Some(key) = self.wintoclient(window) else {
            return;
        };
        if self.features.system_ui.is_locked()
            || !self.is_client_selected(key)
            || !self.shares_focused_view(key)
            || !self.is_application_focus_eligible(key)
            || self.client_is_on_locked_monitor(key)
        {
            return;
        }

        // A hotplug may have reordered the monitors since the client made
        // the request. Two DRM cards can also share a connector name.
        let mut outputs = backend
            .output_ops()
            .enumerate_outputs()
            .into_iter()
            .filter(|output| output.name == output_name);
        let Some(output) = outputs.next() else {
            return;
        };
        if outputs.next().is_some() {
            return;
        }
        let Some(target) = self
            .state
            .monitor_order
            .iter()
            .copied()
            .find(|&monitor| self.state.output_map.get(monitor) == Some(&output.id))
        else {
            return;
        };
        if self.state.sel_mon == Some(target) || self.monitor_key_is_locked(target) {
            return;
        }

        // Use the normal monitor transfer so tags, return geometry and the
        // fullscreen bar on both monitors follow a repeated request too.
        self.sendmon(backend, Some(key), Some(target));
        if self.state.clients.get(key).and_then(|client| client.mon) == Some(target)
            && let Err(error) = self.reveal_and_focus(backend, window)
        {
            error!("Could not focus {window:?} on fullscreen output {output_name}: {error}");
        }
    }

    /// Apply a pager's workspace activation: show `tag_mask` on `monitor`,
    /// a policy monitor index (position in `monitor_order`), or on the
    /// selected monitor when the request names none.
    ///
    /// A named monitor is selected first, so a click in the second output's
    /// workspace group switches that output rather than the focused one. A
    /// named monitor that no longer exists (the output went away after the
    /// state was published) or one behind a lock shade is left alone rather
    /// than redirected onto another monitor. Both producers bound the tag
    /// index already, so a mask with no configured tag is a producer bug and
    /// is dropped instead of handing `view` nothing to show.
    pub(super) fn activate_workspace(
        &mut self,
        backend: &mut dyn Backend,
        monitor: Option<usize>,
        tag_mask: u32,
    ) {
        if tag_mask & CONFIG.load().tagmask() == 0 {
            log::warn!("ignoring workspace activation with no configured tag: {tag_mask:#x}");
            return;
        }
        if let Some(index) = monitor {
            let Some(target) = self.state.monitor_order.get(index).copied() else {
                debug!("ignoring workspace activation for vanished monitor {index}");
                return;
            };
            if self.monitor_key_is_locked(target) {
                debug!("ignoring workspace activation for locked monitor {index}");
                return;
            }
            if self.state.sel_mon != Some(target)
                && let Err(error) = self.switch_to_monitor(backend, target)
            {
                log::warn!("could not select monitor {index} for a workspace activation: {error}");
                return;
            }
        } else if self
            .state
            .sel_mon
            .is_some_and(|key| self.monitor_key_is_locked(key))
        {
            debug!("ignoring pager activation on the locked selected monitor");
            return;
        }
        let _ = self.view(backend, &WMArgEnum::UInt(tag_mask));
    }

    /// Store and publish a client's `_NET_WM_STATE_DEMANDS_ATTENTION` flag,
    /// the EWMH twin of the ICCCM urgency hint, and refresh everything that
    /// shows urgency. `is_urgent` stays set while the client's `WM_HINTS`
    /// still carries urgency, so dropping the EWMH flag does not erase the
    /// ICCCM one. Focusing a window clears the flag through here as well.
    pub(super) fn set_client_demands_attention(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
        on: bool,
    ) {
        let Some((win, previous_urgent)) = self
            .state
            .clients
            .get(client_key)
            .map(|c| (c.win, c.state.is_urgent))
        else {
            return;
        };
        let hinted = !on
            && backend
                .property_ops()
                .get_wm_hints(win)
                .is_some_and(|hints| hints.urgent);
        let urgent = on || hinted;
        let Some(monitor) = self.state.clients.get_mut(client_key).map(|c| {
            c.state.demands_attention = on;
            c.state.is_urgent = urgent;
            c.mon
        }) else {
            return;
        };
        if let Err(error) =
            backend
                .property_ops()
                .set_net_wm_state_flag(win, NetWmState::DemandsAttention, on)
        {
            log::warn!("could not publish demands-attention state for {win:?}: {error}");
        }
        if backend.has_compositor() {
            backend.compositor_set_window_urgent(win, urgent);
        } else {
            let focused = self.get_selected_client_key() == Some(client_key);
            if let Err(error) = self.update_client_decoration(backend, client_key, focused) {
                log::warn!("could not update native urgent border for {win:?}: {error}");
            }
        }
        let monitor_num = monitor
            .and_then(|key| self.state.monitors.get(key))
            .map(|monitor| monitor.num);
        self.mark_bar_update_needed_if_visible(monitor_num);
        // The grid's attention dot follows the same flag as the bar's urgent
        // mask, and nothing here arranges.
        self.refresh_tags_overview();
        // WindowInfo only carries `is_urgent`; skip when the EWMH bit flips
        // but a standing ICCCM hint keeps urgency unchanged.
        if previous_urgent != urgent {
            self.broadcast_window_state_ipc(backend, client_key);
        }
        if let Some(mk) = monitor {
            self.broadcast_monitor_bar_ipc(backend, mk);
        }
    }
}

#[cfg(test)]
// Kept next to the event-handler implementation it protects; this file also
// contains later inherent helpers used by unrelated event families.
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;
    use crate::config::CONFIG;

    use crate::backend::api::{
        AstronomyDragEnd, BackendDiagnostics, Capabilities, CloseResult, ColorAllocator,
        CompositorAnnotation, CompositorBenchmark, CompositorControl, CompositorMedia,
        CompositorRect, CompositorWindowEffects, CompositorWorkspaceEffects, CursorProvider,
        DisplayControl, Geometry, InputOps, KeyOps, ManagedUnmapReason, NetWmState, NormalHints,
        OutputInfo, OutputOps, PropertyOps, RenderScheduler, SystemUiHitTarget, WindowAttributes,
        WindowChanges, WindowOps, WindowType, WmHints,
    };
    use crate::backend::common_define::{EventMaskBits, Pixel};
    use crate::backend::wayland_dummy_ops::{
        DummyColorAllocator, DummyCursorProvider, DummyOutputOps,
    };
    use crate::core::animation::AnimationManager;
    use crate::core::models::ClientKey;
    use crate::core::state::WMState;
    use crate::jwm::features::FeatureStates;
    use crate::jwm::types::WMArgEnum;
    use slotmap::SecondaryMap;
    use std::any::Any;
    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;
    use std::sync::atomic::{
        AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering as AtomicOrdering,
    };
    use xbar_core::shared_structures::SharedMessage;

    struct MapRestorePropertyOps {
        ewmh_hidden: AtomicBool,
        fullscreen: AtomicBool,
        wm_state: AtomicI64,
        stacking_flags: Mutex<HashMap<WindowId, (bool, bool)>>,
        fail_next_above_write: AtomicBool,
        /// Published maximize axes per window; only non-NONE entries.
        maximized: Mutex<HashMap<WindowId, MaximizeAxes>>,
        /// Every successful `set_maximized_state`, in order. Kept apart from
        /// the other spies so maximize writes never leak into their vectors.
        maximized_writes: Mutex<Vec<(WindowId, MaximizeAxes)>>,
        fail_next_maximized_write: AtomicBool,
        /// Every `_NET_WM_STATE_DEMANDS_ATTENTION` write, in order.
        attention_writes: Mutex<Vec<(WindowId, bool)>>,
        /// What `get_wm_hints` reports for the ICCCM urgency bit.
        /// `set_urgent_hint` writes through, as the real property does.
        wm_hints_urgent: AtomicBool,
        /// Report a `WM_HINTS` property even while the urgency bit is clear
        /// (a client that dropped its hint rather than never setting one).
        wm_hints_present: AtomicBool,
        wm_hints_no_input: AtomicBool,
        desktop_role: AtomicBool,
    }

    impl MapRestorePropertyOps {
        fn new() -> Self {
            Self {
                ewmh_hidden: AtomicBool::new(false),
                fullscreen: AtomicBool::new(false),
                wm_state: AtomicI64::new(i64::from(crate::jwm::types::NORMAL_STATE)),
                stacking_flags: Mutex::new(HashMap::new()),
                fail_next_above_write: AtomicBool::new(false),
                maximized: Mutex::new(HashMap::new()),
                maximized_writes: Mutex::new(Vec::new()),
                fail_next_maximized_write: AtomicBool::new(false),
                attention_writes: Mutex::new(Vec::new()),
                wm_hints_urgent: AtomicBool::new(false),
                wm_hints_present: AtomicBool::new(false),
                wm_hints_no_input: AtomicBool::new(false),
                desktop_role: AtomicBool::new(false),
            }
        }

        fn published_maximize(&self, win: WindowId) -> MaximizeAxes {
            self.maximized
                .lock()
                .unwrap()
                .get(&win)
                .copied()
                .unwrap_or_default()
        }
    }

    impl PropertyOps for MapRestorePropertyOps {
        fn get_title(&self, _win: WindowId) -> String {
            "Test Window".into()
        }

        fn get_class(&self, _win: WindowId) -> (String, String) {
            ("test".into(), "Test".into())
        }

        fn get_window_types(&self, _win: WindowId) -> Vec<WindowType> {
            if self.desktop_role.load(AtomicOrdering::Relaxed) {
                vec![WindowType::Desktop]
            } else {
                vec![WindowType::Normal]
            }
        }

        fn is_fullscreen(&self, _win: WindowId) -> bool {
            self.fullscreen.load(AtomicOrdering::Relaxed)
        }

        fn set_fullscreen_state(&self, _win: WindowId, on: bool) -> Result<(), BackendError> {
            self.fullscreen.store(on, AtomicOrdering::Relaxed);
            Ok(())
        }

        fn transient_for(&self, _win: WindowId) -> Option<WindowId> {
            None
        }

        fn get_wm_hints(&self, _win: WindowId) -> Option<WmHints> {
            let urgent = self.wm_hints_urgent.load(AtomicOrdering::Relaxed);
            (urgent || self.wm_hints_present.load(AtomicOrdering::Relaxed)).then_some(WmHints {
                urgent,
                input: self
                    .wm_hints_no_input
                    .load(AtomicOrdering::Relaxed)
                    .then_some(false),
            })
        }

        fn set_urgent_hint(&self, _win: WindowId, urgent: bool) -> Result<(), BackendError> {
            self.wm_hints_urgent.store(urgent, AtomicOrdering::Relaxed);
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
            Ok(self.wm_state.load(AtomicOrdering::Relaxed))
        }

        fn set_wm_state(&self, _win: WindowId, state: i64) -> Result<(), BackendError> {
            self.wm_state.store(state, AtomicOrdering::Relaxed);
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

        fn set_net_wm_state_flag(
            &self,
            win: WindowId,
            state: NetWmState,
            on: bool,
        ) -> Result<(), BackendError> {
            if state == NetWmState::Hidden {
                self.ewmh_hidden.store(on, AtomicOrdering::Relaxed);
            } else if state == NetWmState::DemandsAttention {
                self.attention_writes.lock().unwrap().push((win, on));
            } else if matches!(state, NetWmState::Above | NetWmState::Below) {
                if state == NetWmState::Above
                    && self
                        .fail_next_above_write
                        .swap(false, AtomicOrdering::Relaxed)
                {
                    return Err(BackendError::Message("injected Above write failure".into()));
                }
                let mut flags = self.stacking_flags.lock().unwrap();
                let flags = flags.entry(win).or_default();
                if state == NetWmState::Above {
                    flags.0 = on;
                } else {
                    flags.1 = on;
                }
            }
            Ok(())
        }

        fn has_net_wm_state_flag(
            &self,
            win: WindowId,
            state: NetWmState,
        ) -> Result<bool, BackendError> {
            Ok(match state {
                NetWmState::Hidden => self.ewmh_hidden.load(AtomicOrdering::Relaxed),
                NetWmState::MaximizedVert => self.published_maximize(win).vert,
                NetWmState::MaximizedHorz => self.published_maximize(win).horz,
                _ => false,
            })
        }

        fn set_maximized_state(
            &self,
            win: WindowId,
            axes: MaximizeAxes,
        ) -> Result<(), BackendError> {
            if self
                .fail_next_maximized_write
                .swap(false, AtomicOrdering::Relaxed)
            {
                return Err(BackendError::Message(
                    "injected maximize write failure".into(),
                ));
            }
            let mut maximized = self.maximized.lock().unwrap();
            if axes.any() {
                maximized.insert(win, axes);
            } else {
                maximized.remove(&win);
            }
            self.maximized_writes.lock().unwrap().push((win, axes));
            Ok(())
        }
    }

    struct MapRestoreWindowOps {
        geometry: Mutex<Geometry>,
        decoration_styles: Mutex<Vec<(WindowId, u32, Pixel)>>,
        fail_position: AtomicBool,
        fail_configure: AtomicBool,
        fail_decoration_once: AtomicBool,
        compositor_disable_trace: Mutex<Vec<&'static str>>,
        restacks: Mutex<Vec<Vec<WindowId>>>,
        fail_next_restack: AtomicBool,
        /// Every window `close_window` was asked to close, in order.
        closed: Mutex<Vec<WindowId>>,
        /// Every passive button grab change, in order.
        button_grabs: Mutex<Vec<(WindowId, ButtonGrabCall)>>,
    }

    /// One passive button grab request, as `MapRestoreWindowOps` saw it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ButtonGrabCall {
        UngrabAll,
        AnyModifier,
        Grab { mods: Mods },
    }

    impl MapRestoreWindowOps {
        fn new() -> Self {
            Self {
                geometry: Mutex::new(Geometry {
                    x: 120,
                    y: 80,
                    w: 640,
                    h: 480,
                    border: 0,
                }),
                decoration_styles: Mutex::new(Vec::new()),
                fail_position: AtomicBool::new(false),
                fail_configure: AtomicBool::new(false),
                fail_decoration_once: AtomicBool::new(false),
                compositor_disable_trace: Mutex::new(Vec::new()),
                restacks: Mutex::new(Vec::new()),
                fail_next_restack: AtomicBool::new(false),
                closed: Mutex::new(Vec::new()),
                button_grabs: Mutex::new(Vec::new()),
            }
        }
    }

    impl WindowOps for MapRestoreWindowOps {
        fn set_position(&self, _win: WindowId, x: i32, y: i32) -> Result<(), BackendError> {
            if self.fail_position.swap(false, AtomicOrdering::Relaxed) {
                return Err(BackendError::Message(
                    "injected set-position failure".into(),
                ));
            }
            let mut geometry = self.geometry.lock().expect("map restore geometry lock");
            geometry.x = x;
            geometry.y = y;
            Ok(())
        }

        fn configure(
            &self,
            _win: WindowId,
            x: i32,
            y: i32,
            w: u32,
            h: u32,
            border: u32,
        ) -> Result<(), BackendError> {
            self.compositor_disable_trace
                .lock()
                .expect("compositor disable trace lock")
                .push("park");
            if self.fail_configure.load(AtomicOrdering::Relaxed) {
                return Err(BackendError::Message("injected parking failure".into()));
            }
            *self.geometry.lock().expect("map restore geometry lock") =
                Geometry { x, y, w, h, border };
            Ok(())
        }

        fn set_decoration_style(
            &self,
            win: WindowId,
            border_width: u32,
            border_color: Pixel,
        ) -> Result<(), BackendError> {
            self.decoration_styles
                .lock()
                .expect("decoration styles lock")
                .push((win, border_width, border_color));
            if self
                .fail_decoration_once
                .swap(false, AtomicOrdering::Relaxed)
            {
                return Err(BackendError::Message("injected decoration failure".into()));
            }
            Ok(())
        }

        fn raise_window(&self, _win: WindowId) -> Result<(), BackendError> {
            Ok(())
        }

        fn restack_windows(&self, windows: &[WindowId]) -> Result<(), BackendError> {
            self.restacks.lock().unwrap().push(windows.to_vec());
            if self.fail_next_restack.swap(false, AtomicOrdering::Relaxed) {
                return Err(BackendError::Message("injected restack failure".into()));
            }
            Ok(())
        }

        fn map_window(&self, _win: WindowId) -> Result<(), BackendError> {
            Ok(())
        }

        fn unmap_window(&self, _win: WindowId) -> Result<(), BackendError> {
            Ok(())
        }

        fn close_window(&self, win: WindowId) -> Result<CloseResult, BackendError> {
            self.closed.lock().unwrap().push(win);
            Ok(CloseResult::Graceful)
        }

        fn ungrab_all_buttons(&self, win: WindowId) -> Result<(), BackendError> {
            self.button_grabs
                .lock()
                .unwrap()
                .push((win, ButtonGrabCall::UngrabAll));
            Ok(())
        }

        fn grab_button_any_anymod(&self, win: WindowId, _mask: u32) -> Result<(), BackendError> {
            self.button_grabs
                .lock()
                .unwrap()
                .push((win, ButtonGrabCall::AnyModifier));
            Ok(())
        }

        fn grab_button(
            &self,
            win: WindowId,
            _button: u8,
            _mask: u32,
            mods: Mods,
        ) -> Result<(), BackendError> {
            self.button_grabs
                .lock()
                .unwrap()
                .push((win, ButtonGrabCall::Grab { mods }));
            Ok(())
        }

        fn set_input_focus(&self, _win: WindowId) -> Result<(), BackendError> {
            Ok(())
        }

        fn set_input_focus_root(&self) -> Result<(), BackendError> {
            Ok(())
        }

        fn get_window_attributes(&self, _win: WindowId) -> Result<WindowAttributes, BackendError> {
            Ok(WindowAttributes {
                override_redirect: false,
                map_state_viewable: true,
            })
        }

        fn get_geometry(&self, _win: WindowId) -> Result<Geometry, BackendError> {
            Ok(*self.geometry.lock().expect("map restore geometry lock"))
        }

        fn scan_windows(&self) -> Result<Vec<WindowId>, BackendError> {
            Ok(Vec::new())
        }

        fn flush(&self) -> Result<(), BackendError> {
            Ok(())
        }

        fn kill_client(&self, _win: WindowId) -> Result<(), BackendError> {
            Ok(())
        }

        fn apply_window_changes(
            &self,
            _win: WindowId,
            changes: WindowChanges,
        ) -> Result<(), BackendError> {
            let mut geometry = self.geometry.lock().expect("map restore geometry lock");
            if let Some(x) = changes.x {
                geometry.x = x;
            }
            if let Some(y) = changes.y {
                geometry.y = y;
            }
            if let Some(width) = changes.width {
                geometry.w = width;
            }
            if let Some(height) = changes.height {
                geometry.h = height;
            }
            if let Some(border_width) = changes.border_width {
                geometry.border = border_width;
            }
            Ok(())
        }
    }

    /// `DummyInputOps` with a tally, so a test can ask whether a panel
    /// actually took the pointer rather than assuming it did.
    #[derive(Default)]
    struct GrabSpyInputOps {
        pointer_grabs: AtomicUsize,
        pointer_drain_requests: AtomicU64,
        solar_query_enabled: std::sync::atomic::AtomicBool,
        solar_button_mask: AtomicU32,
        solar_pointer_child: Mutex<Option<WindowId>>,
        solar_query_fails: std::sync::atomic::AtomicBool,
        solar_grab_fails: std::sync::atomic::AtomicBool,
        pointer_ungrabs: AtomicUsize,
        allowed_events: Mutex<Vec<(crate::backend::api::AllowMode, u32)>>,
        /// Event-mask bits of the most recent grab; 0 before the first one.
        last_pointer_mask: AtomicU32,
        /// The position `get_pointer_position` reports; tests move the
        /// pointer by storing here.
        pointer: Mutex<(f64, f64)>,
    }

    impl InputOps for GrabSpyInputOps {
        fn request_pointer_event_drain(&self) -> Option<u64> {
            Some(
                self.pointer_drain_requests
                    .fetch_add(1, AtomicOrdering::Relaxed)
                    + 1,
            )
        }
        fn allow_events(
            &self,
            mode: crate::backend::api::AllowMode,
            time: u32,
        ) -> Result<(), BackendError> {
            self.allowed_events
                .lock()
                .expect("allow-events log")
                .push((mode, time));
            Ok(())
        }
        fn set_cursor(
            &self,
            _kind: crate::backend::common_define::StdCursorKind,
        ) -> Result<(), BackendError> {
            Ok(())
        }
        fn get_pointer_position(&self) -> Result<(f64, f64), BackendError> {
            Ok(*self.pointer.lock().expect("pointer position lock"))
        }
        fn grab_pointer(&self, mask: u32, _cursor: Option<u64>) -> Result<bool, BackendError> {
            self.pointer_grabs.fetch_add(1, AtomicOrdering::Relaxed);
            self.last_pointer_mask.store(mask, AtomicOrdering::Relaxed);
            Ok(!self.solar_grab_fails.load(AtomicOrdering::Relaxed))
        }
        fn ungrab_pointer(&self) -> Result<(), BackendError> {
            self.pointer_ungrabs.fetch_add(1, AtomicOrdering::Relaxed);
            Ok(())
        }
        fn query_pointer_root(&self) -> Result<(i32, i32, u16, u16), BackendError> {
            if self.solar_query_fails.load(AtomicOrdering::Relaxed) {
                return Err(BackendError::Message("pointer query failed".into()));
            }
            if !self.solar_query_enabled.load(AtomicOrdering::Relaxed) {
                return Ok((0, 0, 0, 0));
            }
            let (x, y) = *self.pointer.lock().unwrap();
            Ok((
                x as i32,
                y as i32,
                self.solar_button_mask.load(AtomicOrdering::Relaxed) as u16,
                0,
            ))
        }
        fn window_under_pointer(&self) -> Result<Option<WindowId>, BackendError> {
            Ok(*self.solar_pointer_child.lock().unwrap())
        }
    }

    #[derive(Default)]
    struct GrabSpyKeyOps {
        release_keysym: Option<KeySym>,
        solar_modifiers: AtomicU32,
        keyboard_grabs: AtomicUsize,
        keyboard_ungrabs: AtomicUsize,
    }

    impl KeyOps for GrabSpyKeyOps {
        fn grab_keys(
            &self,
            _root: WindowId,
            _bindings: &[(Mods, KeySym)],
        ) -> Result<(), BackendError> {
            Ok(())
        }

        fn clear_key_grabs(&self, _root: WindowId) -> Result<(), BackendError> {
            Ok(())
        }

        fn grab_keyboard(&self, _root: WindowId) -> Result<(), BackendError> {
            self.keyboard_grabs.fetch_add(1, AtomicOrdering::Relaxed);
            Ok(())
        }

        fn ungrab_keyboard(&self) -> Result<(), BackendError> {
            self.keyboard_ungrabs.fetch_add(1, AtomicOrdering::Relaxed);
            Ok(())
        }

        fn clean_mods(&self, raw_state: u16) -> Mods {
            if self.release_keysym.is_some() {
                Mods::from_bits_truncate(raw_state)
            } else {
                Mods::from_bits_truncate(self.solar_modifiers.load(AtomicOrdering::Relaxed) as _)
            }
        }

        fn keysym_from_keycode(&mut self, keycode: u8) -> Result<KeySym, BackendError> {
            Ok(self.release_keysym.unwrap_or(u32::from(keycode)))
        }

        fn clear_cache(&mut self) {}
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum AstronomyGestureEvent {
        Begin(f64, f64),
        Motion(f64, f64),
        Abort,
        End(AstronomyDragEnd),
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum SolarGestureEvent {
        Begin(f64, f64),
        Motion(f64, f64),
        Abort,
        End(bool),
    }

    struct RenderSpyBackend {
        expose_selected: Option<WindowId>,
        expose_moves: Vec<crate::backend::api::ExposeNavDirection>,
        swipe_active: bool,
        swipe_progress: Vec<(f32, i32)>,
        swipe_finishes: Vec<(bool, bool)>,
        astronomy_ready: bool,
        astronomy_hit: bool,
        astronomy_active: bool,
        astronomy_motion_fails: bool,
        astronomy_gestures: Vec<AstronomyGestureEvent>,
        astronomy_zooms: Vec<(f64, f64, f64)>,
        celestial_touring: bool,
        celestial_steps: Vec<(f64, f64, bool)>,
        solar_ready: bool,
        solar_hit: bool,
        solar_active: bool,
        solar_motion_fails: bool,
        solar_gestures: Vec<SolarGestureEvent>,
        solar_zooms: Vec<(f64, f64, f64)>,
        solar_returns: Vec<(f64, f64)>,
        solar_deltas: Vec<(f32, f32, f32)>,
        recording_region_updates: Vec<(i32, i32, u32, u32)>,
        recording_overlay_updates: Vec<Option<(i32, i32, u32, u32)>>,
        capture_hint_updates: Vec<Option<String>>,
        window_ops: MapRestoreWindowOps,
        input_ops: GrabSpyInputOps,
        property_ops: MapRestorePropertyOps,
        output_ops: DummyOutputOps,
        key_ops: GrabSpyKeyOps,
        cursor_provider: DummyCursorProvider,
        color_allocator: DummyColorAllocator,
        rendered_frames: usize,
        reflow_resets: Vec<WindowId>,
        scene_requests: usize,
        motion_requests: usize,
        needs_render: bool,
        compositor_enabled: bool,
        compositor_supported: bool,
        compositor_transitions: Vec<bool>,
        compositor_config_applies: usize,
        compositor_monitor_updates: usize,
        compositor_brightness: Vec<f32>,
        compositor_urgency: Vec<(WindowId, bool)>,
        compositor_pip_updates: Vec<(WindowId, bool)>,
        compositor_minimized_updates: Vec<(WindowId, bool)>,
        compositor_static_ensures: Vec<WindowId>,
        compositor_forgotten_visuals: Vec<WindowId>,
        dock_geometry_updates: Vec<(WindowId, Option<CompositorRect>)>,
        dock_preview_updates: Vec<(Option<WindowId>, Option<CompositorRect>)>,
        window_groups_pushes: Vec<Vec<crate::backend::compositor_common::window_tabs::TabGroup>>,
        clipboard_offers: Vec<String>,
        system_ui_hit: SystemUiHitTarget,
        scroll_epoch: u64,
        system_ui_scroll_t: Option<f32>,
        system_ui_hover_updates: Vec<Option<usize>>,
        system_ui_buttons: crate::backend::api::SystemUiButtonState,
        system_ui_updates: Vec<Option<crate::backend::api::SystemUiOverlay>>,
        system_ui_scale: Option<f32>,
        /// Every lock-shade payload pushed, newest last.
        monitor_shade_pushes: Vec<Vec<crate::backend::api::MonitorShade>>,
        x11_client_list: bool,
        pager_stacks: Vec<Vec<WindowId>>,
        /// Accept track-only drags and report every motion and release as
        /// part of one; off, the backend has no drag support at all.
        track_drags: bool,
        track_starts: usize,
        track_releases: usize,
        fail_track_start: bool,
        /// Every wobbly move delta, by window.
        move_deltas: Vec<WindowId>,
        /// Every snap-preview push, newest last.
        snap_previews: Vec<Option<(f32, f32, f32, f32)>>,
        /// What `interaction_geometry` reports for a tracked drag; `None`
        /// keeps the motion path from resyncing geometry or previewing.
        interaction_geometry: Option<(WindowId, i32, i32, u32, u32)>,
    }

    impl RenderSpyBackend {
        fn new() -> Self {
            Self {
                expose_selected: None,
                expose_moves: Vec::new(),
                swipe_active: false,
                swipe_progress: Vec::new(),
                swipe_finishes: Vec::new(),
                window_ops: MapRestoreWindowOps::new(),
                input_ops: GrabSpyInputOps::default(),
                property_ops: MapRestorePropertyOps::new(),
                output_ops: DummyOutputOps,
                key_ops: GrabSpyKeyOps::default(),
                cursor_provider: DummyCursorProvider,
                color_allocator: DummyColorAllocator,
                astronomy_ready: false,
                astronomy_hit: true,
                astronomy_active: false,
                astronomy_motion_fails: false,
                astronomy_gestures: Vec::new(),
                astronomy_zooms: Vec::new(),
                celestial_touring: false,
                celestial_steps: Vec::new(),
                solar_ready: false,
                solar_hit: true,
                solar_active: false,
                solar_motion_fails: false,
                solar_gestures: Vec::new(),
                solar_zooms: Vec::new(),
                solar_returns: Vec::new(),
                solar_deltas: Vec::new(),
                recording_region_updates: Vec::new(),
                recording_overlay_updates: Vec::new(),
                capture_hint_updates: Vec::new(),
                rendered_frames: 0,
                reflow_resets: Vec::new(),
                scene_requests: 0,
                motion_requests: 0,
                needs_render: true,
                compositor_enabled: true,
                compositor_supported: true,
                compositor_transitions: Vec::new(),
                compositor_config_applies: 0,
                compositor_monitor_updates: 0,
                compositor_brightness: Vec::new(),
                compositor_urgency: Vec::new(),
                compositor_pip_updates: Vec::new(),
                compositor_minimized_updates: Vec::new(),
                compositor_static_ensures: Vec::new(),
                compositor_forgotten_visuals: Vec::new(),
                dock_geometry_updates: Vec::new(),
                dock_preview_updates: Vec::new(),
                window_groups_pushes: Vec::new(),
                clipboard_offers: Vec::new(),
                system_ui_hit: SystemUiHitTarget::Unavailable,
                scroll_epoch: 0,
                system_ui_scroll_t: None,
                system_ui_hover_updates: Vec::new(),
                system_ui_buttons: Default::default(),
                system_ui_updates: Vec::new(),
                system_ui_scale: None,
                monitor_shade_pushes: Vec::new(),
                x11_client_list: false,
                pager_stacks: Vec::new(),
                track_drags: false,
                track_starts: 0,
                track_releases: 0,
                fail_track_start: false,
                move_deltas: Vec::new(),
                snap_previews: Vec::new(),
                interaction_geometry: None,
            }
        }
    }

    impl CompositorBenchmark for RenderSpyBackend {}
    impl BackendDiagnostics for RenderSpyBackend {}
    impl CompositorControl for RenderSpyBackend {
        fn compositor_celestial_tour(&mut self, _: f64, _: f64, active: bool) -> bool {
            if active && !(self.astronomy_ready || self.solar_ready) {
                return false;
            }
            self.celestial_touring = active;
            true
        }

        fn compositor_celestial_touring(&self) -> bool {
            self.celestial_touring
        }

        fn compositor_celestial_step(&mut self, x: f64, y: f64, forward: bool) -> bool {
            assert!(self.celestial_touring);
            self.celestial_steps.push((x, y, forward));
            // Simulate a throttled request after the first step.
            self.celestial_steps.len() == 1
        }

        fn compositor_astronomy_begin_drag(&mut self, x: f64, y: f64) -> bool {
            if !self.astronomy_ready || !self.astronomy_hit || self.astronomy_active {
                return false;
            }
            self.astronomy_active = true;
            self.astronomy_gestures
                .push(AstronomyGestureEvent::Begin(x, y));
            true
        }

        fn compositor_astronomy_abort_drag(&mut self) {
            if self.astronomy_active {
                self.astronomy_active = false;
                self.astronomy_gestures.push(AstronomyGestureEvent::Abort);
            }
        }

        fn compositor_astronomy_drag_motion(&mut self, x: f64, y: f64) -> bool {
            if !self.astronomy_ready || !self.astronomy_active || self.astronomy_motion_fails {
                return false;
            }
            self.astronomy_gestures
                .push(AstronomyGestureEvent::Motion(x, y));
            true
        }

        fn compositor_astronomy_drag_active(&self) -> bool {
            self.astronomy_ready && self.astronomy_active
        }

        fn compositor_astronomy_end_drag(&mut self, end: AstronomyDragEnd) {
            if self.astronomy_active {
                self.astronomy_active = false;
                self.astronomy_gestures
                    .push(AstronomyGestureEvent::End(end));
            }
        }

        fn compositor_astronomy_zoom(&mut self, x: f64, y: f64, steps: f64) -> bool {
            if !self.astronomy_ready || !self.astronomy_hit || self.astronomy_active {
                return false;
            }
            self.astronomy_zooms.push((x, y, steps));
            true
        }

        fn compositor_solar_system_interactive(&self) -> bool {
            self.solar_ready
        }

        fn compositor_solar_system_begin_drag(&mut self, x: f64, y: f64) -> bool {
            if !self.solar_ready || !self.solar_hit || self.solar_active {
                return false;
            }
            self.solar_active = true;
            self.solar_gestures.push(SolarGestureEvent::Begin(x, y));
            true
        }

        fn compositor_solar_system_abort_drag(&mut self) {
            if self.solar_active {
                self.solar_active = false;
                self.solar_gestures.push(SolarGestureEvent::Abort);
            }
        }

        fn compositor_solar_system_drag_motion(&mut self, x: f64, y: f64) -> bool {
            if !self.solar_ready || !self.solar_active || self.solar_motion_fails {
                return false;
            }
            self.solar_gestures.push(SolarGestureEvent::Motion(x, y));
            true
        }

        fn compositor_solar_system_drag_active(&self) -> bool {
            self.solar_ready && self.solar_active
        }

        fn compositor_solar_system_end_drag(&mut self, activate_click: bool) {
            if self.solar_active {
                self.solar_active = false;
                self.solar_gestures
                    .push(SolarGestureEvent::End(activate_click));
            }
        }

        fn compositor_solar_system_zoom(&mut self, x: f64, y: f64, steps: f64) -> bool {
            if !self.solar_ready || !self.solar_hit || self.solar_active {
                return false;
            }
            self.solar_zooms.push((x, y, steps));
            true
        }

        fn compositor_solar_system_leave_closeup(&mut self, x: f64, y: f64) -> bool {
            if !self.solar_ready || !self.solar_hit || self.solar_active {
                return false;
            }
            self.solar_returns.push((x, y));
            true
        }
        fn compositor_solar_system_camera_delta(&mut self, a: f32, e: f32, z: f32) -> bool {
            if !self.solar_ready {
                return false;
            }
            self.solar_deltas.push((a, e, z));
            true
        }
        fn compositor_apply_config(&mut self) {
            self.compositor_config_applies += 1;
        }

        fn compositor_set_brightness(&mut self, brightness: f32) {
            self.compositor_brightness.push(brightness);
        }
    }
    impl CompositorMedia for RenderSpyBackend {
        fn compositor_set_recording_region_overlay(
            &mut self,
            region: Option<(i32, i32, u32, u32)>,
        ) {
            self.recording_overlay_updates.push(region);
        }

        fn compositor_set_capture_hint(&mut self, hint: Option<String>) {
            self.capture_hint_updates.push(hint);
        }

        fn compositor_set_recording_region(&mut self, region: (i32, i32, u32, u32)) {
            self.recording_region_updates.push(region);
        }
    }
    impl CompositorWorkspaceEffects for RenderSpyBackend {
        fn compositor_reset_window_reflow(&mut self, window: WindowId) {
            self.reflow_resets.push(window);
        }

        fn compositor_control_center_scale(
            &self,
            _viewport: crate::backend::api::SystemUiViewport,
        ) -> Option<f32> {
            self.system_ui_scale
        }

        fn compositor_expose_select(&mut self, window: Option<WindowId>) {
            self.expose_selected = window;
        }
        fn compositor_expose_selected(&mut self) -> Option<WindowId> {
            self.expose_selected
        }
        fn compositor_expose_move(&mut self, direction: crate::backend::api::ExposeNavDirection) {
            self.expose_moves.push(direction);
        }
        fn compositor_cancel_scroll(&mut self) {
            self.scroll_epoch = self.scroll_epoch.wrapping_add(1);
        }
        fn compositor_scroll_epoch(&self) -> u64 {
            self.scroll_epoch
        }
        fn compositor_system_ui_row_height(&self) -> Option<f64> {
            (self.system_ui_hit != SystemUiHitTarget::Unavailable).then_some(20.0)
        }
        fn compositor_begin_workspace_swipe(&mut self, _rect: (i32, i32, u32, u32)) -> bool {
            self.swipe_active = true;
            true
        }
        fn compositor_update_workspace_swipe(&mut self, progress: f32, direction: i32) {
            self.swipe_progress.push((progress, direction));
        }
        fn compositor_end_workspace_swipe(&mut self, commit: bool, animate: bool) {
            if self.swipe_active {
                self.swipe_finishes.push((commit, animate));
            }
            self.swipe_active = false;
        }
        fn compositor_workspace_swipe_active(&self) -> bool {
            self.swipe_active
        }
        fn compositor_set_monitors(&mut self, _monitors: &[(u32, i32, i32, u32, u32, u32)]) {
            self.compositor_monitor_updates += 1;
        }

        fn compositor_set_monitor_shades(&mut self, shades: &[crate::backend::api::MonitorShade]) {
            self.monitor_shade_pushes.push(shades.to_vec());
        }

        fn compositor_set_snap_preview(&mut self, preview: Option<(f32, f32, f32, f32)>) {
            self.snap_previews.push(preview);
        }

        fn compositor_set_system_ui_buttons(
            &mut self,
            state: crate::backend::api::SystemUiButtonState,
        ) {
            self.system_ui_buttons = state;
        }

        fn compositor_set_system_ui_hover(&mut self, row: Option<usize>) {
            self.system_ui_hover_updates.push(row);
        }
        fn compositor_set_system_ui(
            &mut self,
            overlay: Option<crate::backend::api::SystemUiOverlay>,
        ) {
            self.system_ui_updates.push(overlay);
        }

        fn compositor_system_ui_hit_test(&self, _x: f64, _y: f64) -> SystemUiHitTarget {
            self.system_ui_hit
        }

        fn compositor_system_ui_scroll_t(&self, _y: f64) -> Option<f32> {
            self.system_ui_scroll_t.or(match self.system_ui_hit {
                SystemUiHitTarget::Scrollbar(t) => Some(t),
                _ => None,
            })
        }
    }
    impl CompositorWindowEffects for RenderSpyBackend {
        fn compositor_set_window_urgent(&mut self, window: WindowId, urgent: bool) {
            self.compositor_urgency.push((window, urgent));
        }

        fn compositor_notify_window_move_delta(&mut self, window: WindowId, _dx: f32, _dy: f32) {
            self.move_deltas.push(window);
        }

        fn compositor_set_window_pip(&mut self, window: WindowId, pip: bool) {
            self.compositor_pip_updates.push((window, pip));
        }

        fn compositor_set_window_groups(
            &mut self,
            groups: Vec<crate::backend::compositor_common::window_tabs::TabGroup>,
        ) {
            self.window_groups_pushes.push(groups);
        }

        fn compositor_set_window_minimized(&mut self, window: WindowId, minimized: bool) {
            self.compositor_minimized_updates.push((window, minimized));
        }

        fn compositor_ensure_minimized_window_visual(&mut self, window: WindowId) {
            self.compositor_static_ensures.push(window);
        }

        fn compositor_forget_minimized_window_visual(&mut self, window: WindowId) {
            self.compositor_forgotten_visuals.push(window);
        }

        fn compositor_set_window_dock_geometry(
            &mut self,
            window: WindowId,
            target: Option<CompositorRect>,
        ) {
            self.dock_geometry_updates.push((window, target));
        }

        fn compositor_set_minimized_window_preview(
            &mut self,
            window: Option<WindowId>,
            anchor: Option<CompositorRect>,
        ) {
            self.dock_preview_updates.push((window, anchor));
        }
    }
    impl CompositorAnnotation for RenderSpyBackend {}
    impl DisplayControl for RenderSpyBackend {}

    impl RenderScheduler for RenderSpyBackend {
        fn request_render(&mut self) {
            self.scene_requests += 1;
        }

        fn request_pointer_motion_render(&mut self) {
            self.motion_requests += 1;
        }

        fn has_compositor(&self) -> bool {
            self.compositor_enabled
        }

        fn compositor_needs_render(&self) -> bool {
            self.needs_render
        }
    }

    impl Backend for RenderSpyBackend {
        fn set_clipboard_text(&mut self, text: &str) -> bool {
            self.clipboard_offers.push(text.into());
            true
        }

        fn capabilities(&self) -> Capabilities {
            Capabilities {
                supports_client_list: self.x11_client_list,
                ..Capabilities::default()
            }
        }

        fn on_client_stacking_changed(&mut self, stack: &[WindowId]) -> Result<(), BackendError> {
            self.pager_stacks.push(stack.to_vec());
            Ok(())
        }

        fn root_window(&self) -> Option<WindowId> {
            Some(WindowId::from_raw(0))
        }

        fn as_any(&self) -> &dyn Any {
            self
        }

        fn check_existing_wm(&self) -> Result<(), BackendError> {
            Ok(())
        }

        fn window_ops(&self) -> &dyn WindowOps {
            &self.window_ops
        }

        fn input_ops(&self) -> &dyn InputOps {
            &self.input_ops
        }

        fn property_ops(&self) -> &dyn PropertyOps {
            &self.property_ops
        }

        fn output_ops(&self) -> &dyn OutputOps {
            &self.output_ops
        }

        fn key_ops(&self) -> &dyn KeyOps {
            &self.key_ops
        }

        fn key_ops_mut(&mut self) -> &mut dyn KeyOps {
            &mut self.key_ops
        }

        fn cursor_provider(&mut self) -> &mut dyn CursorProvider {
            &mut self.cursor_provider
        }

        fn color_allocator(&mut self) -> &mut dyn ColorAllocator {
            &mut self.color_allocator
        }

        fn run(&mut self, _handler: &mut dyn EventHandler) -> Result<(), BackendError> {
            Ok(())
        }

        fn begin_track(
            &mut self,
            _win: WindowId,
            _intent: InteractionAction,
        ) -> Result<bool, BackendError> {
            self.track_starts += 1;
            if self.fail_track_start {
                return Err(BackendError::Message("injected track start failure".into()));
            }
            Ok(self.track_drags)
        }

        fn handle_motion(&mut self, _x: f64, _y: f64, _time: u32) -> Result<bool, BackendError> {
            Ok(self.track_drags)
        }

        fn interaction_geometry(&self) -> Option<(WindowId, i32, i32, u32, u32)> {
            self.interaction_geometry
        }

        fn handle_button_release(&mut self, _time: u32) -> Result<bool, BackendError> {
            self.track_releases += 1;
            Ok(self.track_drags)
        }

        fn compositor_render_frame(
            &mut self,
            _scene: &[(u64, i32, i32, u32, u32)],
            _focused_window: Option<u64>,
        ) -> Result<bool, BackendError> {
            self.rendered_frames += 1;
            Ok(true)
        }

        fn set_compositor_enabled(&mut self, enabled: bool) -> Result<bool, BackendError> {
            if !enabled {
                self.window_ops
                    .compositor_disable_trace
                    .lock()
                    .expect("compositor disable trace lock")
                    .push("disable");
            }
            self.compositor_transitions.push(enabled);
            if !self.compositor_supported || self.compositor_enabled == enabled {
                return Ok(false);
            }
            self.compositor_enabled = enabled;
            Ok(true)
        }
    }

    // Tests built on this helper observe the global `CONFIG`, which unit-test
    // builds pin to `Config::default()` (see the `CONFIG` static in
    // src/config.rs): the developer's own ~/.config/jwm file must not change
    // test behavior. Do not read the host config here; if a test needs a
    // non-default value, set it up explicitly in the test itself.
    fn empty_jwm() -> Jwm {
        Jwm {
            state: WMState::new(),
            runtime_backend: "test".into(),
            started_at: std::time::Instant::now(),
            s_w: 0,
            s_h: 0,
            running: AtomicBool::new(true),
            is_restarting: AtomicBool::new(false),
            restart_state: crate::jwm::restart_state::PendingRestartState::default(),
            remote_resize_grants: Default::default(),
            snap_restore_guards: Default::default(),
            eva: Default::default(),
            last_mouse_root: (0.0, 0.0),
            drag_ctl: None,
            wallpaper_drag: None,
            tab_drag: None,
            control_slider_drag: None,
            system_ui_scroll_drag_x: None,
            system_ui_scroll_drag_t: None,
            system_ui_query_replace: false,
            message: SharedMessage::default(),
            secondary_bars: HashMap::new(),
            desktop_shell: Default::default(),
            secondary_bar_failures: HashMap::new(),
            secondary_bar_retry_after: HashMap::new(),
            transient_children: crate::jwm::process::TransientChildSupervisor::default(),
            last_key_grab_refresh_at: None,
            pending_bar_updates: HashSet::new(),
            minimized_projection_epochs: HashMap::new(),
            reconciled_minimized_target_generations: HashMap::new(),
            minimized_dock_shelves: HashMap::new(),
            active_minimized_preview: None,
            active_minimized_preview_generation: None,
            suppress_mouse_focus_until: None,
            suppress_layout_animation: false,
            last_stacking: SecondaryMap::new(),
            scratchpads: HashMap::new(),
            scratchpad_pending: crate::jwm::scratchpad_pending::ScratchpadPendingRegistry::default(
            ),
            closed_placements: crate::jwm::closed_placement::ClosedPlacementMemory::default(),
            window_preferences: crate::jwm::window_preferences::WindowPreferences::default(),
            jwm_launches: crate::jwm::closed_placement::JwmLaunchRegistry::default(),
            animations: AnimationManager::new(),
            terminal_focus_trace: Default::default(),
            hidden_client_park_retries: crate::jwm::monitor::HiddenClientParkRetries::default(),
            key_bindings: Vec::new(),
            shortcut_passthrough_owner: None,
            chord_compiled: None,
            chord_armed_until: None,
            do_not_disturb: false,
            debug_hud_on: false,
            external_struts: HashMap::new(),
            ipc_server: None,
            update_readiness: None,
            async_update_notifier: None,
            config_reload_tracker: crate::jwm::lifecycle::ConfigReloadTracker::new(None),
            config_last_modified: None,
            config_reload_debounce: None,
            config_reload_count: 0,
            config_reload_last_unix_ms: None,
            config_reload_last_success: None,
            config_reload_last_error: None,
            layout_persist_dirty: None,
            override_redirect_windows: HashSet::new(),
            or_window_geometries: HashMap::new(),
            scrolling_states: HashMap::new(),
            render_buffers: Default::default(),
            last_night_light_update: None,
            night_light_override: None,
            last_battery_poll: None,
            last_idle_poll: None,
            last_idle_for: None,
            idle: crate::jwm::features::idle::IdleTracker::default(),
            idle_inhibited: false,
            system_ui_dirty: false,
            server_saver_suppressed: false,
            features: FeatureStates::new(),
            event_coalescer:
                crate::backend::compositor_common::event_coalescer::EventCoalescer::new(),
            pending_pings: HashMap::new(),
            unresponsive_windows: HashSet::new(),
            last_ping_time: None,
            last_user_activity_time: 0,
        }
    }

    fn jwm_with_transition_client() -> (Jwm, ClientKey, WindowId) {
        use crate::core::models::WMClient;

        let mut jwm = empty_jwm();
        let window = WindowId::from_raw(0xc011_005e);
        let mut client = WMClient::new(window);
        client.geometry.x = 300;
        client.geometry.y = 200;
        client.geometry.w = 900;
        client.geometry.h = 600;
        client.geometry.border_w = 6;
        client.state.is_urgent = true;
        client.state.is_pip = true;
        let client_key = jwm.insert_client(client);
        (jwm, client_key, window)
    }

    #[test]
    fn daily_wallpaper_refresh_is_lightweight_and_date_driven() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let now = std::time::Instant::now();
        let second = std::time::Duration::from_secs(1);
        let paths = vec!["a".to_string(), "b".to_string()];
        jwm.configure_wallpaper_rotation_at(&mut backend, "daily", &paths, now, 100);
        assert_eq!(backend.compositor_monitor_updates, 1);
        jwm.poll_wallpaper_rotation_at(&mut backend, now, 101);
        jwm.poll_wallpaper_rotation_at(&mut backend, now + second, 100);
        assert_eq!(backend.compositor_monitor_updates, 1);
        jwm.poll_wallpaper_rotation_at(&mut backend, now + second * 2, 101);
        jwm.poll_wallpaper_rotation_at(&mut backend, now + second * 3, 99);
        assert_eq!(backend.compositor_monitor_updates, 3);
        jwm.configure_wallpaper_rotation_at(&mut backend, "daily", &paths, now, 99);
        assert_eq!(backend.compositor_monitor_updates, 3);
        jwm.configure_wallpaper_rotation_at(&mut backend, "daily", &["c".to_string()], now, 99);
        assert_eq!(backend.compositor_monitor_updates, 4);
        jwm.configure_wallpaper_rotation_at(&mut backend, "off", &paths, now, 99);
        assert_eq!(backend.compositor_monitor_updates, 5);
        assert_eq!(jwm.features.wallpaper_rotation.next_wakeup(now), None);
        jwm.poll_wallpaper_rotation_at(&mut backend, now + second * 4, 102);
        assert_eq!(backend.compositor_monitor_updates, 5);
        assert_eq!(backend.compositor_config_applies, 0);
    }

    #[test]
    fn common_update_reaps_spawned_transient_without_sigchld() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.spawn(
            &mut backend,
            &WMArgEnum::StringVec(vec!["/bin/true".into()]),
        )
        .unwrap();
        assert!(!jwm.transient_children.is_empty());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !jwm.transient_children.is_empty() && std::time::Instant::now() < deadline {
            EventHandler::update(&mut jwm, &mut backend).unwrap();
            if !jwm.transient_children.is_empty() {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }

        assert!(jwm.transient_children.is_empty());
    }

    #[test]
    fn headless_periodic_deadlines_are_consumed_and_stop_being_zero() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        backend.compositor_enabled = false;
        assert_eq!(
            <Jwm as EventHandler>::next_wakeup(&jwm),
            Some(std::time::Duration::ZERO)
        );
        assert!(<Jwm as EventHandler>::needs_tick(&jwm));

        EventHandler::update(&mut jwm, &mut backend).unwrap();

        assert!(<Jwm as EventHandler>::next_wakeup(&jwm).is_some_and(|delay| !delay.is_zero()));
        assert!(!<Jwm as EventHandler>::needs_tick(&jwm));
    }

    fn settled_policy_tick_fixture() -> (Jwm, RenderSpyBackend) {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        // Consume startup maintenance without scheduling compositor work or
        // its connectivity worker. This is the same settled state as the
        // ordinary headless-deadline regression above.
        backend.compositor_enabled = false;
        EventHandler::update(&mut jwm, &mut backend).unwrap();
        assert!(<Jwm as EventHandler>::next_wakeup(&jwm).is_some_and(|delay| !delay.is_zero()));
        assert!(!<Jwm as EventHandler>::needs_tick(&jwm));
        (jwm, backend)
    }

    #[test]
    fn settled_expose_does_not_request_continuous_policy_ticks() {
        let (mut jwm, _backend) = settled_policy_tick_fixture();
        for active in [true, false, true, false] {
            jwm.features.expose_active = active;
            assert!(
                !<Jwm as EventHandler>::needs_tick(&jwm),
                "Expose presence alone must not keep the policy loop at frame cadence"
            );
            assert!(<Jwm as EventHandler>::next_wakeup(&jwm).is_some_and(|delay| !delay.is_zero()));
        }
    }

    #[test]
    fn settled_overview_sleeps_but_drag_damage_and_release_can_wake_it() {
        let (mut jwm, mut backend) = settled_policy_tick_fixture();
        jwm.features.overview.active = true;
        jwm.features.overview.pointer_grabbed = true;
        backend.compositor_enabled = true;
        for (dirty, frames) in [(false, 0), (true, 1), (false, 1), (true, 2), (false, 2)] {
            backend.needs_render = dirty;
            assert!(!<Jwm as EventHandler>::needs_tick(&jwm));
            assert!(<Jwm as EventHandler>::next_wakeup(&jwm).is_some_and(|d| !d.is_zero()));
            EventHandler::render_compositor_immediate(&mut jwm, &mut backend);
            assert_eq!(backend.rendered_frames, frames);
        }
        // Independent demands still take precedence over a stationary prism.
        use crate::core::layout::LayoutEnum;
        use crate::jwm::features::{LayoutPickerState, SystemUiState};
        jwm.features.system_ui =
            SystemUiState::LayoutPicker(LayoutPickerState::new(&LayoutEnum::TILE));
        assert!(<Jwm as EventHandler>::needs_tick(&jwm));
    }

    #[test]
    fn settled_expose_preserves_independent_policy_tick_demands() {
        use crate::core::animation::{AnimationKind, Easing};
        use crate::core::layout::LayoutEnum;
        use crate::core::models::WMClient;
        use crate::core::types::Rect;
        use crate::jwm::features::deferred_grab::{DeferredGrab, DeferredGrabAction};
        use crate::jwm::features::{LayoutPickerState, SystemUiState};

        let (mut jwm, _backend) = settled_policy_tick_fixture();
        jwm.features.expose_active = true;
        assert!(!<Jwm as EventHandler>::needs_tick(&jwm));

        jwm.features.system_ui =
            SystemUiState::LayoutPicker(LayoutPickerState::new(&LayoutEnum::TILE));
        assert!(
            <Jwm as EventHandler>::needs_tick(&jwm),
            "layout picker keeps ticking"
        );
        jwm.features.system_ui.cancel();
        assert!(!<Jwm as EventHandler>::needs_tick(&jwm));

        let client = jwm
            .state
            .clients
            .insert(WMClient::new(WindowId::from_raw(0xe001)));
        jwm.animations.start(
            client,
            Rect::new(0, 0, 100, 100),
            Rect::new(20, 10, 100, 100),
            std::time::Duration::from_secs(1),
            Easing::Linear,
            AnimationKind::Layout,
        );
        assert!(
            <Jwm as EventHandler>::needs_tick(&jwm),
            "layout animations keep ticking"
        );
        jwm.animations.remove(client);
        jwm.state.clients.remove(client);
        assert!(!<Jwm as EventHandler>::needs_tick(&jwm));

        jwm.features.deferred_grab = Some(DeferredGrab::new(
            DeferredGrabAction::Screenshot {
                output_path: "unused.png".into(),
            },
            std::time::Instant::now(),
        ));
        assert!(
            <Jwm as EventHandler>::needs_tick(&jwm),
            "a pending grab keeps retrying"
        );
        jwm.features.deferred_grab = None;
        assert!(!<Jwm as EventHandler>::needs_tick(&jwm));

        let last_battery_poll = jwm.last_battery_poll.take();
        assert!(
            <Jwm as EventHandler>::needs_tick(&jwm),
            "due maintenance still wakes"
        );
        assert_eq!(
            <Jwm as EventHandler>::next_wakeup(&jwm),
            Some(std::time::Duration::ZERO)
        );
        jwm.last_battery_poll = last_battery_poll;
        assert!(!<Jwm as EventHandler>::needs_tick(&jwm));
    }

    #[test]
    fn settled_expose_renders_compositor_demand_without_policy_ticks() {
        let (mut jwm, mut backend) = settled_policy_tick_fixture();
        jwm.features.expose_active = true;
        backend.compositor_enabled = true;
        backend.needs_render = false;
        assert!(!<Jwm as EventHandler>::needs_tick(&jwm));

        EventHandler::render_compositor_immediate(&mut jwm, &mut backend);
        assert_eq!(backend.rendered_frames, 0);

        // Expose entry/exit, hover, selection and client damage belong to
        // compositor demand. Each can request a frame without a policy tick.
        for expected in 1..=3 {
            backend.needs_render = true;
            assert!(!<Jwm as EventHandler>::needs_tick(&jwm));
            EventHandler::render_compositor_immediate(&mut jwm, &mut backend);
            assert_eq!(backend.rendered_frames, expected);

            // The spy does not advance real effects, so settle its flag by
            // hand as the compositor does after completing those frames.
            backend.needs_render = false;
            EventHandler::render_compositor_immediate(&mut jwm, &mut backend);
            assert_eq!(backend.rendered_frames, expected);
        }
    }

    #[test]
    fn event_handler_trait_object_delegates_immediate_render_to_jwm() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();

        let handler: &mut dyn EventHandler = &mut jwm;
        handler.render_compositor_immediate(&mut backend);

        assert_eq!(backend.rendered_frames, 1);
    }

    /// A window manager with one monitor and two tiled clients sharing its
    /// tab bar — the least `build_window_groups` needs to produce a group.
    fn jwm_with_tab_group() -> (Jwm, crate::jwm::MonitorKey, ClientKey, ClientKey) {
        use crate::core::models::WMClient;

        let mut jwm = empty_jwm();
        let mut monitor = jwm.createmon(true);
        monitor.geometry.m_w = 1920;
        monitor.geometry.m_h = 1080;
        monitor.geometry.w_w = 1920;
        monitor.geometry.w_h = 1080;
        let monitor_key = jwm.insert_monitor(monitor);
        jwm.state.sel_mon = Some(monitor_key);
        jwm.s_w = 1920;
        jwm.s_h = 1080;

        let mut keys = Vec::new();
        for raw in [0x301, 0x302] {
            let mut client = WMClient::new(WindowId::from_raw(raw));
            client.mon = Some(monitor_key);
            client.state.tags = 0b01;
            client.geometry.w = 800;
            client.geometry.h = 600;
            let client_key = jwm.insert_client(client);
            jwm.attach_to_monitor(client_key, monitor_key);
            keys.push(client_key);
        }
        (jwm, monitor_key, keys[0], keys[1])
    }

    #[test]
    fn a_keymap_change_regrabs_the_focused_clients_buttons() {
        let (mut jwm, monitor_key, first, second) = jwm_with_tab_group();
        jwm.state.monitors[monitor_key].sel = Some(first);
        let focused = jwm.state.clients[first].win;
        let unfocused = jwm.state.clients[second].win;
        let mut backend = RenderSpyBackend::new();

        // Moving Num_Lock to another modifier bit sends MappingNotify. The
        // focused window's ClkClientWin grabs resolved NumLock when focus
        // arrived, so they have to be made again against the new bit, or
        // Super+click stops moving that window while NumLock is on.
        jwm.handle_event(&mut backend, BackendEvent::MappingNotify)
            .unwrap();

        let grabs = backend.window_ops.button_grabs.lock().unwrap().clone();
        assert_eq!(
            grabs.first(),
            Some(&(focused, ButtonGrabCall::UngrabAll)),
            "the stale grabs are dropped before new ones are made"
        );
        let numlock_regrabbed = grabs.iter().any(|&(win, call)| match call {
            ButtonGrabCall::Grab { mods } => win == focused && mods.contains(Mods::NUMLOCK),
            _ => false,
        });
        assert!(
            numlock_regrabbed,
            "the NumLock variants are grabbed again: {grabs:?}"
        );
        assert!(
            grabs.iter().all(|&(win, _)| win != unfocused),
            "unfocused clients hold AnyModifier grabs that NumLock does not affect"
        );
    }

    #[test]
    fn a_keymap_change_with_nothing_focused_grabs_no_buttons() {
        let (mut jwm, _monitor_key, _first, _second) = jwm_with_tab_group();
        let mut backend = RenderSpyBackend::new();

        jwm.handle_event(&mut backend, BackendEvent::MappingNotify)
            .unwrap();

        assert!(backend.window_ops.button_grabs.lock().unwrap().is_empty());
    }

    #[test]
    fn window_groups_change_opens_the_render_gate() {
        let (mut jwm, monitor_key, first, second) = jwm_with_tab_group();
        let mut backend = RenderSpyBackend::new();
        // The X11 regression this guards: window map/unmap frames rendered
        // from tick_animations consumed the compositor's needs_render flag
        // without delivering tab groups, so the strip stayed stale until an
        // unrelated event reopened the gate. A groups change must open it on
        // its own.
        backend.needs_render = false;

        jwm.render_pending_frame(&mut backend);
        assert_eq!(backend.rendered_frames, 1);
        assert_eq!(backend.window_groups_pushes.len(), 1);
        assert_eq!(backend.window_groups_pushes[0].len(), 1);
        assert_eq!(backend.window_groups_pushes[0][0].tabs.len(), 2);

        // Nothing changed: the gate stays closed and a still desktop renders
        // nothing — the push is change-gated, not per-call.
        jwm.render_pending_frame(&mut backend);
        assert_eq!(backend.rendered_frames, 1);
        assert_eq!(backend.window_groups_pushes.len(), 1);

        // A content-only change (the focused cell moved) still repaints.
        if let Some(monitor) = jwm.state.monitors.get_mut(monitor_key) {
            monitor.set_selected_client_for_current_tag(Some(second));
        }
        jwm.render_pending_frame(&mut backend);
        assert_eq!(backend.rendered_frames, 2);
        assert_eq!(backend.window_groups_pushes.len(), 2);
        assert!(backend.window_groups_pushes[1][0].tabs[1].active);

        // Dropping below two tiled windows withdraws the bar immediately.
        jwm.state.clients.remove(second);
        if let Some(list) = jwm.state.monitor_clients.get_mut(monitor_key) {
            list.retain(|&key| key != second);
        }
        if let Some(monitor) = jwm.state.monitors.get_mut(monitor_key) {
            monitor.set_selected_client_for_current_tag(Some(first));
        }
        jwm.render_pending_frame(&mut backend);
        assert_eq!(backend.rendered_frames, 3);
        assert_eq!(backend.window_groups_pushes.len(), 3);
        assert!(backend.window_groups_pushes[2].is_empty());
    }

    #[test]
    fn damage_render_path_delivers_pending_window_groups() {
        let (mut jwm, ..) = jwm_with_tab_group();
        let mut backend = RenderSpyBackend::new();
        // tick_animations renders damage frames without consulting the gate
        // in render_pending_frame; it must deliver groups before drawing or
        // the X11 strip lags one change behind.
        backend.needs_render = true;

        jwm.tick_animations(&mut backend);

        assert_eq!(backend.rendered_frames, 1);
        assert_eq!(backend.window_groups_pushes.len(), 1);
        assert_eq!(backend.window_groups_pushes[0][0].tabs.len(), 2);
    }

    #[test]
    fn ping_responses_clear_liveness_without_scheduling_idle_frames() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let window = WindowId::from_raw(41);
        jwm.pending_pings.insert(window, std::time::Instant::now());
        jwm.unresponsive_windows.insert(window);
        for _ in 0..2 {
            jwm.handle_event(&mut backend, BackendEvent::PingResponse { window })
                .unwrap();
        }
        assert!(!jwm.pending_pings.contains_key(&window));
        assert!(!jwm.unresponsive_windows.contains(&window));
        assert_eq!(backend.scene_requests, 0);
        assert_eq!(backend.motion_requests, 0);
    }

    #[test]
    fn ping_schedule_uses_exact_send_and_timeout_boundaries() {
        let now = std::time::Instant::now();
        assert_eq!(ping_schedule_next_wakeup(None, false, [], now), None);
        assert_eq!(
            ping_schedule_next_wakeup(None, true, [], now),
            Some(std::time::Duration::ZERO)
        );
        assert_eq!(
            ping_schedule_next_wakeup(
                Some(now),
                true,
                [now - PING_TIMEOUT + std::time::Duration::from_millis(1)],
                now,
            ),
            Some(std::time::Duration::from_millis(1))
        );
        assert_eq!(
            ping_schedule_next_wakeup(Some(now - PING_INTERVAL), true, [now - PING_TIMEOUT], now,),
            Some(std::time::Duration::ZERO)
        );
        assert_eq!(
            ping_schedule_next_wakeup(Some(now + std::time::Duration::from_secs(1)), true, [], now,),
            Some(PING_INTERVAL),
            "a future timestamp must not underflow"
        );
    }

    #[test]
    fn the_lock_screen_clock_wakes_at_the_next_minute_boundary_only_while_locked() {
        let half_past_the_minute = std::time::UNIX_EPOCH + std::time::Duration::from_secs(90);
        assert_eq!(
            lock_screen_clock_wakeup(true, half_past_the_minute),
            Some(std::time::Duration::from_secs(30) + LOCK_SCREEN_CLOCK_MARGIN)
        );
        // Exactly on the boundary the wait is a full minute, never zero — the
        // row already shows this minute.
        let on_the_minute = std::time::UNIX_EPOCH + std::time::Duration::from_secs(120);
        assert_eq!(
            lock_screen_clock_wakeup(true, on_the_minute),
            Some(std::time::Duration::from_secs(60) + LOCK_SCREEN_CLOCK_MARGIN)
        );
        // Unlocked sessions schedule nothing: the minute wakeups stop with
        // the lock.
        assert_eq!(lock_screen_clock_wakeup(false, half_past_the_minute), None);
    }

    #[test]
    fn the_lock_screen_clock_term_joins_maintenance_only_while_locked() {
        use crate::jwm::features::SystemUiState;

        let mut jwm = empty_jwm();
        assert_eq!(jwm.lock_screen_clock_next_wakeup(), None);

        jwm.features.system_ui = SystemUiState::lock();
        let wakeup = jwm.lock_screen_clock_next_wakeup();
        assert!(
            wakeup.is_some_and(|delay| delay > std::time::Duration::ZERO
                && delay <= std::time::Duration::from_secs(60) + LOCK_SCREEN_CLOCK_MARGIN),
            "a locked session wakes at the next minute boundary, got {wakeup:?}"
        );

        jwm.features.system_ui = SystemUiState::Inactive;
        assert_eq!(jwm.lock_screen_clock_next_wakeup(), None);
    }

    #[test]
    fn launcher_and_lock_lease_a_disabled_compositor_then_restore_black_mode() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        backend.compositor_enabled = false;

        jwm.app_launcher(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(jwm.features.system_ui.is_active());
        assert!(jwm.features.system_ui_temporary_compositor);
        assert!(backend.compositor_enabled);
        jwm.close_system_ui(&mut backend);
        assert!(!backend.compositor_enabled);
        assert!(!jwm.features.system_ui_temporary_compositor);

        jwm.lock_screen(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(jwm.features.system_ui.is_locked());
        assert!(backend.compositor_enabled);
        jwm.close_system_ui(&mut backend);

        assert!(!backend.compositor_enabled);
        assert_eq!(backend.compositor_transitions, [true, false, true, false]);
    }

    #[test]
    fn partial_system_ui_enable_is_owned_by_the_lease_and_restored_to_native() {
        let (mut jwm, _client, _window) = jwm_with_transition_client();
        let mut backend = RenderSpyBackend::new();
        backend.compositor_enabled = false;
        backend.x11_client_list = true;
        backend
            .window_ops
            .fail_decoration_once
            .store(true, AtomicOrdering::Relaxed);

        jwm.app_launcher(&mut backend, &WMArgEnum::Int(0))
            .expect("a backend that reached ON can still host the panel");

        assert!(backend.compositor_enabled);
        assert!(jwm.features.system_ui.is_active());
        assert!(jwm.features.system_ui_temporary_compositor);
        assert_eq!(backend.compositor_transitions, [true]);
        assert_eq!(jwm.features.compositor_transition.attempts, 1);
        assert_eq!(jwm.features.compositor_transition.last_success, Some(false));

        jwm.close_system_ui(&mut backend);

        assert!(!backend.compositor_enabled);
        assert!(!jwm.features.system_ui.is_active());
        assert!(!jwm.features.system_ui_temporary_compositor);
        assert_eq!(backend.compositor_transitions, [true, false]);
        assert_eq!(jwm.features.compositor_transition.attempts, 2);
        assert_eq!(
            jwm.features.compositor_transition.last_requested_active,
            Some(false)
        );
        assert_eq!(jwm.features.compositor_transition.last_success, Some(true));
    }

    #[test]
    fn a_ui_action_closes_the_panel_it_opened_and_replaces_anyone_else_s() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();

        jwm.app_launcher(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(jwm.features.system_ui.is_launcher());

        // The panels are mutually exclusive, so another panel's key takes the
        // screen over rather than reading as a dropped keypress. This is
        // Alt+F10 over Alt+F9's calendar.
        jwm.calendar(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(jwm.features.system_ui.is_calendar());

        // The action that opened it still takes it back down.
        jwm.calendar(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(!jwm.features.system_ui.is_active());

        jwm.app_launcher(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(jwm.features.system_ui.is_launcher());
        jwm.app_launcher(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(!jwm.features.system_ui.is_active());
    }

    #[test]
    fn theme_geometry_updates_do_not_recreate_hover_without_pointer_motion() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = crate::jwm::features::SystemUiState::appearance_picker(
            &crate::config::Config::default(),
        );
        jwm.features.system_ui.jump_selection(false);
        jwm.features.system_ui.move_selection(12);
        let selected = jwm
            .features
            .system_ui
            .selected_appearance_choice()
            .unwrap()
            .to_owned();
        jwm.last_mouse_root = (300.0, 250.0);
        backend.system_ui_hit = SystemUiHitTarget::Item(1, 0.0);
        <Jwm as WMController>::on_motion_notify(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            300.0,
            250.0,
            0,
        );
        assert_eq!(backend.system_ui_hover_updates.last(), Some(&None));
        assert_eq!(
            jwm.features.system_ui.selected_appearance_choice(),
            Some(selected.as_str())
        );
        <Jwm as WMController>::on_motion_notify(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            301.0,
            250.0,
            1,
        );
        assert_eq!(backend.system_ui_hover_updates.last(), Some(&Some(1)));
        assert_eq!(
            jwm.features.system_ui.selected_appearance_choice(),
            Some(selected.as_str())
        );
    }

    #[test]
    fn system_ui_buttons_keep_capture_on_the_original_action_and_cancel_on_exit() {
        use crate::backend::api::PreviewAction::{Revert, Save};
        use xbar_core::components::Interaction::{Hover, Press, Rest};
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = crate::jwm::features::SystemUiState::appearance_picker(
            &crate::config::Config::default(),
        );
        jwm.features.system_ui.prefill_appearance_query("motion");
        let selected = jwm
            .features
            .system_ui
            .selected_appearance_choice()
            .unwrap()
            .to_string();
        let target = HitTarget::Background { output: None };
        let button = SystemUiButton::Preview(Save);
        backend.system_ui_hit = SystemUiHitTarget::PreviewAction(Save);
        jwm.on_motion_notify(&mut backend, target, 40., 30., 0);
        assert_eq!(backend.system_ui_buttons.interaction(button), Hover);
        capture_press(&mut jwm, &mut backend, 40., 30.);
        assert_eq!(backend.system_ui_buttons.interaction(button), Press);
        // A second press and release must neither execute the original action
        // nor transfer capture to the new button.
        backend.system_ui_hit = SystemUiHitTarget::PreviewAction(Revert);
        jwm.on_motion_notify(&mut backend, target, 80., 30., 1);
        assert_eq!(backend.system_ui_buttons.interaction(button), Rest);
        assert_eq!(
            backend
                .system_ui_buttons
                .interaction(SystemUiButton::Preview(Revert)),
            Rest
        );
        jwm.on_button_press(&mut backend, target, 0, 2, 2);
        jwm.on_button_release(&mut backend, target, 2, 3);
        assert_eq!(jwm.features.system_ui_button_down, Some(button));
        backend.system_ui_hit = SystemUiHitTarget::Item(1, 0.);
        jwm.on_motion_notify(&mut backend, target, 80., 50., 4);
        assert_eq!(backend.system_ui_hover_updates.last(), Some(&None));
        backend.system_ui_hit = SystemUiHitTarget::PreviewAction(Revert);
        capture_release(&mut jwm, &mut backend, 80., 30.);
        assert_eq!(backend.system_ui_buttons, SystemUiButtonState::default());
        assert!(jwm.features.system_ui_button_down.is_none());
        assert!(jwm.features.system_ui.is_appearance_picker());
        assert_eq!(
            jwm.features.system_ui.selected_appearance_choice(),
            Some(selected.as_str())
        );
        assert!(backend.system_ui_updates.is_empty());
    }

    #[test]
    fn system_ui_clear_cannot_cross_a_repaint_or_a_panel_handover() {
        use crate::jwm::features::SystemUiState;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = SystemUiState::info("First", vec!["Alpha".into()]);
        jwm.features.system_ui.push_char('a');
        for end in [
            SystemUiHitTarget::Unavailable,
            SystemUiHitTarget::Outside,
            SystemUiHitTarget::Panel,
        ] {
            backend.system_ui_hit = SystemUiHitTarget::QueryClear;
            capture_press(&mut jwm, &mut backend, 10., 10.);
            backend.system_ui_hit = end;
            capture_release(&mut jwm, &mut backend, 40., 30.);
            assert_eq!(jwm.features.system_ui.search_query(), Some("a"));
            assert_eq!(backend.system_ui_buttons, SystemUiButtonState::default());
        }
        backend.system_ui_hit = SystemUiHitTarget::QueryClear;
        capture_press(&mut jwm, &mut backend, 10., 10.);
        jwm.app_launcher(&mut backend, &WMArgEnum::Int(0)).unwrap();
        jwm.features.system_ui.push_char('b');
        capture_release(&mut jwm, &mut backend, 10., 10.);
        assert_eq!(jwm.features.system_ui.search_query(), Some("b"));
        assert_eq!(backend.system_ui_buttons, SystemUiButtonState::default());
        capture_press(&mut jwm, &mut backend, 10., 10.);
        capture_release(&mut jwm, &mut backend, 10., 10.);
        assert_eq!(jwm.features.system_ui.search_query(), Some(""));
    }

    #[test]
    fn shortcut_group_click_requires_same_target_and_honors_bound_shortcuts() {
        use crate::backend::api::{
            SearchScope::Shortcuts,
            ShortcutScope::{All, Apps, Windows},
        };
        use crate::jwm::types::WMKey;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.s_w = 1280;
        jwm.s_h = 800;
        jwm.key_bindings.push(WMKey::new(
            Mods::CONTROL,
            keys::KEY_Tab,
            Some(Jwm::control_center),
            WMArgEnum::Int(0),
        ));
        jwm.show_keybindings(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        jwm.features.system_ui.push_char('v');
        jwm.sync_system_ui(&mut backend);
        let overlay = backend.system_ui_updates.last().unwrap().as_ref().unwrap();
        assert_eq!(overlay.search_tabs.unwrap().active, Shortcuts(All));
        assert!(!overlay.hint.contains("Ctrl+Tab"));
        jwm.arm_system_ui_query_replace();
        backend.system_ui_hit = SystemUiHitTarget::SearchScope(Shortcuts(Windows));
        capture_press(&mut jwm, &mut backend, 50., 20.);
        backend.system_ui_hit = SystemUiHitTarget::SearchScope(Shortcuts(Apps));
        capture_release(&mut jwm, &mut backend, 130., 20.);
        assert_eq!(jwm.features.system_ui.shortcut_scope(), Some(All));
        capture_press(&mut jwm, &mut backend, 130., 20.);
        capture_release(&mut jwm, &mut backend, 130., 20.);
        assert_eq!(jwm.features.system_ui.shortcut_scope(), Some(Apps));
        assert_eq!(jwm.features.system_ui.search_query(), Some("v"));
        assert!(!jwm.system_ui_query_replace);
        let overlay = backend.system_ui_updates.last().unwrap().as_ref().unwrap();
        assert_eq!(overlay.search_tabs.unwrap().active, Shortcuts(Apps));
        assert!(!overlay.hint.contains("Ctrl+Tab"));
    }

    #[test]
    fn appearance_scope_buttons_require_matching_release_and_work_with_a_bound_shortcut() {
        use crate::backend::api::{
            AppearanceScope::{All, Motion, Text},
            SearchScope::Appearance,
        };
        use crate::jwm::features::SystemUiState;
        use crate::jwm::types::WMKey;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.s_w = 1280;
        jwm.s_h = 800;
        jwm.features.system_ui =
            SystemUiState::appearance_picker(&crate::config::Config::default());
        jwm.features.system_ui.prefill_appearance_query("motion");
        jwm.key_bindings.push(WMKey::new(
            Mods::CONTROL,
            keys::KEY_Tab,
            Some(Jwm::control_center),
            WMArgEnum::Int(0),
        ));
        jwm.sync_system_ui(&mut backend);
        let overlay = backend.system_ui_updates.last().unwrap().as_ref().unwrap();
        assert_eq!(overlay.search_tabs.unwrap().active, Appearance(All));
        assert!(!overlay.hint.contains("Ctrl+Tab"));
        jwm.arm_system_ui_query_replace();
        backend.system_ui_hit = SystemUiHitTarget::SearchScope(Appearance(Motion));
        capture_press(&mut jwm, &mut backend, 40., 30.);
        backend.system_ui_hit = SystemUiHitTarget::SearchScope(Appearance(Text));
        capture_release(&mut jwm, &mut backend, 100., 30.);
        assert_eq!(jwm.features.system_ui.appearance_scope(), Some(All));
        capture_press(&mut jwm, &mut backend, 100., 30.);
        capture_release(&mut jwm, &mut backend, 100., 30.);
        assert_eq!(jwm.features.system_ui.appearance_scope(), Some(Text));
        assert_eq!(jwm.features.system_ui.search_query(), Some("motion"));
        assert_eq!(jwm.features.system_ui.selected_appearance_choice(), None);
        assert!(!jwm.system_ui_query_replace);
        let overlay = backend.system_ui_updates.last().unwrap().as_ref().unwrap();
        assert_eq!(overlay.search_tabs.unwrap().active, Appearance(Text));
        assert!(!overlay.hint.contains("Ctrl+Tab"));
        assert!(overlay.hint.contains("Ctrl+U clear"));
    }

    #[test]
    fn meeting_controls_adjust_only_on_matching_release_and_edit_resets_the_plan() {
        use crate::backend::api::MeetingAction::{Earlier, Later, Reset};
        use crate::jwm::features::SystemUiState;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui =
            SystemUiState::open_launcher(Default::default(), Vec::new(), false);
        let query = "time: 2026-03-08 01:45 New York to London, Mumbai";
        for ch in query.chars() {
            jwm.features.system_ui.push_char(ch);
        }
        let before = jwm.features.system_ui.computed_result().unwrap().to_owned();
        let after = "New York 2026-03-08 03:00 -04:00\nLondon 2026-03-08 07:00 +00:00\nMumbai 2026-03-08 12:30 +05:30";
        for (press, release, expected) in [
            (Later, Earlier, before.as_str()),
            (Later, Later, after),
            (Earlier, Reset, after),
            (Reset, Reset, before.as_str()),
            (Later, Later, after),
        ] {
            backend.system_ui_hit = SystemUiHitTarget::Meeting(press);
            capture_press(&mut jwm, &mut backend, 30., 14.);
            backend.system_ui_hit = SystemUiHitTarget::Meeting(release);
            capture_release(&mut jwm, &mut backend, 40., 14.);
            jwm.features
                .system_ui
                .set_launcher_entries(Default::default());
            assert_eq!(jwm.features.system_ui.computed_result(), Some(expected));
            assert_eq!(jwm.features.system_ui.search_query(), Some(query));
        }
        jwm.features.system_ui.push_char(',');
        assert!(!jwm.features.system_ui.has_meeting());
        assert!(jwm.features.system_ui.computed_result().is_none());
        jwm.features.system_ui.backspace();
        assert_eq!(
            jwm.features.system_ui.computed_result(),
            Some(before.as_str())
        );
    }

    #[test]
    fn launcher_scope_click_commits_on_same_button_release_and_preserves_focus() {
        use crate::backend::api::{
            LauncherScope::{Apps, Windows},
            SearchScope::Launcher,
        };
        use crate::jwm::features::SystemUiState;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui =
            SystemUiState::open_launcher(Default::default(), Vec::new(), false);
        jwm.features.system_ui.push_char('x');
        jwm.arm_system_ui_query_replace();
        backend.system_ui_hit = SystemUiHitTarget::SearchScope(Launcher(Apps));
        capture_press(&mut jwm, &mut backend, 30., 14.);
        assert_eq!(jwm.features.system_ui.search_query(), Some("x"));
        backend.system_ui_hit = SystemUiHitTarget::SearchScope(Launcher(Windows));
        capture_release(&mut jwm, &mut backend, 110., 14.);
        assert_eq!(jwm.features.system_ui.search_query(), Some("x"));
        capture_press(&mut jwm, &mut backend, 110., 14.);
        capture_release(&mut jwm, &mut backend, 110., 14.);
        assert_eq!(jwm.features.system_ui.search_query(), Some("/x"));
        assert!(!jwm.system_ui_query_replace);
        assert_eq!(backend.system_ui_buttons, SystemUiButtonState::default());
    }

    #[test]
    fn launcher_repaints_reranked_windows_before_accepting_a_row_click() {
        use crate::core::models::WMClient;
        use crate::jwm::features::SystemUiState;

        for detail in [1, 2] {
            let (mut jwm, left, right) = jwm_with_two_monitors();
            let mut backend = RenderSpyBackend::new();
            for (id, monitor) in [(1, left), (2, right)] {
                let mut client = WMClient::new(WindowId::from_raw(id));
                client.mon = Some(monitor);
                client.state.tags = 1;
                client.name = format!("Report {id}");
                let key = jwm.insert_client(client);
                jwm.attach_to_monitor(key, monitor);
            }
            jwm.features.system_ui = SystemUiState::open_launcher(
                Default::default(),
                jwm.launcher_window_snapshot(),
                false,
            );
            for ch in "/title:report".chars() {
                jwm.features.system_ui.push_char(ch);
            }
            jwm.sync_system_ui(&mut backend);
            let overlay = backend.system_ui_updates.last().unwrap().as_ref().unwrap();
            assert!(overlay.items[0].contains("Report 1"));

            // The backend returns "Test Window": only Report 2 still matches.
            jwm.handle_event(
                &mut backend,
                BackendEvent::PropertyChanged {
                    window: WindowId::from_raw(1),
                    kind: PropertyKind::Title,
                },
            )
            .unwrap();
            assert!(jwm.system_ui_dirty);
            backend.system_ui_hit = SystemUiHitTarget::Item(0, 0.0);
            let click = |time| BackendEvent::ButtonPress {
                target: HitTarget::Background { output: None },
                state: 0,
                detail,
                time,
                root_x: 100.,
                root_y: 100.,
            };
            jwm.handle_event(&mut backend, click(1000)).unwrap();
            assert!(!jwm.system_ui_dirty);
            assert_eq!(jwm.state.sel_mon, Some(left));
            assert_eq!(jwm.features.system_ui.selected_window(), None);
            let overlay = backend.system_ui_updates.last().unwrap().as_ref().unwrap();
            assert!(overlay.items[0].contains("Report 2"));

            jwm.handle_event(&mut backend, click(1200)).unwrap();
            assert!(!jwm.features.system_ui.is_active());
            assert_eq!(jwm.state.sel_mon, Some(right));
        }
    }

    #[test]
    fn wallpaper_click_waits_for_new_rows_but_not_for_preview_ticks() {
        use crate::backend::api::WallpaperScope;
        use crate::jwm::features::{SystemUiState, connectivity::BackgroundJob};
        for detail in [1, 2] {
            for hit in [SystemUiHitTarget::Item(1, 0.), SystemUiHitTarget::Preview] {
                let mut jwm = empty_jwm();
                jwm.s_w = 1280;
                jwm.s_h = 800;
                let mut backend = RenderSpyBackend::new();
                jwm.features.system_ui = SystemUiState::wallpaper_picker(
                    &["/walls/old.heic".into(), "/walls/gone.png".into()],
                    "",
                    "/walls",
                );
                jwm.select_wallpaper_scope(&mut backend, WallpaperScope::Images);
                let (job, finish) = BackgroundJob::controlled_for_test();
                jwm.features.wallpaper_listing = Some(job);
                finish(
                    (
                        std::path::PathBuf::from("/walls"),
                        vec!["/walls/new.heic".into(), "/walls/other.png".into()],
                    )
                        .into(),
                );
                jwm.poll_wallpaper_listing_job();
                // Keep a new scan in flight so a legitimate click can select
                // an image without applying it to the test process.
                let (job, _finish) = BackgroundJob::controlled_for_test();
                jwm.features.wallpaper_listing = Some(job);
                backend.system_ui_hit = hit;
                let click = |time| BackendEvent::ButtonPress {
                    target: HitTarget::Background { output: None },
                    state: 0,
                    detail,
                    time,
                    root_x: 100.,
                    root_y: 100.,
                };
                jwm.handle_event(&mut backend, click(1000)).unwrap();
                assert!(!jwm.system_ui_dirty);
                assert!(!jwm.features.wallpaper_listing_dirty);
                assert_eq!(
                    jwm.features.system_ui.selected_wallpaper(),
                    Some("/walls/new.heic")
                );

                // A thumbnail repaint by itself must not swallow an input.
                jwm.mark_system_ui_dirty();
                backend.system_ui_hit = SystemUiHitTarget::Item(1, 0.);
                jwm.handle_event(&mut backend, click(1200)).unwrap();
                assert_eq!(
                    jwm.features.system_ui.selected_wallpaper(),
                    Some("/walls/other.png")
                );
            }
        }
    }

    #[test]
    fn dirty_restore_preview_blocks_activation_but_allows_scrim_dismissal() {
        use crate::jwm::features::SystemUiState;

        let (mut jwm, target, window) = jwm_with_hidden_activation_target();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = SystemUiState::open_restore_preview(
            jwm.launcher_window_snapshot(),
            vec![(window.raw(), target)],
        );
        jwm.sync_system_ui(&mut backend);
        assert_eq!(jwm.features.system_ui.selected_window(), Some(window.raw()));
        jwm.mark_system_ui_dirty();
        backend.system_ui_hit = SystemUiHitTarget::Preview;
        capture_press(&mut jwm, &mut backend, 100., 100.);
        assert!(!jwm.system_ui_dirty);
        assert!(jwm.features.system_ui.is_restore_preview());
        assert!(jwm.state.clients[target].state.is_hidden);

        jwm.mark_system_ui_dirty();
        backend.system_ui_hit = SystemUiHitTarget::Outside;
        capture_press(&mut jwm, &mut backend, 1., 1.);
        assert!(!jwm.features.system_ui.is_active());
        assert!(jwm.state.clients[target].state.is_hidden);
    }

    #[test]
    fn system_ui_pointer_hover_click_wheel_and_scrim_follow_keyboard_semantics() {
        use crate::jwm::features::{ControlCenterInputs, ControlKind, SystemUiState};

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = SystemUiState::control_center(&ControlCenterInputs::default());
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::NightLight)
        );

        backend.system_ui_hit = SystemUiHitTarget::Item(1, 0.0);
        <Jwm as WMController>::on_motion_notify(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            100.0,
            100.0,
            0,
        );
        assert_eq!(backend.system_ui_hover_updates.last(), Some(&Some(1)));
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::NightLight),
            "hover is a preview and must not steal keyboard focus"
        );

        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            1,
            0,
        );
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::DoNotDisturb)
        );
        assert!(jwm.do_not_disturb, "click must run the row's Enter action");

        // The wheel uses the card, not the row under it, and clears the stale
        // hover cue before moving keyboard selection.
        backend.system_ui_hit = SystemUiHitTarget::Panel;
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            5,
            0,
        );
        assert_eq!(backend.system_ui_hover_updates.last(), Some(&None));
        assert_ne!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::DoNotDisturb)
        );

        backend.system_ui_hit = SystemUiHitTarget::Outside;
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            1,
            0,
        );
        assert!(!jwm.features.system_ui.is_active());

        jwm.features.system_ui = SystemUiState::lock();
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            1,
            0,
        );
        assert!(
            jwm.features.system_ui.is_locked(),
            "the lock screen must ignore scrim clicks"
        );
    }

    #[test]
    fn notification_quiet_requires_matching_release_and_ends_only_its_timer() {
        use crate::backend::api::NoticeButton::{EndQuiet, QuietFor};
        use crate::jwm::features::SystemUiState;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.s_w = 1280;
        jwm.s_h = 800;
        jwm.features.system_ui = SystemUiState::notification_center(&jwm.features.notifications, 0);
        jwm.sync_system_ui(&mut backend);
        let overlay = backend.system_ui_updates.last().unwrap().as_ref().unwrap();
        assert!(overlay.quiet_bar.is_some());
        backend.system_ui_hit = SystemUiHitTarget::Notice(QuietFor(15));
        capture_press(&mut jwm, &mut backend, 10., 10.);
        backend.system_ui_hit = SystemUiHitTarget::Notice(QuietFor(30));
        capture_release(&mut jwm, &mut backend, 60., 10.);
        assert!(!jwm.do_not_disturb);
        capture_press(&mut jwm, &mut backend, 60., 10.);
        capture_release(&mut jwm, &mut backend, 60., 10.);
        let until = jwm.features.notifications.quiet_until().unwrap();
        let overlay = backend.system_ui_updates.last().unwrap().as_ref().unwrap();
        assert!(overlay.quiet_bar.as_ref().unwrap().status.contains("until"));
        backend.system_ui_hit = SystemUiHitTarget::Notice(EndQuiet(until));
        capture_press(&mut jwm, &mut backend, 60., 10.);
        capture_release(&mut jwm, &mut backend, 60., 10.);
        assert!(!jwm.do_not_disturb);
        assert!(jwm.features.notifications.quiet_until().is_none());
        assert!(jwm.features.system_ui.is_notification_center());
    }

    // The spy supplies compositor hits by row index. Publish the picker on
    // a real-sized output first so those indices refer to painted copies.
    fn painted_clipboard(copies: &[&str]) -> (Jwm, RenderSpyBackend) {
        let mut jwm = jwm_with_monitor();
        let monitor = jwm
            .state
            .monitors
            .get_mut(jwm.state.sel_mon.unwrap())
            .unwrap();
        monitor.geometry.m_w = jwm.s_w;
        monitor.geometry.m_h = jwm.s_h;
        let mut backend = RenderSpyBackend::new();
        for (i, text) in copies.iter().enumerate() {
            assert!(jwm.features.clipboard.record(text, i as u64 + 1));
        }
        jwm.features.system_ui =
            crate::jwm::features::SystemUiState::clipboard_picker(&jwm.features.clipboard);
        jwm.sync_system_ui(&mut backend);
        let overlay = backend.system_ui_updates.last().unwrap().as_ref().unwrap();
        assert_eq!(overlay.items.len(), copies.len());
        for (row, text) in copies.iter().rev().enumerate() {
            assert!(overlay.items[row].contains(*text));
            assert_eq!(jwm.features.system_ui.visible_row_target(row), Some(row));
        }
        (jwm, backend)
    }

    #[test]
    fn clipboard_shift_click_marks_in_order_and_requires_a_live_copy_button() {
        use crate::backend::api::{
            ClipboardAction::{CopyMarked, SetSeparator},
            ClipboardSeparator::{Comma, Lines},
        };
        use crate::jwm::features::SystemUiState;
        let (mut jwm, mut backend) = painted_clipboard(&["second", "first"]);
        for (row, mods) in [(1, Mods::SHIFT), (0, Mods::empty())] {
            backend
                .key_ops
                .solar_modifiers
                .store(mods.bits() as u32, AtomicOrdering::Relaxed);
            backend.system_ui_hit = SystemUiHitTarget::Item(row, 10.);
            capture_press(&mut jwm, &mut backend, 60., 10.);
            capture_release(&mut jwm, &mut backend, 60., 10.);
        }
        let rev = jwm.features.system_ui.clipboard_marks().unwrap().revision();
        backend.system_ui_hit = SystemUiHitTarget::CopyClipboard(rev, CopyMarked(Lines));
        capture_press(&mut jwm, &mut backend, 60., 10.);
        jwm.toggle_clipboard_mark(&mut backend);
        jwm.toggle_clipboard_mark(&mut backend);
        capture_release(&mut jwm, &mut backend, 60., 10.);
        assert!(backend.clipboard_offers.is_empty());
        let fresh = jwm.features.system_ui.clipboard_marks().unwrap().revision();
        assert_ne!(rev, fresh);
        let separator = SystemUiHitTarget::CopyClipboard(fresh, SetSeparator(Comma));
        backend.system_ui_hit = separator;
        capture_press(&mut jwm, &mut backend, 60., 10.);
        backend.system_ui_hit = SystemUiHitTarget::CopyClipboard(fresh, CopyMarked(Lines));
        capture_release(&mut jwm, &mut backend, 60., 10.);
        assert_eq!(
            jwm.features.system_ui.clipboard_marks().unwrap().revision(),
            fresh
        );
        backend.system_ui_hit = separator;
        capture_press(&mut jwm, &mut backend, 60., 10.);
        capture_release(&mut jwm, &mut backend, 60., 10.);
        let changed = jwm.features.system_ui.clipboard_marks().unwrap().revision();
        assert_ne!(fresh, changed);
        backend.system_ui_hit = SystemUiHitTarget::CopyClipboard(fresh, CopyMarked(Lines));
        capture_press(&mut jwm, &mut backend, 60., 10.);
        capture_release(&mut jwm, &mut backend, 60., 10.);
        assert!(backend.clipboard_offers.is_empty());
        backend.system_ui_hit = SystemUiHitTarget::CopyClipboard(changed, CopyMarked(Comma));
        capture_press(&mut jwm, &mut backend, 60., 10.);
        capture_release(&mut jwm, &mut backend, 60., 10.);
        assert_eq!(backend.clipboard_offers, ["second, first"]);
        assert!(!jwm.features.system_ui.is_active());
        let reopened = SystemUiState::clipboard_picker(&jwm.features.clipboard);
        assert!(reopened.clipboard_marks().is_none());
    }

    #[test]
    fn clipboard_reorder_requires_matching_press_revision_and_highlight() {
        use crate::backend::api::{ClipboardAction::MoveMarked, MoveDirection};
        let (mut jwm, mut backend) = painted_clipboard(&["green", "blue", "red"]);
        for row in 0..3 {
            jwm.features.system_ui.select_visible_row(row).unwrap();
            jwm.toggle_clipboard_mark(&mut backend);
        }
        let marked = |jwm: &Jwm| jwm.features.system_ui.clipboard_marks().unwrap().revision();
        let original = marked(&jwm);
        let id = jwm.features.system_ui.clipboard_target().unwrap().0;
        let up = SystemUiHitTarget::CopyClipboard(original, MoveMarked(id, MoveDirection::Up));
        backend.system_ui_hit = up;
        capture_press(&mut jwm, &mut backend, 60., 10.);
        backend.system_ui_hit = SystemUiHitTarget::Panel;
        capture_release(&mut jwm, &mut backend, 60., 30.);
        assert_eq!(marked(&jwm), original);
        backend.system_ui_hit = up;
        capture_press(&mut jwm, &mut backend, 60., 10.);
        jwm.features.system_ui.move_selection(-1);
        capture_release(&mut jwm, &mut backend, 60., 10.);
        assert_eq!(marked(&jwm), original);
        jwm.features.system_ui.move_selection(1);
        for _ in 0..2 {
            // Replaying the original hit after a move cannot move it twice.
            capture_press(&mut jwm, &mut backend, 60., 10.);
            capture_release(&mut jwm, &mut backend, 60., 10.);
        }
        assert_ne!(marked(&jwm), original);
        assert!(backend.clipboard_offers.is_empty());
        jwm.copy_selected_clipboard(&mut backend);
        assert_eq!(backend.clipboard_offers, ["red\ngreen\nblue"]);
    }

    #[test]
    fn clipboard_color_click_requires_the_same_format_and_live_copy_on_release() {
        use crate::backend::api::ColorFormat::{Hex, Rgb};
        use crate::jwm::features::{SystemUiState, clipboard::ClipboardClearScope};
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.clipboard.record("#000", 1);
        jwm.features.clipboard.record("rgba(255, 0, 0, 0.5)", 2);
        jwm.features.system_ui = SystemUiState::clipboard_picker(&jwm.features.clipboard);
        let id = jwm
            .features
            .system_ui
            .clipboard_detail(&jwm.features.clipboard)
            .unwrap()
            .clipboard
            .unwrap()
            .id;
        let hex =
            SystemUiHitTarget::CopyClipboard(id, crate::backend::api::ClipboardAction::Color(Hex));
        backend.system_ui_hit = hex;
        capture_press(&mut jwm, &mut backend, 60., 10.);
        backend.system_ui_hit =
            SystemUiHitTarget::CopyClipboard(id, crate::backend::api::ClipboardAction::Color(Rgb));
        capture_release(&mut jwm, &mut backend, 60., 50.);

        backend.system_ui_hit = hex;
        capture_press(&mut jwm, &mut backend, 60., 10.);
        jwm.features.system_ui.move_selection(1);
        capture_release(&mut jwm, &mut backend, 60., 10.);
        jwm.features.system_ui.move_selection(-1);
        capture_press(&mut jwm, &mut backend, 60., 10.);
        jwm.features
            .system_ui
            .request_clipboard_clear(&jwm.features.clipboard, ClipboardClearScope::All);
        capture_release(&mut jwm, &mut backend, 60., 10.);
        assert!(jwm.features.system_ui.cancel_clipboard_clear());

        capture_press(&mut jwm, &mut backend, 60., 10.);
        jwm.features.clipboard.record("#123", 3);
        jwm.on_clipboard_history_changed();
        jwm.sync_system_ui(&mut backend);
        capture_release(&mut jwm, &mut backend, 60., 10.);
        assert!(backend.clipboard_offers.is_empty());

        capture_press(&mut jwm, &mut backend, 60., 10.);
        assert!(backend.clipboard_offers.is_empty());
        capture_release(&mut jwm, &mut backend, 60., 10.);
        assert_eq!(backend.clipboard_offers, ["#FF000080"]);
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(jwm.features.clipboard.len(), 4);
    }

    #[test]
    fn link_copy_requires_the_same_action_on_the_same_live_entry() {
        use crate::backend::api::ClipboardAction::{CleanLink, Host};
        use crate::jwm::features::SystemUiState;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let url = "https://example.org/a?x=1&utm_source=mail#part";
        jwm.features.clipboard.record(url, 1);
        jwm.features.system_ui = SystemUiState::clipboard_picker(&jwm.features.clipboard);
        let id = jwm
            .features
            .system_ui
            .clipboard_detail(&jwm.features.clipboard)
            .unwrap()
            .clipboard
            .unwrap()
            .id;
        let clean = SystemUiHitTarget::CopyClipboard(id, CleanLink);
        backend.system_ui_hit = clean;
        capture_press(&mut jwm, &mut backend, 60., 10.);
        backend.system_ui_hit = SystemUiHitTarget::CopyClipboard(id, Host);
        capture_release(&mut jwm, &mut backend, 60., 50.);
        backend.system_ui_hit = clean;
        capture_press(&mut jwm, &mut backend, 60., 10.);
        jwm.features
            .clipboard
            .record("https://other.example/?utm_id=8", 2);
        jwm.on_clipboard_history_changed();
        jwm.sync_system_ui(&mut backend);
        capture_release(&mut jwm, &mut backend, 60., 10.);
        capture_press(&mut jwm, &mut backend, 60., 10.);
        assert!(backend.clipboard_offers.is_empty());
        capture_release(&mut jwm, &mut backend, 60., 10.);
        assert_eq!(backend.clipboard_offers, ["https://example.org/a?x=1#part"]);
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(jwm.features.clipboard.len(), 3);
    }

    #[test]
    fn clipboard_multiline_clicks_match_on_release_and_keep_the_original() {
        use crate::backend::api::ClipboardAction::{Dedent, JoinLines, UniqueLines};
        use crate::jwm::features::{ClipboardEntry, SystemUiState};
        let raw = "  first\n    second\n  first\n";
        for (action, expected, reserved) in [
            (JoinLines, "first second first", false),
            (Dedent, "first\n  second\nfirst\n", false),
            (UniqueLines, "  first\n    second\n", false),
            (UniqueLines, "  first\n    second\n", true),
        ] {
            let mut jwm = empty_jwm();
            let mut backend = RenderSpyBackend::new();
            if reserved {
                jwm.key_bindings.push(crate::jwm::types::WMKey::new(
                    Mods::empty(),
                    keys::KEY_F3,
                    Some(Jwm::app_launcher),
                    WMArgEnum::Int(0),
                ));
            }
            jwm.features.clipboard.record(raw, 1);
            jwm.features.system_ui = SystemUiState::clipboard_picker(&jwm.features.clipboard);
            jwm.sync_system_ui(&mut backend);
            let overlay = backend.system_ui_updates.last().unwrap().as_ref().unwrap();
            assert!(overlay.hint.contains("F1 Join lines") && overlay.hint.contains("F2 Dedent"));
            assert_eq!(overlay.hint.contains("F3 Unique lines"), !reserved);
            let (id, _) = jwm.features.system_ui.clipboard_target().unwrap();
            backend.system_ui_hit = SystemUiHitTarget::CopyClipboard(id, JoinLines);
            capture_press(&mut jwm, &mut backend, 60., 10.);
            backend.system_ui_hit = SystemUiHitTarget::CopyClipboard(id, Dedent);
            capture_release(&mut jwm, &mut backend, 60., 50.);
            assert!(backend.clipboard_offers.is_empty());
            backend.system_ui_hit = SystemUiHitTarget::CopyClipboard(id, action);
            capture_press(&mut jwm, &mut backend, 60., 10.);
            capture_release(&mut jwm, &mut backend, 60., 10.);
            assert_eq!(backend.clipboard_offers, [expected]);
            assert!(!jwm.features.system_ui.is_active());
            assert!(matches!(jwm.features.clipboard.get(1),
                Some(ClipboardEntry::Text { text, .. }) if text == raw));
        }
    }

    #[test]
    fn clipboard_color_hides_reserved_shortcuts_and_preserves_the_pointer_action() {
        use crate::jwm::{features::SystemUiState, types::WMKey};
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.clipboard.record("#fff", 1);
        jwm.features.system_ui = SystemUiState::clipboard_picker(&jwm.features.clipboard);
        for (mods, key) in [
            (Mods::CONTROL, keys::KEY_Tab),
            (Mods::CONTROL, keys::KEY_p),
            (Mods::empty(), keys::KEY_F2),
        ] {
            jwm.key_bindings.push(WMKey::new(
                mods,
                key,
                Some(Jwm::app_launcher),
                WMArgEnum::Int(0),
            ));
        }
        jwm.sync_system_ui(&mut backend);
        let overlay = backend.system_ui_updates.last().unwrap().as_ref().unwrap();
        assert!(overlay.hint.contains("F1 HEX") && overlay.hint.contains("F3 HSL"));
        assert!(!overlay.hint.contains("Ctrl+P") && overlay.hint.contains("Right-click to pin"));
        assert!(!overlay.hint.contains("Ctrl+Tab") && !overlay.hint.contains("F2"));
        let color = overlay
            .picker_detail
            .as_ref()
            .unwrap()
            .clipboard
            .as_ref()
            .unwrap();
        assert_eq!(color.shortcuts, [true, false, true, false, false, false]);
        backend.system_ui_hit = SystemUiHitTarget::CopyClipboard(
            color.id,
            crate::backend::api::ClipboardAction::Color(crate::backend::api::ColorFormat::Rgb),
        );
        capture_press(&mut jwm, &mut backend, 60., 10.);
        capture_release(&mut jwm, &mut backend, 60., 10.);
        assert_eq!(backend.clipboard_offers, ["rgb(255, 255, 255)"]);
    }

    #[test]
    fn clipboard_scope_buttons_survive_a_bound_shortcut_but_hide_for_custom_queries() {
        use crate::jwm::features::SystemUiState;
        use crate::jwm::types::WMKey;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.s_w = 1280;
        jwm.s_h = 800;
        jwm.features.clipboard.record("Guide", 1);
        jwm.features.system_ui = SystemUiState::clipboard_picker(&jwm.features.clipboard);
        jwm.key_bindings.push(WMKey::new(
            Mods::CONTROL,
            keys::KEY_Tab,
            Some(Jwm::app_launcher),
            WMArgEnum::Int(0),
        ));
        jwm.sync_system_ui(&mut backend);
        let overlay = backend.system_ui_updates.last().unwrap().as_ref().unwrap();
        assert!(overlay.search_tabs.is_some());
        assert!(!overlay.hint.contains("Ctrl+Tab"));
        assert!(overlay.hint.contains("Enter copy"));

        jwm.key_bindings.clear();
        for ch in "literal:Guide".chars() {
            jwm.features
                .system_ui
                .push_clipboard_query(ch, &jwm.features.clipboard);
        }
        jwm.sync_system_ui(&mut backend);
        let overlay = backend.system_ui_updates.last().unwrap().as_ref().unwrap();
        assert!(overlay.search_tabs.is_none());
        assert!(!overlay.hint.contains("Ctrl+Tab"));
        assert!(overlay.hint.contains("Enter copy"));
    }

    #[test]
    fn clipboard_color_tab_keeps_the_search_and_targets_the_original_copy() {
        use crate::backend::api::{ClipboardScope, SearchScope};
        use crate::jwm::features::SystemUiState;

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.clipboard.record("#aBc8", 1);
        jwm.features.clipboard.record("note #abc", 2);
        jwm.features.clipboard.record("#fff", 3);
        let history = &jwm.features.clipboard;
        jwm.features.system_ui = SystemUiState::clipboard_picker(history);
        for ch in "AbC".chars() {
            jwm.features.system_ui.push_clipboard_query(ch, history);
        }
        assert_eq!(jwm.features.system_ui.selected_clipboard(), Some(1));
        let before = jwm.clipboard_json();
        backend.system_ui_hit =
            SystemUiHitTarget::SearchScope(SearchScope::Clipboard(ClipboardScope::Colors));
        capture_press(&mut jwm, &mut backend, 20., 14.);
        capture_release(&mut jwm, &mut backend, 20., 14.);
        let panel = &jwm.features.system_ui;
        assert_eq!(panel.clipboard_query(), Some("type:color AbC"));
        assert_eq!(panel.selected_clipboard(), Some(2));
        assert_eq!(panel.overlay_parts().items.len(), 1);
        assert_eq!(
            panel
                .clipboard_detail(&jwm.features.clipboard)
                .unwrap()
                .category,
            "Color"
        );
        assert_eq!(jwm.clipboard_json(), before);
    }

    #[test]
    fn clipboard_scope_click_preserves_the_copy_and_cannot_cross_a_prompt_or_picker() {
        use crate::backend::api::{
            ClipboardScope::{All, Links, Text},
            LauncherScope, SearchScope,
        };
        use crate::jwm::features::{SystemUiState, clipboard::ClipboardClearScope};
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features
            .clipboard
            .record("https://example.test/Guide", 1);
        jwm.features.clipboard.record("Guide notes", 2);
        jwm.features.system_ui = SystemUiState::clipboard_picker(&jwm.features.clipboard);
        for ch in "Guide".chars() {
            jwm.features
                .system_ui
                .push_clipboard_query(ch, &jwm.features.clipboard);
        }
        jwm.features.system_ui.move_selection(1);
        jwm.arm_system_ui_query_replace();
        let before = jwm.clipboard_json();
        let tab = |scope| SystemUiHitTarget::SearchScope(SearchScope::Clipboard(scope));
        backend.system_ui_hit = tab(Text);
        capture_press(&mut jwm, &mut backend, 20., 14.);
        backend.system_ui_hit = tab(Links);
        capture_release(&mut jwm, &mut backend, 70., 14.);
        assert_eq!(jwm.features.system_ui.clipboard_query(), Some("Guide"));
        capture_press(&mut jwm, &mut backend, 70., 14.);
        assert_eq!(jwm.features.system_ui.clipboard_query(), Some("Guide"));
        capture_release(&mut jwm, &mut backend, 70., 14.);
        assert_eq!(
            jwm.features.system_ui.clipboard_query(),
            Some("type:link Guide")
        );
        assert_eq!(jwm.features.system_ui.selected_clipboard(), Some(1));
        assert!(!jwm.system_ui_query_replace);
        assert_eq!(backend.system_ui_buttons, SystemUiButtonState::default());

        // A stale hit must leave a bulk-delete confirmation intact.
        backend.system_ui_hit = tab(All);
        capture_press(&mut jwm, &mut backend, 10., 14.);
        assert!(
            jwm.features
                .system_ui
                .request_clipboard_clear(&jwm.features.clipboard, ClipboardClearScope::All)
        );
        capture_release(&mut jwm, &mut backend, 10., 14.);
        assert!(jwm.features.system_ui.cancel_clipboard_clear());
        assert_eq!(
            jwm.features.system_ui.clipboard_query(),
            Some("type:link Guide")
        );

        // The same label on another picker is a different control.
        capture_press(&mut jwm, &mut backend, 10., 14.);
        backend.system_ui_hit =
            SystemUiHitTarget::SearchScope(SearchScope::Launcher(LauncherScope::All));
        capture_release(&mut jwm, &mut backend, 10., 14.);
        assert_eq!(
            jwm.features.system_ui.clipboard_query(),
            Some("type:link Guide")
        );
        backend.system_ui_hit = tab(All);
        capture_press(&mut jwm, &mut backend, 10., 14.);
        capture_release(&mut jwm, &mut backend, 10., 14.);
        assert_eq!(jwm.features.system_ui.clipboard_query(), Some("Guide"));
        assert_eq!(jwm.features.system_ui.selected_clipboard(), Some(1));
        assert_eq!(jwm.clipboard_json(), before);
    }

    #[test]
    fn clipboard_arrivals_and_clear_repaint_the_open_picker_on_the_next_frame() {
        let (mut jwm, mut backend) = painted_clipboard(&["first"]);
        jwm.features.clipboard.record("second", 2);
        jwm.on_clipboard_history_changed();
        assert!(jwm.system_ui_dirty);
        jwm.flush_system_ui(&mut backend);
        let overlay = backend.system_ui_updates.last().unwrap().as_ref().unwrap();
        assert!(overlay.items[0].contains("second"));
        assert_eq!(overlay.selected, Some(1));
        assert!(!jwm.system_ui_dirty);

        assert_eq!(jwm.clear_clipboard_history(), 2);
        assert!(jwm.system_ui_dirty);
        jwm.flush_system_ui(&mut backend);
        let overlay = backend.system_ui_updates.last().unwrap().as_ref().unwrap();
        assert_eq!(overlay.selected, None);
        assert!(
            overlay
                .items
                .iter()
                .all(|row| !row.contains("first") && !row.contains("second"))
        );
    }

    #[test]
    fn arriving_copies_do_not_redirect_clicks_to_unpainted_rows() {
        for button in 1..=3 {
            let (mut jwm, mut backend) = painted_clipboard(&["first"]);
            jwm.features.clipboard.record("second", 2);
            jwm.on_clipboard_history_changed();
            let before = jwm.clipboard_json();
            backend.system_ui_hit = SystemUiHitTarget::Item(0, 0.0);
            <Jwm as WMController>::on_button_press(
                &mut jwm,
                &mut backend,
                HitTarget::Background { output: None },
                0,
                button,
                0,
            );
            assert!(!jwm.system_ui_dirty);
            assert_eq!(jwm.features.system_ui.selected_clipboard(), Some(1));
            assert_eq!(jwm.clipboard_json(), before);
            let overlay = backend.system_ui_updates.last().unwrap().as_ref().unwrap();
            assert!(overlay.items[0].contains("second"));
            assert_eq!(overlay.selected, Some(1));
        }
    }

    #[test]
    fn clipboard_one_row_pages_keep_focus_and_marks_across_arrivals() {
        let (mut jwm, mut backend) = painted_clipboard(&["older", "current"]);
        let monitor = jwm
            .state
            .monitors
            .get_mut(jwm.state.sel_mon.unwrap())
            .unwrap();
        monitor.geometry.m_w = 320;
        monitor.geometry.m_h = 180;
        jwm.sync_system_ui(&mut backend);
        assert_eq!(jwm.features.system_ui.visible_row_target(0), Some(0));
        assert_eq!(jwm.features.system_ui.visible_row_target(1), None);
        jwm.toggle_clipboard_mark(&mut backend);
        jwm.features.system_ui.move_selection(1);
        jwm.sync_system_ui(&mut backend);
        assert_eq!(jwm.features.system_ui.visible_row_target(0), Some(1));

        assert!(jwm.features.clipboard.record("new arrival", 3));
        jwm.on_clipboard_history_changed();
        jwm.flush_system_ui(&mut backend);
        let overlay = backend.system_ui_updates.last().unwrap().as_ref().unwrap();
        assert_eq!(overlay.items.len(), 1);
        assert!(overlay.items[0].contains("older"));
        assert_eq!(overlay.selected, Some(0));
        assert_eq!(jwm.features.system_ui.selected_clipboard(), Some(2));
        assert_eq!(jwm.features.system_ui.visible_row_target(0), Some(2));
        assert_eq!(jwm.features.system_ui.visible_row_target(1), None);
        jwm.toggle_clipboard_mark(&mut backend);
        jwm.copy_selected_clipboard(&mut backend);
        assert_eq!(backend.clipboard_offers, ["current\nolder"]);
    }

    #[test]
    fn arriving_notifications_must_be_painted_before_dismissal() {
        use crate::jwm::features::notifications::NotificationRequest;

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let old = notification_center_with_chips(&mut jwm);
        jwm.sync_system_ui(&mut backend);
        let new = jwm.post_notification(
            &mut backend,
            &NotificationRequest {
                summary: "New message".into(),
                ..Default::default()
            },
            0,
        );
        assert!(jwm.system_ui_dirty);
        backend.system_ui_hit = SystemUiHitTarget::Item(0, 0.0);
        for count in [2, 1] {
            <Jwm as WMController>::on_button_press(
                &mut jwm,
                &mut backend,
                HitTarget::Background { output: None },
                0,
                2,
                0,
            );
            assert_eq!(jwm.features.notifications.len(), count);
            assert!(jwm.features.notifications.get(old).is_some());
            assert_eq!(jwm.features.notifications.get(new).is_some(), count == 2);
        }
    }

    #[test]
    fn right_click_pins_the_pointed_copy_without_changing_the_clipboard() {
        use crate::jwm::features::system_ui::SystemUiState;

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        for i in 0..30 {
            jwm.features.clipboard.record(&format!("copy {i}"), 1);
        }
        jwm.features.clipboard.record("latest", 1);
        jwm.features.system_ui = SystemUiState::clipboard_picker(&jwm.features.clipboard);
        assert_eq!(jwm.features.system_ui.scroll_list(6.0), Some(true));
        for (row, pinned) in [(2, true), (0, false)] {
            backend.system_ui_hit = SystemUiHitTarget::Item(row, 0.0);
            <Jwm as WMController>::on_button_press(
                &mut jwm,
                &mut backend,
                HitTarget::Background { output: None },
                0,
                3,
                0,
            );
            let snapshot = jwm.clipboard_json();
            assert_eq!(snapshot["entries"][0]["preview"], "latest");
            assert_eq!(snapshot["entries"][8]["pinned"], pinned);
            assert_eq!(jwm.features.system_ui.selected_clipboard(), Some(8));
            let overlay = backend.system_ui_updates.last().unwrap().as_ref().unwrap();
            assert!(overlay.items[overlay.selected.unwrap()].contains("copy 22"));
        }
    }

    #[test]
    fn middle_click_forgets_the_pointed_clipboard_row() {
        use crate::jwm::features::ClipboardEntry;
        use crate::jwm::features::system_ui::SystemUiState;

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        // Recorded in order: newest ("gamma") is history index 0.
        jwm.features.clipboard.record("alpha", 1);
        jwm.features.clipboard.record("beta", 2);
        jwm.features.clipboard.record("gamma", 3);
        jwm.features.system_ui = SystemUiState::clipboard_picker(&jwm.features.clipboard);
        assert_eq!(jwm.features.system_ui.selected_clipboard(), Some(0));

        // Highlight stays on newest; middle-click the second visible row
        // (history index 1 = "beta") — point-who-forgets, like switcher close.
        backend.system_ui_hit = SystemUiHitTarget::Item(1, 0.0);
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            2,
            0,
        );

        let texts: Vec<&str> = jwm
            .features
            .clipboard
            .entries()
            .map(|entry| match entry {
                ClipboardEntry::Text { text, .. } => text.as_str(),
                ClipboardEntry::Png { .. } => "png",
            })
            .collect();
        assert_eq!(texts, ["gamma", "alpha"], "the pointed row is forgotten");
        assert!(
            jwm.features.system_ui.is_clipboard_picker(),
            "forget keeps the picker open"
        );
        assert_eq!(
            jwm.features.clipboard.len(),
            2,
            "one entry gone — never clear-all"
        );
    }

    #[test]
    fn middle_click_on_clipboard_blank_is_inert() {
        use crate::jwm::features::ClipboardEntry;
        use crate::jwm::features::system_ui::SystemUiState;

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.clipboard.record("keep-me", 1);
        jwm.features.system_ui = SystemUiState::clipboard_picker(&jwm.features.clipboard);

        for hit in [
            SystemUiHitTarget::Panel,
            SystemUiHitTarget::Outside,
            SystemUiHitTarget::Unavailable,
        ] {
            backend.system_ui_hit = hit;
            <Jwm as WMController>::on_button_press(
                &mut jwm,
                &mut backend,
                HitTarget::Background { output: None },
                0,
                2,
                0,
            );
            assert!(
                jwm.features.system_ui.is_clipboard_picker(),
                "blank middle-click must not dismiss the picker ({hit:?})"
            );
            let texts: Vec<&str> = jwm
                .features
                .clipboard
                .entries()
                .map(|entry| match entry {
                    ClipboardEntry::Text { text, .. } => text.as_str(),
                    ClipboardEntry::Png { .. } => "png",
                })
                .collect();
            assert_eq!(
                texts,
                ["keep-me"],
                "blank middle-click must forget nothing ({hit:?})"
            );
        }
    }

    /// The system-UI button-press arm must route clipboard button 2 through
    /// `forget_selected_clipboard` (after selecting the pointed row) and must
    /// not grow a clear-all or notification clear path. Needles are built at
    /// runtime so this cannot match its own source.
    #[test]
    fn clipboard_middle_click_routes_through_the_forget_path() {
        const SOURCE: &str = include_str!("event_dispatcher.rs");
        let compact: String = SOURCE.chars().filter(|c| !c.is_whitespace()).collect();

        let press = compact
            .split_once("fndispatch_pointer_press(")
            .expect("dispatch_pointer_press")
            .1;
        let system_ui = press
            .split_once("ifself.features.system_ui.is_active(){")
            .expect("the system-ui pointer branch")
            .1
            .split_once("//Annotationmode:")
            .expect("the end of the system-ui pointer branch")
            .0;

        let arm = concat!(
            "2ifself.features.system_ui.is_clipboard",
            "_picker()=>{ifletSystemUiHitTarget::Item(row,_)="
        );
        assert!(
            system_ui.contains(arm),
            "clipboard middle-click must gate on the picker and an Item hit"
        );
        assert!(
            system_ui.contains("select_visible_row(row)"),
            "middle-click must select the pointed row before forgetting"
        );
        assert!(
            system_ui.contains(&format!("{}(", "forget_selected_clipboard")),
            "middle-click must share the keyboard forget path"
        );
        assert!(
            !system_ui.contains(&format!("{}(", "clear_clipboard_history")),
            "middle-click must never clear-all"
        );
        assert!(
            !system_ui.contains("clear_notifications") && !system_ui.contains("clear_all"),
            "middle-click must not touch notification clear-all"
        );
    }

    /// Notification-center button 2 must select the pointed row and dismiss
    /// through `close_notification(..., Dismissed)` — the twin of `d` /
    /// Delete — never Return (invoke) and never clear-all. Needles are built
    /// at runtime so this cannot match its own source.
    #[test]
    fn notification_center_middle_click_routes_through_the_dismiss_path() {
        const SOURCE: &str = include_str!("event_dispatcher.rs");
        let compact: String = SOURCE.chars().filter(|c| !c.is_whitespace()).collect();

        let press = compact
            .split_once("fndispatch_pointer_press(")
            .expect("dispatch_pointer_press")
            .1;
        let system_ui = press
            .split_once("ifself.features.system_ui.is_active(){")
            .expect("the system-ui pointer branch")
            .1
            .split_once("//Annotationmode:")
            .expect("the end of the system-ui pointer branch")
            .0;

        let arm = concat!(
            "2ifself.features.system_ui.is_notification",
            "_center()=>{ifletSystemUiHitTarget::Item(row,_)="
        );
        assert!(
            system_ui.contains(arm),
            "notification middle-click must gate on the center and an Item hit"
        );
        assert!(
            system_ui.contains("select_visible_row(row)"),
            "middle-click must select the pointed row before dismissing"
        );
        assert!(
            system_ui.contains(&format!("{}(", "close_notification")),
            "middle-click must share the keyboard dismiss path"
        );
        assert!(
            system_ui.contains("CloseReason::Dismissed"),
            "middle-click must dismiss, not request/expire"
        );
        // The dismiss arm must not replay Return (invoke / action-less
        // dismiss-via-Enter) and must not clear the whole history.
        let notif = system_ui
            .find("is_notification_center()")
            .expect("notification middle-click arm");
        let wifi_bt = system_ui
            .find("is_wifi_picker()")
            .expect("Wi-Fi/BT middle-click arm");
        let arm_body = &system_ui[notif..wifi_bt];
        assert!(
            !arm_body.contains("KEY_Return") && !arm_body.contains("invoke_notification_action"),
            "middle-click must dismiss, not invoke"
        );
        assert!(
            !arm_body.contains(&format!("{}(", "clear_notifications")),
            "middle-click must never clear-all"
        );
        // One-shot clipboard stays ahead; armed Wi-Fi/BT stays after.
        let clipboard = system_ui
            .find("is_clipboard_picker()")
            .expect("clipboard middle-click arm");
        assert!(
            clipboard < notif && notif < wifi_bt,
            "notification dismiss must sit between clipboard and Wi-Fi/BT"
        );
    }

    #[test]
    fn middle_click_dismisses_the_pointed_notification_row() {
        use crate::jwm::features::NotificationCenter;
        use crate::jwm::features::notifications::NotificationRequest;

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.notifications = NotificationCenter::new();
        let older = jwm.features.notifications.push(
            &NotificationRequest {
                app: "mail".into(),
                summary: "older".into(),
                ..Default::default()
            },
            1_000,
            false,
        );
        let newer = jwm.features.notifications.push(
            &NotificationRequest {
                app: "chat".into(),
                summary: "newer".into(),
                ..Default::default()
            },
            2_000,
            false,
        );
        jwm.features.system_ui = crate::jwm::features::SystemUiState::notification_center(
            &jwm.features.notifications,
            3_000,
        );
        // Newest first: row 0 = newer, row 1 = older. Highlight stays on
        // newest; middle-click the second row — point-who-dismisses.
        assert_eq!(
            jwm.features
                .system_ui
                .selected_notification()
                .map(|(id, _)| id),
            Some(newer)
        );
        backend.system_ui_hit = SystemUiHitTarget::Item(1, 0.0);
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            2,
            0,
        );

        assert!(
            jwm.features.notifications.get(older).is_none(),
            "the pointed row is dismissed"
        );
        assert!(
            jwm.features.notifications.get(newer).is_some(),
            "the highlighted sibling stays"
        );
        assert!(
            jwm.features.system_ui.is_notification_center(),
            "dismiss keeps the panel open"
        );
        assert_eq!(
            jwm.features.notifications.len(),
            1,
            "one row gone — never clear-all"
        );
    }

    #[test]
    fn middle_click_on_notification_blank_is_inert() {
        use crate::jwm::features::NotificationCenter;
        use crate::jwm::features::notifications::NotificationRequest;

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.notifications = NotificationCenter::new();
        let id = jwm.features.notifications.push(
            &NotificationRequest {
                app: "keep".into(),
                summary: "keep-me".into(),
                ..Default::default()
            },
            1_000,
            false,
        );
        jwm.features.system_ui = crate::jwm::features::SystemUiState::notification_center(
            &jwm.features.notifications,
            2_000,
        );

        for hit in [
            SystemUiHitTarget::Panel,
            SystemUiHitTarget::Outside,
            SystemUiHitTarget::Unavailable,
        ] {
            backend.system_ui_hit = hit;
            <Jwm as WMController>::on_button_press(
                &mut jwm,
                &mut backend,
                HitTarget::Background { output: None },
                0,
                2,
                0,
            );
            assert!(
                jwm.features.system_ui.is_notification_center(),
                "blank middle-click must not dismiss the panel ({hit:?})"
            );
            assert!(
                jwm.features.notifications.get(id).is_some(),
                "blank middle-click must dismiss nothing ({hit:?})"
            );
        }
    }

    #[test]
    fn middle_click_dismisses_a_row_with_actions_without_invoking() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let id = notification_center_with_chips(&mut jwm);
        // Row 0 is the notification itself (strip is row 1). Middle-click
        // must share `d`, not Return — the record closes as dismissed.
        // (Invoke would also close it; the route pin above is what forbids
        // ActionInvoked on this path.)
        backend.system_ui_hit = SystemUiHitTarget::Item(0, 0.0);
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            2,
            0,
        );
        assert!(
            jwm.features.notifications.get(id).is_none(),
            "middle-click dismisses even when the row offers actions"
        );
        assert!(
            jwm.features.system_ui.is_notification_center(),
            "dismiss keeps the panel open"
        );
    }

    #[test]
    fn middle_click_on_the_action_strip_is_inert() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let id = notification_center_with_chips(&mut jwm);
        let strip = jwm
            .features
            .system_ui
            .notification_strip_visible_row()
            .expect("selected row draws a strip");

        // text_x past the gutter lands on a chip for left-click; middle-click
        // must still refuse — chips stay left-only, and the strip is not a
        // selectable row so select_visible_row misses.
        backend.system_ui_hit = SystemUiHitTarget::Item(strip, 94.0);
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            2,
            0,
        );
        assert!(
            jwm.features.notifications.get(id).is_some(),
            "middle-click on a chip must neither invoke nor dismiss"
        );
        assert_eq!(
            jwm.features.system_ui.selected_notification(),
            Some((id, Some("default".to_string()))),
            "the row and its action cursor are untouched"
        );
        assert!(
            jwm.features.system_ui.is_notification_center(),
            "strip middle-click must not dismiss the panel"
        );
    }

    /// Wi-Fi / Bluetooth middle-click must share keyboard `d`'s two-press
    /// armed forget (select → forget helper), stay inert under a prompt, and
    /// leave the one-shot clipboard arm alone. Needles are built at runtime.
    #[test]
    fn wifi_and_bluetooth_middle_click_route_through_the_armed_forget() {
        const SOURCE: &str = include_str!("event_dispatcher.rs");
        let compact: String = SOURCE.chars().filter(|c| !c.is_whitespace()).collect();

        let press = compact
            .split_once("fndispatch_pointer_press(")
            .expect("dispatch_pointer_press")
            .1;
        let system_ui = press
            .split_once("ifself.features.system_ui.is_active(){")
            .expect("the system-ui pointer branch")
            .1
            .split_once("//Annotationmode:")
            .expect("the end of the system-ui pointer branch")
            .0;

        let arm = concat!(
            "2if(self.features.system_ui.is_wifi_picker()",
            "||self.features.system_ui.is_bluetooth_picker())",
            "&&!self.features.system_ui.is_prompting()"
        );
        assert!(
            system_ui.contains(arm),
            "Wi-Fi/BT middle-click must gate on those pickers and no prompt"
        );
        assert!(
            system_ui.contains(&format!("{}(", "forget_selected_wifi")),
            "Wi-Fi middle-click must share the keyboard forget path"
        );
        assert!(
            system_ui.contains(&format!("{}(", "forget_selected_bluetooth")),
            "Bluetooth middle-click must share the keyboard forget path"
        );
        // Clipboard stays the one-shot arm ahead of the armed Wi-Fi/BT arm.
        let clipboard = system_ui
            .find("is_clipboard_picker()")
            .expect("clipboard middle-click arm");
        let wifi_bt = system_ui
            .find("is_wifi_picker()")
            .expect("Wi-Fi/BT middle-click arm");
        assert!(
            clipboard < wifi_bt,
            "clipboard one-shot must stay a separate arm ahead of Wi-Fi/BT"
        );
    }

    /// Hub Volume / Input / Network / Bluetooth / DND / Caffeine / Night Light
    /// / Power Profile / Media / Shell / Audio Output / Session / Lock* button 2
    /// must select the pointed row and share the keyboard path — `KEY_m` for
    /// mute rows, `KEY_Left` for connectivity radios, `KEY_Return` for toggle /
    /// Power Profile / Shell / Audio Output / Session / Lock* rows (OSD /
    /// activate path), `KEY_p` for Media cycle-pin. Brightness and read-only
    /// rows stay out of the gate. Needles are built at runtime so this cannot
    /// match its own source.
    #[test]
    fn control_center_hub_middle_click_routes_mute_radio_and_toggles() {
        const SOURCE: &str = include_str!("event_dispatcher.rs");
        let compact: String = SOURCE.chars().filter(|c| !c.is_whitespace()).collect();

        let press = compact
            .split_once("fndispatch_pointer_press(")
            .expect("dispatch_pointer_press")
            .1;
        let system_ui = press
            .split_once("ifself.features.system_ui.is_active(){")
            .expect("the system-ui pointer branch")
            .1
            .split_once("//Annotationmode:")
            .expect("the end of the system-ui pointer branch")
            .0;

        let arm = concat!(
            "2ifself.features.system_ui.is_control",
            "_center()=>{usecrate::backend::common_define::keys;",
            "usecrate::jwm::features::ControlKind;",
            "ifletSystemUiHitTarget::Item(row,_)="
        );
        assert!(
            system_ui.contains(arm),
            "Hub middle-click must gate on the Hub and an Item hit"
        );
        assert!(
            system_ui.contains("ControlKind::Volume")
                && system_ui.contains("ControlKind::AudioInput")
                && system_ui.contains("ControlKind::Network")
                && system_ui.contains("ControlKind::Bluetooth")
                && system_ui.contains("ControlKind::DoNotDisturb")
                && system_ui.contains("ControlKind::Caffeine")
                && system_ui.contains("ControlKind::NightLight")
                && system_ui.contains("ControlKind::PowerProfile")
                && system_ui.contains("ControlKind::Media")
                && system_ui.contains("ControlKind::Shell(_)")
                && system_ui.contains("ControlKind::AudioOutput")
                && system_ui.contains("ControlKind::Session")
                && system_ui.contains("ControlKind::LockScreen")
                && system_ui.contains("ControlKind::LockMonitor")
                && system_ui.contains("ControlKind::UnlockMonitor"),
            "middle-click must cover mute, radio, toggle, Power Profile, Media, Shell, Audio Output, Session, and Lock* Hub rows"
        );
        assert!(
            system_ui.contains("select_visible_row(row)"),
            "middle-click must select the pointed row before acting"
        );
        assert!(
            system_ui.contains(&format!("{}(", "handle_control_center_key")),
            "middle-click must share the keyboard path"
        );

        let wifi_bt = system_ui
            .find("is_wifi_picker()")
            .expect("Wi-Fi/BT middle-click arm");
        let hub = system_ui
            .find("2ifself.features.system_ui.is_control_center()")
            .expect("Hub middle-click arm");
        let catch_all = system_ui[hub..]
            .find("_=>{}")
            .expect("the middle-click catch-all");
        let arm_body = &system_ui[hub..hub + catch_all];
        assert!(
            !arm_body.contains("ControlKind::Brightness")
                && !arm_body.contains("ControlKind::Battery")
                && !arm_body.contains("ControlKind::Cpu")
                && !arm_body.contains("ControlKind::Memory")
                && !arm_body.contains("ControlKind::NetworkThroughput"),
            "Brightness and read-only rows must stay out of the middle-click gate"
        );
        assert!(
            arm_body.contains("keys::KEY_m")
                && arm_body.contains("keys::KEY_Left")
                && arm_body.contains("keys::KEY_Return")
                && arm_body.contains("keys::KEY_p"),
            "middle-click must mute with m, toggle radios with Left, activate Shell/Audio Output/Session/Lock*/toggles/Power Profile with Return, and Media-pin with p"
        );
        assert!(
            !arm_body.contains("KEY_space"),
            "middle-click must not replay Space"
        );
        assert!(
            !arm_body.contains("toggle_mic_mute")
                && !arm_body.contains("request_radio_set")
                && !arm_body.contains("toggle_dnd")
                && !arm_body.contains("toggle_idle_inhibit")
                && !arm_body.contains("toggle_night_light")
                && !arm_body.contains("cycle_media_player")
                && !arm_body.contains("queue_power_profile_request")
                && !arm_body.contains("open_shell_hub_route")
                && !arm_body.contains("lock_monitor")
                && !arm_body.contains("session_menu"),
            "middle-click must reach mute/radio/toggles/pin/activate through the key path, not call helpers directly"
        );
        assert!(
            wifi_bt < hub,
            "Hub middle-click must sit after the picker forget arms"
        );
    }

    /// Theme / Wallpaper / Audio / Players / Session picker middle-click must
    /// select the pointed row and share the Enter / apply path left-click uses.
    /// Wallpaper Preview middle-click applies without picking a list row.
    /// Needles are built at runtime so this cannot match its own source.
    #[test]
    fn picker_middle_click_applies_like_enter() {
        const SOURCE: &str = include_str!("event_dispatcher.rs");
        let compact: String = SOURCE.chars().filter(|c| !c.is_whitespace()).collect();

        let press = compact
            .split_once("fndispatch_pointer_press(")
            .expect("dispatch_pointer_press")
            .1;
        let system_ui = press
            .split_once("ifself.features.system_ui.is_active(){")
            .expect("the system-ui pointer branch")
            .1
            .split_once("//Annotationmode:")
            .expect("the end of the system-ui pointer branch")
            .0;

        let theme = system_ui
            .find("2ifself.features.system_ui.is_theme_picker()")
            .expect("Theme middle-click arm");
        let wallpaper = system_ui
            .find("2ifself.features.system_ui.is_wallpaper_picker()")
            .expect("Wallpaper middle-click arm");
        let audio = system_ui
            .find("2ifself.features.system_ui.audio_picker_direction().is_some()")
            .expect("Audio middle-click arm");
        let players = system_ui
            .find("2ifself.features.system_ui.is_media_players_picker()")
            .expect("Players middle-click arm");
        let session = system_ui
            .find("2ifself.features.system_ui.is_session_menu()")
            .expect("Session menu middle-click arm");
        let launcher = system_ui
            .find("2ifself.features.system_ui.is_launcher()")
            .expect("Launcher middle-click arm");
        let hub = system_ui
            .find("2ifself.features.system_ui.is_control_center()")
            .expect("Hub middle-click arm");
        let wifi_bt = system_ui
            .find("is_wifi_picker()")
            .expect("Wi-Fi/BT middle-click arm");

        assert!(
            wifi_bt < theme
                && theme < wallpaper
                && wallpaper < audio
                && audio < players
                && players < session
                && session < launcher
                && launcher < hub,
            "picker apply arms must sit between Wi-Fi/BT forget and Hub mute/toggle"
        );

        let theme_body = &system_ui[theme..wallpaper];
        assert!(
            theme_body.contains("select_visible_row(row)")
                && theme_body.contains(&format!("{}(", "apply_selected_theme")),
            "Theme middle-click must select then apply like Enter"
        );

        let wallpaper_body = &system_ui[wallpaper..audio];
        assert!(
            wallpaper_body.contains("select_visible_row(row)")
                && wallpaper_body.contains("SystemUiHitTarget::Preview")
                && wallpaper_body
                    .matches(&format!("{}(", "apply_selected_wallpaper"))
                    .count()
                    >= 2,
            "Wallpaper middle-click must apply on a list row and on Preview"
        );

        let audio_body = &system_ui[audio..players];
        assert!(
            audio_body.contains("select_visible_row(row)")
                && audio_body.contains(&format!("{}(", "use_selected_audio_device")),
            "Audio picker middle-click must select then switch like Enter"
        );

        let players_body = &system_ui[players..session];
        assert!(
            players_body.contains("select_visible_row(row)")
                && players_body.contains(&format!("{}(", "apply_selected_media_player")),
            "Players middle-click must select then pin like Enter"
        );

        let session_body = &system_ui[session..launcher];
        assert!(
            session_body.contains("select_visible_row(row)")
                && session_body.contains(&format!("{}(", "handle_session_menu_key"))
                && session_body.contains("keys::KEY_Return"),
            "Session menu middle-click must select then share the Enter key path"
        );
        assert!(
            !session_body.contains("logout")
                && !session_body.contains("reboot")
                && !session_body.contains("poweroff"),
            "Session menu middle-click must not short-circuit the two-press confirm"
        );

        let launcher_body = &system_ui[launcher..hub];
        assert!(
            launcher_body.contains(&format!("{}(", "activate_system_ui_pointer_row")),
            "Launcher middle-click must activate through the same pointer Enter path"
        );
    }

    /// Wallpaper side-preview left-click must apply the highlight through
    /// `apply_selected_wallpaper` — the twin of Enter — never dismiss like
    /// Outside and never pick a list row. Needles are built at runtime.
    #[test]
    fn wallpaper_preview_click_applies_the_highlight() {
        const SOURCE: &str = include_str!("event_dispatcher.rs");
        let compact: String = SOURCE.chars().filter(|c| !c.is_whitespace()).collect();

        let press = compact
            .split_once("fndispatch_pointer_press(")
            .expect("dispatch_pointer_press")
            .1;
        let system_ui = press
            .split_once("ifself.features.system_ui.is_active(){")
            .expect("the system-ui pointer branch")
            .1
            .split_once("//Annotationmode:")
            .expect("the end of the system-ui pointer branch")
            .0;

        let preview = system_ui
            .find("SystemUiHitTarget::Preview=>{")
            .expect("Preview left-click arm");
        let arm = &system_ui[preview..];
        assert!(
            arm.contains("is_wallpaper_picker()")
                && arm.contains(&format!("{}(", "apply_selected_wallpaper")),
            "Preview must apply only while the wallpaper picker is up"
        );
        assert!(
            !arm[..arm.find("SystemUiHitTarget::Outside").unwrap_or(arm.len())]
                .contains("dismiss_system_ui_from_pointer"),
            "Preview must not dismiss like the scrim"
        );
        assert!(
            system_ui.contains("SystemUiHitTarget::Outside=>{")
                && system_ui.contains(&format!("{}(", "dismiss_system_ui_from_pointer")),
            "Outside must still dismiss"
        );
        assert!(
            system_ui.contains("SystemUiHitTarget::Panel|SystemUiHitTarget::Unavailable=>{}"),
            "Panel chrome must stay inert"
        );
        assert!(
            system_ui.contains("arm_system_ui_query_replace"),
            "a click in the search field must arm replace"
        );
        assert!(
            system_ui.contains("system_ui_scroll_drag_x=Some(x)"),
            "a press on the scroll track must arm a drag"
        );
        assert!(
            system_ui.contains("system_ui_scroll_drag_t=Some(t)"),
            "the drag publishes the thumb fraction"
        );
        assert!(
            system_ui.contains("seek_scroll(t)"),
            "a click on the scroll track must seek the list"
        );
    }

    #[test]
    fn query_press_drag_and_release_edit_only_the_submitted_text() {
        let (mut jwm, mut backend) = painted_clipboard(&["中文", "other"]);
        for ch in "中👩🏽‍💻文".chars() {
            jwm.features
                .system_ui
                .push_clipboard_query(ch, &jwm.features.clipboard);
        }
        let click = |jwm: &mut Jwm, backend: &mut RenderSpyBackend, at, mods: Mods| {
            backend
                .key_ops
                .solar_modifiers
                .store(mods.bits() as u32, AtomicOrdering::Relaxed);
            backend.system_ui_hit = SystemUiHitTarget::QueryAt(at);
            capture_press(jwm, backend, 60., 10.);
            capture_release(jwm, backend, 60., 10.);
            assert_eq!(jwm.features.system_ui.query_drag_anchor(), None);
        };
        let (start, end) = ("中".len(), "中👩🏽‍💻".len());
        click(&mut jwm, &mut backend, start, Mods::empty());
        assert!(jwm.system_ui_query_replace);
        click(&mut jwm, &mut backend, end, Mods::empty());
        assert!(!jwm.system_ui_query_replace);
        assert_eq!(jwm.features.system_ui.search_cursor().unwrap().caret, end);
        click(&mut jwm, &mut backend, start, Mods::SHIFT);
        let cursor = jwm.features.system_ui.search_cursor().unwrap();
        assert_eq!((cursor.anchor, cursor.caret), (end, start));
        click(&mut jwm, &mut backend, start + 1, Mods::CONTROL);
        assert_eq!(jwm.features.system_ui.search_cursor(), Some(cursor));
        click(&mut jwm, &mut backend, 0, Mods::CONTROL);
        assert_eq!(jwm.features.system_ui.search_cursor().unwrap().caret, 0);
        backend
            .key_ops
            .solar_modifiers
            .store(0, AtomicOrdering::Relaxed);
        backend.system_ui_hit = SystemUiHitTarget::QueryAt(start);
        capture_press(&mut jwm, &mut backend, 60., 10.);
        assert_eq!(jwm.features.system_ui.query_drag_anchor(), Some(start));
        backend.system_ui_hit = SystemUiHitTarget::QueryAt(end);
        // No intermediate motion is required for a quick drag.
        capture_release(&mut jwm, &mut backend, 90., 10.);
        assert!(!jwm.system_ui_query_replace);
        let cursor = jwm.features.system_ui.search_cursor().unwrap();
        assert_eq!((cursor.anchor, cursor.caret), (start, end));
        jwm.features
            .system_ui
            .pop_clipboard_query(&jwm.features.clipboard);
        assert_eq!(jwm.features.system_ui.search_query(), Some("中文"));
        assert_eq!(jwm.features.system_ui.selected_clipboard(), Some(1));
        assert_eq!(jwm.features.system_ui.query_drag_anchor(), None);
    }

    #[test]
    fn a_click_on_the_scroll_track_jumps_the_list() {
        use crate::jwm::features::system_ui::SystemUiState;

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        for i in 0..12 {
            jwm.features
                .clipboard
                .record(&format!("clip-{i}"), i as u64);
        }
        jwm.features.system_ui = SystemUiState::clipboard_picker(&jwm.features.clipboard);
        assert_eq!(jwm.features.system_ui.selected_clipboard(), Some(0));

        backend.system_ui_hit = SystemUiHitTarget::Scrollbar(1.0);
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            1,
            0,
        );
        assert_eq!(
            jwm.features.system_ui.selected_clipboard(),
            Some(11),
            "the bottom of the track selects the last row"
        );
        assert!(
            jwm.features.system_ui.is_clipboard_picker(),
            "seeking must not dismiss the picker"
        );
        assert!(
            jwm.system_ui_scroll_drag_x.is_some(),
            "the press arms a scroll drag"
        );
        assert_eq!(jwm.system_ui_scroll_drag_t, Some(1.0));

        backend.system_ui_hit = SystemUiHitTarget::Scrollbar(0.0);
        <Jwm as WMController>::on_motion_notify(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0.0,
            10.0,
            0,
        );
        assert_eq!(
            jwm.features.system_ui.selected_clipboard(),
            Some(0),
            "dragging the track back to the top selects the first row"
        );

        backend.system_ui_hit = SystemUiHitTarget::Query;
        backend.system_ui_scroll_t = Some(1.0);
        <Jwm as WMController>::on_motion_notify(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0.0,
            2000.0,
            0,
        );
        assert_eq!(
            jwm.features.system_ui.selected_clipboard(),
            Some(11),
            "dragging past the bottom of the track still seeks the last row"
        );

        <Jwm as WMController>::on_button_release(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            1,
            0,
        );
        assert!(jwm.system_ui_scroll_drag_x.is_none());

        jwm.features
            .system_ui
            .push_clipboard_query('z', &jwm.features.clipboard);
        assert!(jwm.features.system_ui.has_search_query());
        backend.system_ui_hit = SystemUiHitTarget::Query;
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            1,
            0,
        );
        assert!(
            jwm.system_ui_query_replace,
            "a click in a non-empty search field arms replace"
        );
        assert!(
            jwm.features.system_ui.is_clipboard_picker(),
            "the search field does not dismiss the picker"
        );

        backend.system_ui_hit = SystemUiHitTarget::QueryClear;
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            1,
            0,
        );
        assert!(jwm.features.system_ui.has_search_query());
        <Jwm as WMController>::on_button_release(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            1,
            0,
        );
        assert!(!jwm.features.system_ui.has_search_query());
        assert!(!jwm.system_ui_query_replace);
        assert!(jwm.features.system_ui.is_clipboard_picker());
    }

    fn wifi_row(ssid: &str) -> crate::jwm::features::WifiNetwork {
        crate::jwm::features::WifiNetwork {
            ssid: ssid.to_string(),
            signal: 70,
            security: "WPA2".into(),
            in_use: false,
        }
    }

    fn bonded_bt(address: &str, name: &str) -> crate::jwm::features::BluetoothDevice {
        crate::jwm::features::BluetoothDevice {
            address: address.to_string(),
            name: name.to_string(),
            connected: false,
            paired: true,
            rssi: None,
            battery: None,
        }
    }

    fn unpaired_bt(address: &str, name: &str) -> crate::jwm::features::BluetoothDevice {
        crate::jwm::features::BluetoothDevice {
            address: address.to_string(),
            name: name.to_string(),
            connected: false,
            paired: false,
            rssi: None,
            battery: None,
        }
    }

    #[test]
    fn wifi_password_pointer_uses_the_pressed_action_and_only_submits_on_release() {
        use crate::backend::api::PromptAction::{Cancel, Submit};
        use crate::jwm::features::SystemUiState;

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = SystemUiState::wifi_picker("");
        jwm.features
            .system_ui
            .set_wifi_networks(&[wifi_row("Alpha"), wifi_row("Beta")]);
        let click = |jwm: &mut Jwm, backend: &mut RenderSpyBackend, hit| {
            backend.system_ui_hit = hit;
            capture_press(jwm, backend, 20., 20.);
            capture_release(jwm, backend, 20., 20.);
        };
        click(&mut jwm, &mut backend, SystemUiHitTarget::Item(1, 0.));
        let overlay = backend.system_ui_updates.last().unwrap().as_ref().unwrap();
        assert!(overlay.title.contains("Beta") && overlay.password_prompt.is_some());
        assert_eq!(overlay.query.as_deref(), Some(""));
        assert!(overlay.query_prompt.is_none() && overlay.scroll.is_none());
        assert!(jwm.features.wifi_connect.is_none());
        jwm.features.system_ui.push_char('x');
        click(&mut jwm, &mut backend, SystemUiHitTarget::QueryClear);
        assert_eq!(
            jwm.features.system_ui.overlay_parts().query.as_deref(),
            Some("")
        );
        click(&mut jwm, &mut backend, SystemUiHitTarget::Prompt(Submit));
        assert!(jwm.features.wifi_connect.is_none());
        jwm.features.system_ui.push_char('x');
        backend.system_ui_hit = SystemUiHitTarget::Prompt(Submit);
        capture_press(&mut jwm, &mut backend, 20., 20.);
        backend.system_ui_hit = SystemUiHitTarget::Prompt(Cancel);
        capture_release(&mut jwm, &mut backend, 50., 20.);
        assert!(jwm.features.wifi_connect.is_none());
        assert_eq!(
            jwm.features.system_ui.overlay_parts().query.as_deref(),
            Some("•")
        );
        click(&mut jwm, &mut backend, SystemUiHitTarget::Prompt(Cancel));
        assert_eq!(
            jwm.features.system_ui.selected_wifi(),
            Some(("Beta".into(), true))
        );
        assert!(!jwm.features.system_ui.is_prompting());
        click(&mut jwm, &mut backend, SystemUiHitTarget::Item(1, 0.));
        for ch in "fixture-pass".chars() {
            jwm.features.system_ui.push_char(ch);
        }
        backend.system_ui_hit = SystemUiHitTarget::Prompt(Submit);
        capture_press(&mut jwm, &mut backend, 20., 20.);
        assert!(jwm.features.wifi_connect.is_none());
        capture_release(&mut jwm, &mut backend, 20., 20.);
        assert!(jwm.features.wifi_connect.is_some());
        assert!(!jwm.features.system_ui.is_prompting());
        assert!(
            !jwm.features
                .system_ui
                .overlay_text()
                .contains("fixture-pass")
        );
    }

    #[test]
    fn middle_click_arms_then_confirms_wifi_forget() {
        use crate::jwm::features::system_ui::SystemUiState;

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = SystemUiState::wifi_picker("");
        jwm.features
            .system_ui
            .set_wifi_networks(&[wifi_row("Alpha"), wifi_row("Beta")]);

        backend.system_ui_hit = SystemUiHitTarget::Item(1, 0.0);
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            2,
            0,
        );
        assert!(
            jwm.features
                .system_ui
                .overlay_parts()
                .items
                .iter()
                .any(|row| row.contains("again to forget")),
            "first middle-click arms the pointed row"
        );
        assert!(
            jwm.features.wifi_forget.is_none(),
            "first middle-click must not delete yet"
        );
        assert_eq!(
            jwm.features
                .system_ui
                .selected_wifi()
                .map(|(ssid, _)| ssid)
                .as_deref(),
            Some("Beta"),
            "middle-click selects the pointed row before arming"
        );

        // Second middle-click on the same armed row confirms — same as `d`.
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            2,
            0,
        );
        assert!(
            !jwm.features
                .system_ui
                .overlay_parts()
                .items
                .iter()
                .any(|row| row.contains("again to forget")),
            "second middle-click disarms and hands the SSID to the worker"
        );
        assert!(
            jwm.features.wifi_forget.is_some(),
            "confirm queues the profile-delete worker"
        );
        assert!(
            jwm.features.system_ui.is_wifi_picker(),
            "forget keeps the picker open"
        );
    }

    #[test]
    fn middle_click_on_wifi_blank_is_inert() {
        use crate::jwm::features::system_ui::SystemUiState;

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = SystemUiState::wifi_picker("");
        jwm.features
            .system_ui
            .set_wifi_networks(&[wifi_row("Keep")]);

        for hit in [
            SystemUiHitTarget::Panel,
            SystemUiHitTarget::Outside,
            SystemUiHitTarget::Unavailable,
        ] {
            backend.system_ui_hit = hit;
            <Jwm as WMController>::on_button_press(
                &mut jwm,
                &mut backend,
                HitTarget::Background { output: None },
                0,
                2,
                0,
            );
            assert!(
                jwm.features.system_ui.is_wifi_picker(),
                "blank middle-click must not dismiss the picker ({hit:?})"
            );
            assert!(
                !jwm.features
                    .system_ui
                    .overlay_parts()
                    .items
                    .iter()
                    .any(|row| row.contains("again to forget")),
                "blank middle-click must arm nothing ({hit:?})"
            );
            assert!(
                jwm.features.wifi_forget.is_none(),
                "blank middle-click must forget nothing ({hit:?})"
            );
        }
    }

    #[test]
    fn middle_click_is_inert_under_a_wifi_passphrase_prompt() {
        use crate::jwm::features::system_ui::SystemUiState;

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = SystemUiState::wifi_picker("");
        jwm.features
            .system_ui
            .set_wifi_networks(&[wifi_row("Alpha")]);
        jwm.features.system_ui.prompt_wifi_passphrase();
        assert!(jwm.features.system_ui.is_prompting_wifi_passphrase());

        backend.system_ui_hit = SystemUiHitTarget::Item(0, 0.0);
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            2,
            0,
        );
        assert!(
            jwm.features.system_ui.is_prompting_wifi_passphrase(),
            "middle-click must not dismiss the passphrase prompt"
        );
        assert!(
            !jwm.features
                .system_ui
                .overlay_parts()
                .items
                .iter()
                .any(|row| row.contains("again to forget")),
            "middle-click under a prompt must not arm forget"
        );
        assert!(jwm.features.wifi_forget.is_none());
    }

    #[test]
    fn middle_click_arms_then_confirms_bluetooth_forget() {
        use crate::jwm::features::system_ui::SystemUiState;

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = SystemUiState::bluetooth_picker("");
        jwm.features
            .system_ui
            .set_bluetooth_devices(&[bonded_bt("5C:FB:7C:1A:2B:3C", "WH-1000XM4")]);

        backend.system_ui_hit = SystemUiHitTarget::Item(0, 0.0);
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            2,
            0,
        );
        assert!(
            jwm.features
                .system_ui
                .overlay_parts()
                .items
                .iter()
                .any(|row| row.contains("again to forget")),
            "first middle-click arms the bonded device"
        );
        assert!(jwm.features.bluetooth_action.is_none());

        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            2,
            0,
        );
        assert!(
            !jwm.features
                .system_ui
                .overlay_parts()
                .items
                .iter()
                .any(|row| row.contains("again to forget")),
            "second middle-click hands the address to the remove worker"
        );
        assert!(
            jwm.features.bluetooth_action.is_some(),
            "confirm queues the device-action worker"
        );
    }

    #[test]
    fn middle_click_on_unpaired_bluetooth_refuses_like_d() {
        use crate::jwm::features::system_ui::SystemUiState;

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = SystemUiState::bluetooth_picker("");
        jwm.features
            .system_ui
            .set_bluetooth_devices(&[unpaired_bt("AA:BB:CC:DD:EE:FF", "Beacon")]);

        backend.system_ui_hit = SystemUiHitTarget::Item(0, 0.0);
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            2,
            0,
        );
        assert!(
            !jwm.features
                .system_ui
                .overlay_parts()
                .items
                .iter()
                .any(|row| row.contains("again to forget")),
            "an unpaired row must not arm"
        );
        assert!(
            jwm.features
                .system_ui
                .overlay_parts()
                .items
                .iter()
                .any(|row| row.contains("Not paired")),
            "unpaired middle-click must share keyboard `d`'s status refusal"
        );
        assert!(jwm.features.bluetooth_action.is_none());
    }

    #[test]
    fn middle_click_is_inert_under_a_bluetooth_pairing_prompt() {
        use crate::jwm::features::system_ui::SystemUiState;

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = SystemUiState::bluetooth_picker("");
        jwm.features
            .system_ui
            .set_bluetooth_devices(&[bonded_bt("5C:FB:7C:1A:2B:3C", "WH-1000XM4")]);
        jwm.features.system_ui.prompt_bluetooth_pairing(
            &crate::jwm::features::pairing::PairingPrompt::Pin,
            "WH-1000XM4",
        );
        assert!(jwm.features.system_ui.pairing_prompt().is_some());

        backend.system_ui_hit = SystemUiHitTarget::Item(0, 0.0);
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            2,
            0,
        );
        assert!(
            jwm.features.system_ui.pairing_prompt().is_some(),
            "middle-click must not dismiss the pairing prompt"
        );
        assert!(
            !jwm.features
                .system_ui
                .overlay_parts()
                .items
                .iter()
                .any(|row| row.contains("again to forget")),
            "middle-click under a pairing prompt must not arm forget"
        );
        assert!(jwm.features.bluetooth_action.is_none());
    }

    #[test]
    fn the_wheel_adjusts_the_slider_under_the_pointer_instead_of_browsing() {
        use crate::jwm::features::{ControlCenterInputs, ControlKind, SystemUiState};

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = SystemUiState::control_center(&ControlCenterInputs {
            volume: Some((45, false)),
            brightness: Some(60),
            ..Default::default()
        });
        // Flat list order: volume, brightness, night light, DND, … Park the
        // selection two rows away so "the wheel browsed" and "the wheel
        // adjusted the row under the pointer" land on different rows.
        jwm.features.system_ui.move_selection(2);
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::NightLight)
        );

        backend.system_ui_hit = SystemUiHitTarget::Item(1, 0.0);
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            5,
            0,
        );
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::Brightness),
            "scroll-on-slider selects the row under the pointer, not the next row"
        );
        assert_eq!(backend.system_ui_hover_updates.last(), Some(&None));

        // A wheel click over a row that is not a slider still browses —
        // relative to the selection, not to the row under the pointer.
        backend.system_ui_hit = SystemUiHitTarget::Item(3, 0.0);
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            5,
            0,
        );
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::NightLight),
            "browsing moves one row down from the selected brightness row"
        );
    }

    #[test]
    fn a_press_off_the_slider_bar_keeps_the_rows_ordinary_click() {
        use crate::jwm::features::{ControlCenterInputs, ControlKind, SystemUiState};

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = SystemUiState::control_center(&ControlCenterInputs {
            volume: Some((45, false)),
            brightness: Some(60),
            ..Default::default()
        });
        jwm.features.system_ui.move_selection(1);
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::Brightness)
        );

        // text_x 0 is the row's left edge — its icon, never the bar, whatever
        // the configured font measured — so the press runs the row's ordinary
        // click (the keyboard's Return) rather than positioning a slider.
        backend.system_ui_hit = SystemUiHitTarget::Item(0, 0.0);
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            1,
            0,
        );
        assert!(jwm.control_slider_drag.is_none());
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::Volume),
            "the click still selects and activates the row under the pointer"
        );
    }

    #[test]
    fn middle_click_on_the_volume_row_selects_and_mutes_like_m() {
        use crate::jwm::features::{ControlCenterInputs, ControlKind, SystemUiState};

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = SystemUiState::control_center(&ControlCenterInputs {
            volume: Some((45, false)),
            brightness: Some(60),
            ..Default::default()
        });
        jwm.features.system_ui.move_selection(1);
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::Brightness)
        );

        // Flat list: row 0 is Volume. Middle-click mutes like `m`, even on
        // the bar — it must not start a slider drag.
        backend.system_ui_hit = SystemUiHitTarget::Item(0, 0.0);
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            2,
            0,
        );
        assert!(jwm.control_slider_drag.is_none());
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::Volume),
            "middle-click selects the Volume row before muting"
        );
        assert!(
            jwm.features.system_ui.is_control_center(),
            "mute keeps the Hub open"
        );
    }

    #[test]
    fn middle_click_on_the_input_row_selects_and_mutes_like_m() {
        use crate::jwm::features::{ControlCenterInputs, ControlKind, SystemUiState};

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = SystemUiState::control_center(&ControlCenterInputs {
            volume: Some((45, false)),
            brightness: Some(60),
            audio_input: Some("Headset Microphone"),
            ..Default::default()
        });
        assert_eq!(
            jwm.features.system_ui.control_at_visible_row(2),
            Some(ControlKind::AudioInput)
        );
        jwm.features.system_ui.move_selection(1);
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::Brightness)
        );

        backend.system_ui_hit = SystemUiHitTarget::Item(2, 0.0);
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            2,
            0,
        );
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::AudioInput),
            "middle-click selects the Input row before muting"
        );
        assert!(
            jwm.features.system_ui.is_control_center(),
            "mute keeps the Hub open"
        );
    }

    #[test]
    fn middle_click_on_the_network_row_selects_and_toggles_like_left() {
        use crate::jwm::features::connectivity::test_commands;
        use crate::jwm::features::{ControlCenterInputs, ControlKind, LinkKind, SystemUiState};

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let network = crate::jwm::features::NetworkState {
            wifi_enabled: true,
            connection: Some("ENGINEAI".into()),
            kind: LinkKind::Wireless,
            signal: Some(72),
        };
        jwm.features.connectivity.network = Some(network.clone());
        jwm.features.system_ui = SystemUiState::control_center(&ControlCenterInputs {
            volume: Some((45, false)),
            brightness: Some(60),
            network: Some(&network),
            ..Default::default()
        });
        let network_row = (0..32)
            .find(|row| {
                jwm.features.system_ui.control_at_visible_row(*row) == Some(ControlKind::Network)
            })
            .expect("Network row");
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::Volume)
        );

        backend.system_ui_hit = SystemUiHitTarget::Item(network_row, 0.0);
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            2,
            0,
        );
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::Network),
            "middle-click selects the Network row before toggling"
        );
        assert!(
            jwm.features.system_ui.is_control_center(),
            "radio toggle keeps the Hub open"
        );
        assert!(
            !jwm.features
                .connectivity
                .network
                .as_ref()
                .unwrap()
                .wifi_enabled,
            "the click immediately requests Wi-Fi off"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while jwm.features.connectivity_poll.is_some() && std::time::Instant::now() < deadline {
            jwm.poll_connectivity_job();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(
            jwm.features.connectivity_poll.is_none(),
            "radio worker finished"
        );
        assert!(
            !jwm.features
                .connectivity
                .network
                .as_ref()
                .unwrap()
                .wifi_enabled,
            "the fake radio confirms the requested state after the worker completes"
        );
        assert_eq!(
            test_commands::calls()
                .iter()
                .filter(|(cmd, args)| cmd == "nmcli" && args == &["radio", "wifi", "off"])
                .count(),
            1,
            "the real click path sends exactly one off request to the fake executor"
        );
    }

    #[test]
    fn middle_click_on_the_bluetooth_row_selects_like_left() {
        use crate::jwm::features::{ControlCenterInputs, ControlKind, SystemUiState};

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let bluetooth = crate::jwm::features::BluetoothState {
            present: true,
            powered: true,
        };
        jwm.features.connectivity.bluetooth = bluetooth;
        jwm.features.system_ui = SystemUiState::control_center(&ControlCenterInputs {
            volume: Some((45, false)),
            brightness: Some(60),
            bluetooth: Some(&bluetooth),
            ..Default::default()
        });
        let bluetooth_row = (0..32)
            .find(|row| {
                jwm.features.system_ui.control_at_visible_row(*row) == Some(ControlKind::Bluetooth)
            })
            .expect("Bluetooth row");
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::Volume)
        );

        backend.system_ui_hit = SystemUiHitTarget::Item(bluetooth_row, 0.0);
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            2,
            0,
        );
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::Bluetooth),
            "middle-click selects the Bluetooth row before arming/toggling"
        );
        assert!(
            jwm.features.system_ui.is_control_center(),
            "BT power path keeps the Hub open"
        );
    }

    #[test]
    fn middle_click_on_a_non_hub_action_row_is_inert() {
        use crate::jwm::features::{ControlCenterInputs, ControlKind, SystemUiState};

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = SystemUiState::control_center(&ControlCenterInputs {
            volume: Some((45, false)),
            brightness: Some(60),
            audio_input: Some("Headset Microphone"),
            ..Default::default()
        });
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::Volume)
        );
        assert_eq!(
            jwm.features.system_ui.control_at_visible_row(1),
            Some(ControlKind::Brightness)
        );

        backend.system_ui_hit = SystemUiHitTarget::Item(1, 0.0);
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            2,
            0,
        );
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::Volume),
            "Brightness (and other non-mute/non-radio Hub rows) stay inert"
        );
    }

    #[test]
    fn middle_click_on_control_center_blank_is_inert() {
        use crate::jwm::features::{ControlCenterInputs, ControlKind, SystemUiState};

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = SystemUiState::control_center(&ControlCenterInputs {
            volume: Some((45, false)),
            brightness: Some(60),
            ..Default::default()
        });
        jwm.features.system_ui.move_selection(1);
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::Brightness)
        );

        for hit in [
            SystemUiHitTarget::Panel,
            SystemUiHitTarget::Outside,
            SystemUiHitTarget::Unavailable,
        ] {
            backend.system_ui_hit = hit;
            <Jwm as WMController>::on_button_press(
                &mut jwm,
                &mut backend,
                HitTarget::Background { output: None },
                0,
                2,
                0,
            );
            assert!(
                jwm.features.system_ui.is_control_center(),
                "blank middle-click must not dismiss the Hub ({hit:?})"
            );
            assert_eq!(
                jwm.features.system_ui.selected_control(),
                Some(ControlKind::Brightness),
                "blank middle-click must mute nothing ({hit:?})"
            );
        }
    }

    fn notification_center_with_chips(jwm: &mut Jwm) -> u32 {
        use crate::jwm::features::NotificationCenter;
        use crate::jwm::features::notifications::{NotificationAction, NotificationRequest};

        jwm.features.notifications = NotificationCenter::new();
        let act = |key: &str, label: &str| NotificationAction {
            key: key.into(),
            label: label.into(),
        };
        let id = jwm.features.notifications.push(
            &NotificationRequest {
                app: "updater".into(),
                summary: "Update ready".into(),
                actions: vec![act("later", "Later"), act("default", "Restart now")],
                ..Default::default()
            },
            1_000,
            false,
        );
        jwm.features.system_ui = crate::jwm::features::SystemUiState::notification_center(
            &jwm.features.notifications,
            2_000,
        );
        id
    }

    #[test]
    fn sender_filter_needs_a_matching_release_and_back_restores_the_action() {
        use crate::backend::api::NoticeButton;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let id = notification_center_with_chips(&mut jwm);
        let button = SystemUiHitTarget::Notice(NoticeButton::OnlySender(id));
        backend.system_ui_hit = button;
        capture_press(&mut jwm, &mut backend, 40., 30.);
        backend.system_ui_hit = SystemUiHitTarget::Notice(NoticeButton::Dismiss(id));
        capture_release(&mut jwm, &mut backend, 40., 100.);
        assert!(jwm.features.system_ui.notice_scope_app().is_none());
        backend.system_ui_hit = button;
        capture_press(&mut jwm, &mut backend, 40., 30.);
        capture_release(&mut jwm, &mut backend, 40., 30.);
        assert_eq!(jwm.features.system_ui.notice_scope_app(), Some("updater"));
        jwm.features.system_ui.move_notification_action(-1);
        backend.system_ui_hit = SystemUiHitTarget::Notice(NoticeButton::LeaveSender);
        capture_press(&mut jwm, &mut backend, 120., 20.);
        capture_release(&mut jwm, &mut backend, 120., 20.);
        assert_eq!(jwm.features.system_ui.search_query(), None);
        assert_eq!(
            jwm.features.system_ui.selected_notification_cursor(),
            Some((id, 1))
        );
        assert!(jwm.features.notifications.get(id).is_some());
    }

    #[test]
    fn notification_filter_release_must_match_the_pressed_shortcut() {
        use crate::backend::api::NoticeButton;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let id = notification_center_with_chips(&mut jwm);
        let shortcut = SystemUiHitTarget::Notice(NoticeButton::Actionable);
        backend.system_ui_hit = shortcut;
        capture_press(&mut jwm, &mut backend, 40., 30.);
        assert_eq!(jwm.features.system_ui.search_query(), None);
        backend.system_ui_hit = SystemUiHitTarget::Notice(NoticeButton::Search);
        capture_release(&mut jwm, &mut backend, 100., 30.);
        assert_eq!(jwm.features.system_ui.search_query(), None);
        backend.system_ui_hit = shortcut;
        capture_press(&mut jwm, &mut backend, 40., 30.);
        capture_release(&mut jwm, &mut backend, 40., 30.);
        assert_eq!(jwm.features.system_ui.search_query(), Some("has:actions "));
        assert_eq!(
            jwm.features.system_ui.selected_notification_cursor(),
            Some((id, 1))
        );
        assert!(jwm.features.notifications.get(id).is_some());
    }

    #[test]
    fn a_press_off_the_action_chips_fires_nothing() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let id = notification_center_with_chips(&mut jwm);
        // Row 0 is the notification, row 1 the action strip under it.
        assert_eq!(
            jwm.features.system_ui.notification_strip_visible_row(),
            Some(1)
        );

        // text_x 0 is the strip's left edge — its gutter, never a chip,
        // whatever the configured font measured — so the press fires nothing:
        // not the action the keyboard cursor sits on, not a dismissal.
        backend.system_ui_hit = SystemUiHitTarget::Item(1, 0.0);
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            1,
            0,
        );
        assert!(
            jwm.features.notifications.get(id).is_some(),
            "a press off the chips must not invoke the action under the cursor"
        );
        assert_eq!(
            jwm.features.system_ui.selected_notification(),
            Some((id, Some("default".to_string()))),
            "the row and its action cursor are untouched"
        );

        // Hovering the gutter likewise moves nothing: the cursor stays on
        // `default` and the strip keeps the compositor's hover cue off.
        <Jwm as WMController>::on_motion_notify(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            100.0,
            100.0,
            0,
        );
        assert_eq!(backend.system_ui_hover_updates.last(), Some(&None));
        assert_eq!(
            jwm.features.system_ui.selected_notification(),
            Some((id, Some("default".to_string())))
        );
    }

    #[test]
    fn an_armed_slider_drag_tracks_motion_and_disarms_on_release() {
        use crate::jwm::features::{ControlCenterInputs, ControlKind, SystemUiState};

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        // No volume row on purpose: the drag then computes nothing and the
        // test never reaches for the machine's real audio tools.
        jwm.features.system_ui = SystemUiState::control_center(&ControlCenterInputs::default());

        jwm.control_slider_drag = Some(crate::jwm::input_handler::ControlSliderDrag {
            kind: ControlKind::Volume,
            last_percent: 45,
            text_origin_x: 0.0,
        });
        backend.system_ui_hit = SystemUiHitTarget::Item(0, 190.0);
        <Jwm as WMController>::on_motion_notify(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            190.0,
            100.0,
            0,
        );
        assert!(
            jwm.control_slider_drag.is_some(),
            "motion keeps the drag armed until the release"
        );
        assert!(
            backend.system_ui_hover_updates.is_empty(),
            "a drag does not hover the rows it crosses"
        );

        <Jwm as WMController>::on_button_release(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            1,
            0,
        );
        assert!(jwm.control_slider_drag.is_none());
    }

    fn capture_press(jwm: &mut Jwm, backend: &mut RenderSpyBackend, x: f64, y: f64) {
        capture_press_at(jwm, backend, x, y, 1000);
    }

    fn capture_press_at(jwm: &mut Jwm, backend: &mut RenderSpyBackend, x: f64, y: f64, time: u32) {
        jwm.handle_event(
            backend,
            BackendEvent::ButtonPress {
                target: HitTarget::Background { output: None },
                state: 0,
                detail: 1,
                time,
                root_x: x,
                root_y: y,
            },
        )
        .unwrap();
    }

    fn capture_release(jwm: &mut Jwm, backend: &mut RenderSpyBackend, x: f64, y: f64) {
        capture_release_at(jwm, backend, x, y, 1100);
    }

    fn capture_release_at(
        jwm: &mut Jwm,
        backend: &mut RenderSpyBackend,
        x: f64,
        y: f64,
        time: u32,
    ) {
        jwm.handle_event(
            backend,
            BackendEvent::ButtonRelease {
                target: HitTarget::Background { output: None },
                detail: 1,
                time,
                root_x: x,
                root_y: y,
            },
        )
        .unwrap();
    }

    #[test]
    fn ordinary_client_press_replays_once_without_a_second_thaw() {
        use crate::backend::api::AllowMode;
        let (mut jwm, _monitor, first, _second) = jwm_with_tab_group();
        let mut backend = RenderSpyBackend::new();
        let window = jwm.state.clients[first].win;
        jwm.handle_event(
            &mut backend,
            BackendEvent::ButtonPress {
                target: HitTarget::Surface(window),
                state: 0,
                detail: 1,
                time: 1234,
                root_x: 120.0,
                root_y: 130.0,
            },
        )
        .unwrap();
        assert_eq!(
            *backend
                .input_ops
                .allowed_events
                .lock()
                .expect("allow-events log"),
            vec![(AllowMode::ReplayPointer, 1234)]
        );
    }

    #[test]
    fn consumed_pointer_presses_release_the_focus_grab() {
        use crate::backend::api::AllowMode;
        for mode in ["annotation", "screenshot", "ordinary-background"] {
            let mut jwm = empty_jwm();
            let mut backend = RenderSpyBackend::new();
            match mode {
                "annotation" => jwm.features.annotation_active = true,
                "screenshot" => jwm.features.screenshot.start(),
                _ => {}
            }
            capture_press(&mut jwm, &mut backend, 120.0, 130.0);
            assert_eq!(
                *backend
                    .input_ops
                    .allowed_events
                    .lock()
                    .expect("allow-events log"),
                vec![(AllowMode::AsyncPointer, 1000)],
                "{mode} must thaw the pointer without replaying its press"
            );
            capture_release(&mut jwm, &mut backend, 120.0, 130.0);
            assert!(!jwm.features.annotation_drawing);
        }
    }

    #[test]
    fn locked_monitor_consumption_releases_without_replaying_pointer() {
        use crate::backend::api::AllowMode;
        let (mut jwm, _left, _right) = jwm_with_two_monitors();
        let mut backend = RenderSpyBackend::new();
        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(jwm.point_is_locked(10.0, 10.0));
        capture_press(&mut jwm, &mut backend, 10.0, 10.0);
        assert_eq!(
            *backend
                .input_ops
                .allowed_events
                .lock()
                .expect("allow-events log"),
            vec![(AllowMode::AsyncPointer, 1000)]
        );
    }

    #[test]
    fn screenshot_default_selection_double_click_confirms_after_second_release() {
        use crate::core::types::Rect;
        use crate::jwm::features::screenshot::ScreenshotTool;
        for point in [
            (180.0, 180.0),
            (100.0, 100.0),
            (299.0, 249.0),
            (320.0, 180.0),
        ] {
            let mut jwm = empty_jwm();
            let mut backend = RenderSpyBackend::new();
            jwm.features.screenshot.start();
            capture_press_at(&mut jwm, &mut backend, 100.0, 100.0, 1000);
            capture_release_at(&mut jwm, &mut backend, 300.0, 250.0, 1100);
            assert_eq!(jwm.features.screenshot.tool, ScreenshotTool::Select);
            assert_eq!(
                jwm.features.screenshot.get_selection_rect(),
                Some(Rect::new(100, 100, 200, 150))
            );
            // Ignore toolbar hit-testing here: the dedicated toolbar tests
            // retain its precedence. No output path means inert cleanup only.
            jwm.features.screenshot.toolbar = None;
            capture_press_at(&mut jwm, &mut backend, point.0, point.1, 1200);
            capture_release_at(&mut jwm, &mut backend, point.0, point.1, 1250);
            assert!(
                jwm.features.screenshot.active,
                "the selection drag is not a click"
            );
            assert!(jwm.features.screenshot.annotations.is_empty());
            capture_press_at(&mut jwm, &mut backend, point.0, point.1, 1300);
            assert!(
                jwm.features.screenshot.active,
                "second press may still become a drag"
            );
            capture_release_at(&mut jwm, &mut backend, point.0, point.1, 1350);
            assert!(!jwm.features.screenshot.active);
            assert!(!jwm.features.screenshot.dragging);
            assert!(!jwm.features.screenshot.drawing_annotation);
            assert!(jwm.features.screenshot.toolbar.is_none());
            assert!(!jwm.features.capture.take_swallowed_button_release());
            assert_eq!(
                backend
                    .input_ops
                    .pointer_ungrabs
                    .load(AtomicOrdering::Relaxed),
                1
            );
            assert_eq!(
                backend
                    .key_ops
                    .keyboard_ungrabs
                    .load(AtomicOrdering::Relaxed),
                1
            );
            assert_eq!(backend.snap_previews.last(), Some(&None));
            assert_eq!(backend.capture_hint_updates.last(), Some(&None));
        }
    }

    #[test]
    fn ordinary_motion_preserves_cursor_only_scheduling_but_interactions_repaint() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let motion = |x| BackendEvent::MotionNotify {
            target: HitTarget::Background { output: None },
            root_x: x,
            root_y: 120.0,
            time: 12,
        };
        jwm.handle_event(&mut backend, motion(100.0)).unwrap();
        assert_eq!((backend.motion_requests, backend.scene_requests), (1, 0));
        jwm.features.screenshot.start();
        jwm.handle_event(&mut backend, motion(110.0)).unwrap();
        assert_eq!((backend.motion_requests, backend.scene_requests), (1, 1));
        jwm.handle_event(
            &mut backend,
            BackendEvent::PointerEventsDrained { token: 1 },
        )
        .unwrap();
        assert_eq!((backend.motion_requests, backend.scene_requests), (1, 2));
    }

    #[test]
    fn screenshot_crop_uses_the_left_release_even_without_motion() {
        use crate::core::types::Rect;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.s_w = 1200;
        jwm.s_h = 900;
        jwm.features.screenshot.start();
        jwm.features
            .screenshot
            .select_rect(Rect::new(100, 100, 200, 150));
        capture_press_at(&mut jwm, &mut backend, 180.0, 170.0, 1100);
        // Releasing a wheel does not finish a held left button.
        jwm.handle_event(
            &mut backend,
            BackendEvent::ButtonRelease {
                target: HitTarget::Background { output: None },
                detail: 4,
                time: 1110,
                root_x: 230.,
                root_y: 250.,
            },
        )
        .unwrap();
        assert!(jwm.features.screenshot.dragging_crop().is_some());
        capture_release_at(&mut jwm, &mut backend, 210.0, 210.0, 1200);
        assert!(jwm.features.screenshot.dragging_crop().is_none());
        assert_eq!(
            jwm.features.screenshot.get_selection_rect(),
            Some(Rect::new(130, 140, 200, 150))
        );
        capture_press_at(&mut jwm, &mut backend, 335.0, 211.0, 1300);
        capture_release_at(&mut jwm, &mut backend, 339.0, 223.0, 1320);
        assert_eq!(
            jwm.features.screenshot.get_selection_rect(),
            Some(Rect::new(130, 140, 204, 150))
        );
        assert!(jwm.features.screenshot.annotations.is_empty());
        assert!(jwm.features.screenshot.toolbar.is_some());
        assert!(!jwm.features.capture.take_swallowed_button_release());
    }

    #[test]
    fn screenshot_neutral_drag_or_edge_crossing_does_not_confirm() {
        use crate::core::types::Rect;
        for endpoint in [(189.0, 180.0), (180.0, 189.0), (99.0, 180.0)] {
            let mut jwm = empty_jwm();
            let mut backend = RenderSpyBackend::new();
            jwm.s_w = 1200;
            jwm.s_h = 900;
            jwm.features.screenshot.start();
            jwm.features
                .screenshot
                .select_rect(Rect::new(100, 100, 200, 150));
            let anchor = if endpoint.0 == 99.0 {
                (101.0, 180.0)
            } else {
                (180.0, 180.0)
            };
            capture_press_at(&mut jwm, &mut backend, anchor.0, anchor.1, 1000);
            capture_release_at(&mut jwm, &mut backend, anchor.0, anchor.1, 1050);
            capture_press_at(&mut jwm, &mut backend, anchor.0, anchor.1, 1100);
            jwm.handle_event(
                &mut backend,
                BackendEvent::MotionNotify {
                    target: HitTarget::Background { output: None },
                    root_x: endpoint.0,
                    root_y: endpoint.1,
                    time: 1120,
                },
            )
            .unwrap();
            // Returning to the anchor cannot turn a drag back into a click.
            capture_release_at(&mut jwm, &mut backend, anchor.0, anchor.1, 1150);
            assert!(jwm.features.screenshot.active);
            assert!(jwm.features.screenshot.annotations.is_empty());
            capture_press_at(&mut jwm, &mut backend, anchor.0, anchor.1, 1200);
            capture_release_at(&mut jwm, &mut backend, anchor.0, anchor.1, 1250);
            assert!(jwm.features.screenshot.active);
        }
    }

    #[test]
    fn screenshot_explicit_pencil_clicks_remain_annotations_not_confirmation() {
        use crate::core::types::Rect;
        use crate::jwm::features::screenshot::ScreenshotTool;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.screenshot.start();
        jwm.features
            .screenshot
            .select_rect(Rect::new(100, 100, 200, 150));
        jwm.features.screenshot.set_tool(ScreenshotTool::Pencil);
        for click in 0..2 {
            capture_press_at(&mut jwm, &mut backend, 180.0, 180.0, 1000 + click * 100);
            capture_release_at(&mut jwm, &mut backend, 183.0, 183.0, 1050 + click * 100);
        }
        assert!(jwm.features.screenshot.active);
        assert_eq!(jwm.features.screenshot.annotations.len(), 2);
    }

    #[test]
    fn x11_capture_button_mappers_preserve_shared_gesture_inputs() {
        // Source contract only: no X server or native event loop is started.
        let xcb = include_str!("../backend/xcb/backend.rs");
        let x11rb = include_str!("../backend/x11rb/backend.rs");
        let xcb_release_mapper = xcb
            .split_once("xcb::Event::X(x::Event::ButtonRelease(ev))")
            .unwrap()
            .1
            .split_once("xcb::Event::X(x::Event::MotionNotify(ev))")
            .unwrap()
            .0
            .split_whitespace()
            .collect::<String>();
        assert!(
            xcb_release_mapper.contains(
                "Some(pointer_release_event(self.hit_target(ev.event(),ev.child()),&ev,))"
            )
        );
        // XCB shares its release payload conversion with the real native
        // event-source test. Keep field coverage on that helper as well as
        // verifying that the mapper supplies its event-derived hit target.
        for (source, start, end, event, target, detail, time, x, y) in [
            (
                xcb,
                "xcb::Event::X(x::Event::ButtonPress(ev))",
                "xcb::Event::X(x::Event::ButtonRelease(ev))",
                "BackendEvent::ButtonPress",
                "target: self.hit_target(ev.event(), ev.child())",
                "detail: ev.detail()",
                "time: ev.time()",
                "root_x: ev.root_x() as f64",
                "root_y: ev.root_y() as f64",
            ),
            (
                xcb,
                "fn pointer_release_event(",
                "\n}\n",
                "BackendEvent::ButtonRelease",
                "        target,",
                "detail: event.detail()",
                "time: event.time()",
                "root_x: f64::from(event.root_x())",
                "root_y: f64::from(event.root_y())",
            ),
            (
                x11rb,
                "XEvent::ButtonPress(e) =>",
                "XEvent::MotionNotify(e) =>",
                "BackendEvent::ButtonPress",
                "target: self.hit_target_from_pointer_event(e.event, e.child)",
                "detail: e.detail",
                "time: e.time",
                "root_x: e.root_x as f64",
                "root_y: e.root_y as f64",
            ),
            (
                x11rb,
                "XEvent::ButtonRelease(e) =>",
                "XEvent::RandrScreenChangeNotify",
                "BackendEvent::ButtonRelease",
                "target: self.hit_target_from_pointer_event(e.event, e.child)",
                "detail: e.detail",
                "time: e.time",
                "root_x: e.root_x as f64",
                "root_y: e.root_y as f64",
            ),
        ] {
            let body = source
                .split_once(start)
                .unwrap()
                .1
                .split_once(end)
                .unwrap()
                .0;
            assert!(body.contains(event), "{start}");
            assert!(body.contains(target), "{start}");
            assert!(body.contains(detail), "{start}");
            assert!(body.contains(time), "{start}");
            assert!(body.contains(x), "{start}");
            assert!(body.contains(y), "{start}");
        }
    }

    #[test]
    fn screenshot_annotation_click_does_not_arm_veil_confirmation() {
        use crate::core::types::Rect;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.screenshot.start();
        jwm.features
            .screenshot
            .select_rect(Rect::new(100, 100, 200, 150));
        jwm.features
            .screenshot
            .set_tool(crate::jwm::features::screenshot::ScreenshotTool::Pencil);

        // A dot drawn just inside the crop and a nearby single veil click
        // are different actions, not a double-click to finish the capture.
        capture_press(&mut jwm, &mut backend, 102.0, 180.0);
        capture_release(&mut jwm, &mut backend, 102.0, 180.0);
        capture_press(&mut jwm, &mut backend, 98.0, 180.0);
        capture_release(&mut jwm, &mut backend, 98.0, 180.0);
        assert!(jwm.features.screenshot.active);
        assert!(jwm.features.screenshot.committed);

        // A second consecutive veil click still confirms as advertised.
        capture_press(&mut jwm, &mut backend, 98.0, 180.0);
        capture_release(&mut jwm, &mut backend, 98.0, 180.0);
        assert!(!jwm.features.screenshot.active);
    }

    #[test]
    fn screenshot_veil_confirmation_resets_after_other_actions() {
        use crate::core::types::Rect;
        for action in ["annotation", "wheel", "source", "toolbar", "key"] {
            let mut jwm = empty_jwm();
            let mut backend = RenderSpyBackend::new();
            jwm.features.screenshot.start();
            jwm.features
                .screenshot
                .select_rect(Rect::new(100, 100, 200, 150));
            jwm.features
                .screenshot
                .set_tool(crate::jwm::features::screenshot::ScreenshotTool::Pencil);
            capture_press_at(&mut jwm, &mut backend, 98.0, 180.0, 1000);
            capture_release_at(&mut jwm, &mut backend, 98.0, 180.0, 1050);

            match action {
                "key" => {
                    jwm.handle_event(
                        &mut backend,
                        BackendEvent::KeyPress {
                            keycode: b'p',
                            state: 0,
                            time: 1150,
                            repeat: false,
                        },
                    )
                    .unwrap();
                }
                "annotation" => {
                    capture_press_at(&mut jwm, &mut backend, 102.0, 180.0, 1100);
                    capture_release_at(&mut jwm, &mut backend, 102.0, 180.0, 1150);
                }
                "wheel" => {
                    <Jwm as WMController>::on_button_press(
                        &mut jwm,
                        &mut backend,
                        HitTarget::Background { output: None },
                        0,
                        4,
                        1100,
                    );
                    capture_release_at(&mut jwm, &mut backend, 98.0, 180.0, 1150);
                }
                "source" => {
                    jwm.set_screenshot_capture_target(&mut backend, CaptureTarget::Region);
                    jwm.features
                        .screenshot
                        .select_rect(Rect::new(100, 100, 200, 150));
                }
                "toolbar" => {
                    use crate::backend::compositor_common::screenshot_toolbar::ScreenshotToolbar;
                    jwm.features.screenshot.toolbar = Some(ScreenshotToolbar {
                        crop: None,
                        bar: [90.0, 170.0, 20.0, 20.0],
                        button_size: 16.0,
                        buttons: Vec::new(),
                        hover_ease: Default::default(),
                    });
                    capture_press_at(&mut jwm, &mut backend, 98.0, 180.0, 1100);
                    capture_release_at(&mut jwm, &mut backend, 98.0, 180.0, 1150);
                    jwm.features.screenshot.toolbar = None;
                }
                _ => unreachable!(),
            }

            capture_press_at(&mut jwm, &mut backend, 98.0, 180.0, 1200);
            capture_release_at(&mut jwm, &mut backend, 98.0, 180.0, 1250);
            assert!(jwm.features.screenshot.active, "after {action}");
            capture_press_at(&mut jwm, &mut backend, 98.0, 180.0, 1300);
            capture_release_at(&mut jwm, &mut backend, 98.0, 180.0, 1350);
            assert!(!jwm.features.screenshot.active, "after {action}");
        }
    }

    #[test]
    fn recording_source_change_starts_a_new_confirmation_gesture() {
        use crate::core::types::Rect;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.s_w = 1920;
        jwm.s_h = 1080;
        jwm.features.recording.active = true;
        jwm.features
            .recording
            .set_region(Rect::new(100, 100, 200, 150));
        assert!(jwm.features.recording.begin_region_adjustment());
        capture_press(&mut jwm, &mut backend, 180.0, 160.0);
        capture_release(&mut jwm, &mut backend, 180.0, 160.0);

        jwm.set_recording_capture_target(&mut backend, CaptureTarget::Desktop);
        capture_press(&mut jwm, &mut backend, 180.0, 160.0);
        capture_release(&mut jwm, &mut backend, 180.0, 160.0);
        assert!(jwm.features.recording.selecting_region);
        assert!(jwm.features.recording.adjusting_region);

        capture_press(&mut jwm, &mut backend, 180.0, 160.0);
        assert!(!jwm.features.recording.selecting_region);
        assert!(jwm.features.recording.active);
    }

    #[test]
    fn capture_screenshot_uses_button_endpoints_in_every_drag_direction() {
        use crate::core::types::Rect;
        // No motion is delivered: button events alone must retain the actual
        // anchor and endpoint. Reuse the session after cancellation each time.
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        for (start, end) in [
            ((100.0, 100.0), (300.0, 250.0)),
            ((300.0, 250.0), (100.0, 100.0)),
            ((300.0, 100.0), (100.0, 250.0)),
            ((100.0, 250.0), (300.0, 100.0)),
        ] {
            jwm.features.screenshot.start();
            jwm.last_mouse_root = (900.0, 800.0);
            capture_press(&mut jwm, &mut backend, start.0, start.1);
            capture_release(&mut jwm, &mut backend, end.0, end.1);
            assert!(jwm.features.screenshot.committed);
            assert_eq!(
                jwm.features.screenshot.get_selection_rect(),
                Some(Rect::new(100, 100, 200, 150))
            );
            assert_eq!(
                backend.snap_previews.last().copied().flatten(),
                Some((100.0, 100.0, 200.0, 150.0))
            );
            jwm.cancel_screenshot_select(&mut backend);
            assert!(!jwm.features.screenshot.active);
            assert!(!jwm.features.screenshot.dragging);
        }
    }

    #[test]
    fn capture_screenshot_preserves_signed_fractional_root_coordinates() {
        use crate::core::types::Rect;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.screenshot.start();
        capture_press(&mut jwm, &mut backend, -250.75, 20.25);
        capture_release(&mut jwm, &mut backend, -100.25, 100.75);
        assert_eq!(
            jwm.features.screenshot.get_selection_rect(),
            Some(Rect::new(-251, 20, 151, 81))
        );
    }

    #[test]
    fn capture_annotation_uses_release_endpoint_after_missing_or_stale_motion() {
        use crate::core::types::Rect;
        use crate::jwm::features::screenshot::{ScreenshotAnnotation, ScreenshotTool};

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        for tool in [
            ScreenshotTool::Line,
            ScreenshotTool::Pencil,
            ScreenshotTool::Rectangle,
        ] {
            for deliver_motion in [false, true] {
                jwm.features.screenshot.start();
                jwm.features
                    .screenshot
                    .select_rect(Rect::new(100, 100, 400, 300));
                jwm.features.screenshot.set_tool(tool);
                capture_press(&mut jwm, &mut backend, 150.25, 170.5);
                if deliver_motion {
                    jwm.handle_event(
                        &mut backend,
                        BackendEvent::MotionNotify {
                            target: HitTarget::Background { output: None },
                            root_x: 200.0,
                            root_y: 210.0,
                            time: 1050,
                        },
                    )
                    .unwrap();
                }
                capture_release(&mut jwm, &mut backend, 250.5, 260.25);

                assert!(!jwm.features.screenshot.drawing_annotation);
                assert_eq!(jwm.features.screenshot.annotations.len(), 1, "{tool:?}");
                match &jwm.features.screenshot.annotations[0] {
                    ScreenshotAnnotation::Line { from, to, .. }
                    | ScreenshotAnnotation::Rectangle { from, to, .. } => {
                        assert_eq!(*from, (150.25, 170.5));
                        assert_eq!(*to, (250.5, 260.25));
                    }
                    ScreenshotAnnotation::Freehand { points, .. } => {
                        let expected = if deliver_motion {
                            vec![(150.25, 170.5), (200.0, 210.0), (250.5, 260.25)]
                        } else {
                            vec![(150.25, 170.5), (250.5, 260.25)]
                        };
                        assert_eq!(*points, expected);
                    }
                    other => panic!("unexpected {tool:?} annotation: {other:?}"),
                }

                // Each case reopens a cancelled editor, so stale points or a
                // drawing flag must not carry over into the next gesture.
                jwm.cancel_screenshot_select(&mut backend);
                assert!(!jwm.features.screenshot.active);
                assert!(jwm.features.screenshot.annotations.is_empty());
            }
        }
    }

    #[test]
    fn capture_annotation_release_does_not_duplicate_points_or_revive_cancellation() {
        use crate::core::types::Rect;
        use crate::jwm::features::screenshot::{ScreenshotAnnotation, ScreenshotTool};

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        for cancel_before_release in [false, true] {
            jwm.features.screenshot.start();
            jwm.features
                .screenshot
                .select_rect(Rect::new(100, 100, 400, 300));
            jwm.features.screenshot.set_tool(ScreenshotTool::Pencil);
            capture_press(&mut jwm, &mut backend, 150.0, 170.0);
            jwm.handle_event(
                &mut backend,
                BackendEvent::MotionNotify {
                    target: HitTarget::Background { output: None },
                    root_x: 250.0,
                    root_y: 260.0,
                    time: 1050,
                },
            )
            .unwrap();
            if cancel_before_release {
                jwm.cancel_screenshot_select(&mut backend);
            }
            capture_release(&mut jwm, &mut backend, 250.0, 260.0);
            if cancel_before_release {
                assert!(!jwm.features.screenshot.active);
                assert!(jwm.features.screenshot.annotations.is_empty());
                assert!(!jwm.features.screenshot.drawing_annotation);
            } else {
                let ScreenshotAnnotation::Freehand { points, .. } =
                    &jwm.features.screenshot.annotations[0]
                else {
                    panic!("expected freehand annotation");
                };
                assert_eq!(*points, [(150.0, 170.0), (250.0, 260.0)]);
                jwm.cancel_screenshot_select(&mut backend);
            }
        }

        // Preserve the existing no-stroke behavior of an unmoved pencil
        // click, including when this is the first gesture after reopening.
        jwm.features.screenshot.start();
        jwm.features
            .screenshot
            .select_rect(Rect::new(100, 100, 400, 300));
        jwm.features.screenshot.set_tool(ScreenshotTool::Pencil);
        capture_press(&mut jwm, &mut backend, 150.0, 170.0);
        capture_release(&mut jwm, &mut backend, 150.0, 170.0);
        assert!(jwm.features.screenshot.annotations.is_empty());
        assert!(!jwm.features.screenshot.drawing_annotation);
    }

    fn recording_adjustment_fixture() -> (Jwm, RenderSpyBackend) {
        let mut jwm = empty_jwm();
        let backend = RenderSpyBackend::new();
        jwm.s_w = 1920;
        jwm.s_h = 1080;
        jwm.features.recording.start("unused.mp4".into());
        jwm.features
            .recording
            .set_region(crate::core::types::Rect::new(100, 100, 200, 150));
        assert!(jwm.features.recording.begin_region_adjustment());
        (jwm, backend)
    }

    fn recording_motion(jwm: &mut Jwm, backend: &mut RenderSpyBackend, x: f64, y: f64) {
        jwm.handle_event(
            backend,
            BackendEvent::MotionNotify {
                target: HitTarget::Background { output: None },
                root_x: x,
                root_y: y,
                time: 1050,
            },
        )
        .unwrap();
    }

    fn submit_recording_crop(jwm: &mut Jwm, backend: &mut RenderSpyBackend) {
        let response = jwm.handle_ipc_command(
            backend,
            "set_recording_region",
            &serde_json::json!({"x": 400, "y": 300, "width": 320, "height": 240}),
        );
        assert!(response.success, "{:?}", response.error);
    }

    #[test]
    fn ipc_recording_crop_becomes_the_next_gestures_rollback_source() {
        use crate::core::types::Rect;
        let (mut jwm, mut backend) = recording_adjustment_fixture();
        submit_recording_crop(&mut jwm, &mut backend);
        assert_eq!(backend.recording_region_updates, vec![(400, 300, 320, 240)]);
        assert_eq!(
            backend.recording_overlay_updates.last(),
            Some(&Some((400, 300, 320, 240)))
        );
        capture_press(&mut jwm, &mut backend, 900.0, 700.0);
        recording_motion(&mut jwm, &mut backend, 905.0, 705.0);
        assert_eq!(backend.recording_region_updates.len(), 1);
        capture_release(&mut jwm, &mut backend, 905.0, 705.0);
        assert_eq!(
            jwm.features.recording.region,
            Some(Rect::new(400, 300, 320, 240))
        );
        assert_eq!(
            backend.recording_region_updates.last(),
            Some(&(400, 300, 320, 240))
        );
        assert_eq!(
            backend.recording_overlay_updates.last(),
            Some(&Some((400, 300, 320, 240)))
        );
        // Cancelling the whole adjustment still restores its original A.
        jwm.cancel_recording_region_interaction(&mut backend);
        assert_eq!(
            jwm.features.recording.region,
            Some(Rect::new(100, 100, 200, 150))
        );
        assert_eq!(
            backend.recording_region_updates.last(),
            Some(&(100, 100, 200, 150))
        );
        assert!(jwm.features.recording.active);
    }

    #[test]
    fn ipc_recording_crop_retires_old_new_move_and_resize_gestures() {
        use crate::core::types::Rect;
        for (x, y) in [(900.0, 700.0), (180.0, 160.0), (100.0, 100.0)] {
            let (mut jwm, mut backend) = recording_adjustment_fixture();
            capture_press(&mut jwm, &mut backend, x, y);
            assert!(jwm.features.recording.is_region_dragging());
            submit_recording_crop(&mut jwm, &mut backend);
            assert!(!jwm.features.recording.is_region_dragging());
            recording_motion(&mut jwm, &mut backend, x + 30.0, y + 30.0);
            capture_release(&mut jwm, &mut backend, x + 30.0, y + 30.0);
            assert_eq!(
                jwm.features.recording.region,
                Some(Rect::new(400, 300, 320, 240))
            );
            assert!(
                backend
                    .recording_region_updates
                    .iter()
                    .all(|r| *r == (400, 300, 320, 240))
            );
            // A fresh press can immediately start a normal move of B.
            capture_press(&mut jwm, &mut backend, 550.0, 400.0);
            assert!(jwm.features.recording.is_region_dragging());
            capture_release(&mut jwm, &mut backend, 570.0, 430.0);
            assert_eq!(
                jwm.features.recording.region,
                Some(Rect::new(420, 330, 320, 240))
            );
            assert_eq!(
                backend.recording_region_updates.last(),
                Some(&(420, 330, 320, 240))
            );
        }
    }

    #[test]
    fn rejected_ipc_recording_crops_leave_the_current_gesture_untouched() {
        for (args, screen_width) in [
            (
                serde_json::json!({"x": 400, "y": 300, "width": -1, "height": 240}),
                1920,
            ),
            (
                serde_json::json!({"x": 400, "y": 300, "width": "320", "height": 240}),
                1920,
            ),
            (
                serde_json::json!({"x": 400, "y": 300, "width": 2147483648u64, "height": 240}),
                1920,
            ),
            (
                serde_json::json!({"x": 400, "y": 300, "width": 320, "height": 240}),
                8,
            ),
        ] {
            let (mut jwm, mut backend) = recording_adjustment_fixture();
            capture_press(&mut jwm, &mut backend, 180.0, 160.0);
            jwm.s_w = screen_width;
            let before = format!("{:?}", jwm.features.recording);
            backend.recording_region_updates.clear();
            backend.recording_overlay_updates.clear();
            backend.capture_hint_updates.clear();
            let response = jwm.handle_ipc_command(&mut backend, "set_recording_region", &args);
            assert!(!response.success);
            assert_eq!(format!("{:?}", jwm.features.recording), before);
            assert!(jwm.features.recording.is_region_dragging());
            assert!(backend.recording_region_updates.is_empty());
            assert!(backend.recording_overlay_updates.is_empty());
            assert!(backend.capture_hint_updates.is_empty());
        }
    }

    #[test]
    fn small_valid_ipc_crops_keep_the_existing_minimum_normalization() {
        use crate::core::types::Rect;
        let (mut jwm, mut backend) = recording_adjustment_fixture();
        capture_press(&mut jwm, &mut backend, 180.0, 160.0);
        let response = jwm.handle_ipc_command(
            &mut backend,
            "set_recording_region",
            &serde_json::json!({"x": 400, "y": 300, "width": 0, "height": 1}),
        );
        assert!(response.success);
        assert_eq!(
            jwm.features.recording.region,
            Some(Rect::new(400, 300, 16, 16))
        );
        assert!(!jwm.features.recording.is_region_dragging());
        assert_eq!(
            backend.recording_region_updates.last(),
            Some(&(400, 300, 16, 16))
        );
        capture_press(&mut jwm, &mut backend, 900.0, 700.0);
        capture_release(&mut jwm, &mut backend, 902.0, 702.0);
        assert_eq!(
            jwm.features.recording.region,
            Some(Rect::new(400, 300, 16, 16))
        );
    }

    #[test]
    fn ipc_crop_outside_recording_adjustment_preserves_the_screenshot_surface() {
        use crate::core::types::Rect;
        let (mut jwm, mut backend) = recording_adjustment_fixture();
        jwm.features.recording.finish_region_selection();
        jwm.features.screenshot.start();
        jwm.features
            .screenshot
            .select_rect(Rect::new(20, 30, 300, 200));
        let selection = jwm.features.screenshot.get_selection_rect();
        let path = jwm.features.recording.output_path.clone();
        submit_recording_crop(&mut jwm, &mut backend);
        assert!(jwm.features.screenshot.active);
        assert_eq!(jwm.features.screenshot.get_selection_rect(), selection);
        assert!(backend.recording_overlay_updates.is_empty());
        assert!(backend.capture_hint_updates.is_empty());
        assert!(backend.snap_previews.is_empty());
        assert_eq!(
            backend
                .input_ops
                .pointer_grabs
                .load(AtomicOrdering::Relaxed),
            0
        );
        assert_eq!(
            backend
                .input_ops
                .pointer_ungrabs
                .load(AtomicOrdering::Relaxed),
            0
        );
        assert_eq!(
            backend.key_ops.keyboard_grabs.load(AtomicOrdering::Relaxed),
            0
        );
        assert_eq!(
            backend
                .key_ops
                .keyboard_ungrabs
                .load(AtomicOrdering::Relaxed),
            0
        );
        assert!(jwm.features.recording.active);
        assert!(!jwm.features.recording.selecting_region);
        assert_eq!(jwm.features.recording.output_path, path);
        assert_eq!(backend.recording_region_updates, vec![(400, 300, 320, 240)]);
    }

    #[test]
    fn recording_adjustment_never_publishes_tiny_candidates_and_restores_gesture_source() {
        use crate::core::types::Rect;
        let (mut jwm, mut backend) = recording_adjustment_fixture();
        // Accept a move before drawing a replacement; rejection must restore
        // this position, not the whole adjustment's original position.
        capture_press(&mut jwm, &mut backend, 180.0, 160.0);
        capture_release(&mut jwm, &mut backend, 230.0, 210.0);
        let previous = Rect::new(150, 150, 200, 150);
        assert_eq!(backend.recording_region_updates, vec![(150, 150, 200, 150)]);
        backend.recording_region_updates.clear();
        capture_press(&mut jwm, &mut backend, 600.0, 500.0);
        recording_motion(&mut jwm, &mut backend, 605.0, 505.0);
        assert!(backend.recording_region_updates.is_empty());
        assert_eq!(
            jwm.features.recording.region,
            Some(Rect::new(600, 500, 5, 5))
        );
        recording_motion(&mut jwm, &mut backend, 650.0, 540.0);
        assert_eq!(backend.recording_region_updates, vec![(600, 500, 50, 40)]);
        recording_motion(&mut jwm, &mut backend, 605.0, 505.0);
        assert_eq!(backend.recording_region_updates.len(), 1);
        capture_release(&mut jwm, &mut backend, 605.0, 505.0);
        assert_eq!(jwm.features.recording.region, Some(previous));
        assert_eq!(
            backend.recording_region_updates,
            vec![(600, 500, 50, 40), (150, 150, 200, 150)]
        );
        assert!(jwm.features.recording.active);
        assert!(jwm.features.recording.selecting_region);
        jwm.cancel_recording_region_interaction(&mut backend);
        assert_eq!(
            backend.recording_region_updates.last(),
            Some(&(100, 100, 200, 150))
        );
        assert!(jwm.features.recording.active);
    }

    #[test]
    fn recording_adjustment_window_round_trip_restores_latest_applied_source() {
        use crate::core::types::Rect;
        use crate::jwm::features::capture::CaptureTarget;
        let (mut jwm, mut backend) = recording_adjustment_fixture();
        capture_press(&mut jwm, &mut backend, 600.0, 500.0);
        capture_release(&mut jwm, &mut backend, 650.0, 540.0);
        jwm.set_recording_capture_target(&mut backend, CaptureTarget::Window);
        assert!(jwm.features.recording.region.is_none());
        jwm.set_recording_capture_target(&mut backend, CaptureTarget::Region);
        assert_eq!(
            jwm.features.recording.region,
            Some(Rect::new(600, 500, 50, 40))
        );
        assert_eq!(
            backend.recording_region_updates.last(),
            Some(&(600, 500, 50, 40))
        );
        // Switching target while a valid-then-tiny replacement is still held
        // settles that gesture before Window hides the candidate.
        capture_press(&mut jwm, &mut backend, 800.0, 700.0);
        recording_motion(&mut jwm, &mut backend, 850.0, 740.0);
        recording_motion(&mut jwm, &mut backend, 805.0, 705.0);
        jwm.set_recording_capture_target(&mut backend, CaptureTarget::Window);
        assert_eq!(
            backend.recording_region_updates.last(),
            Some(&(600, 500, 50, 40))
        );
        jwm.set_recording_capture_target(&mut backend, CaptureTarget::Region);
        assert_eq!(
            jwm.features.recording.region,
            Some(Rect::new(600, 500, 50, 40))
        );
    }

    #[test]
    fn recording_adjustment_confirm_resolves_tiny_inflight_replacement() {
        use crate::core::types::Rect;
        let (mut jwm, mut backend) = recording_adjustment_fixture();
        capture_press(&mut jwm, &mut backend, 600.0, 500.0);
        recording_motion(&mut jwm, &mut backend, 650.0, 540.0);
        recording_motion(&mut jwm, &mut backend, 605.0, 505.0);
        jwm.finish_recording_region_interaction(&mut backend)
            .unwrap();
        assert_eq!(
            jwm.features.recording.region,
            Some(Rect::new(100, 100, 200, 150))
        );
        assert_eq!(
            backend.recording_region_updates,
            vec![(600, 500, 50, 40), (100, 100, 200, 150)]
        );
        assert!(jwm.features.recording.active);
        assert!(!jwm.features.recording.selecting_region);
    }

    #[test]
    fn recording_adjustment_source_keeps_move_resize_and_minimum_size_rules() {
        let (mut jwm, mut backend) = recording_adjustment_fixture();
        capture_press(&mut jwm, &mut backend, 180.0, 160.0);
        recording_motion(&mut jwm, &mut backend, 230.0, 210.0);
        capture_release(&mut jwm, &mut backend, 230.0, 210.0);
        capture_press(&mut jwm, &mut backend, 350.0, 300.0);
        recording_motion(&mut jwm, &mut backend, 400.0, 350.0);
        capture_release(&mut jwm, &mut backend, 400.0, 350.0);
        assert_eq!(
            backend.recording_region_updates,
            vec![
                (150, 150, 200, 150),
                (150, 150, 200, 150),
                (150, 150, 250, 200),
                (150, 150, 250, 200),
            ]
        );
        backend.recording_region_updates.clear();
        capture_press(&mut jwm, &mut backend, 600.0, 500.0);
        for (x, y) in [(600.0, 500.0), (615.0, 550.0), (650.0, 515.0)] {
            recording_motion(&mut jwm, &mut backend, x, y);
            assert!(backend.recording_region_updates.is_empty());
        }
        recording_motion(&mut jwm, &mut backend, 616.0, 516.0);
        assert_eq!(backend.recording_region_updates, vec![(600, 500, 16, 16)]);
    }

    #[test]
    fn initial_recording_tiny_drag_keeps_probe_behavior_without_source_updates() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.s_w = 1920;
        jwm.s_h = 1080;
        jwm.features
            .recording
            .begin_initial_region_selection("unused.mp4".into());
        capture_press(&mut jwm, &mut backend, 600.0, 500.0);
        recording_motion(&mut jwm, &mut backend, 605.0, 505.0);
        capture_release(&mut jwm, &mut backend, 605.0, 505.0);
        assert!(backend.recording_region_updates.is_empty());
        assert!(jwm.features.recording.region.is_none());
        assert!(jwm.features.recording.selecting_region);
        assert!(!jwm.features.recording.active);
    }

    #[test]
    fn capture_recording_uses_release_endpoint_after_stale_motion() {
        use crate::core::types::Rect;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.s_w = 1920;
        jwm.s_h = 1080;
        for deliver_motion in [false, true] {
            for (start, end) in [
                ((100.0, 100.0), (300.0, 250.0)),
                ((300.0, 250.0), (100.0, 100.0)),
                ((300.0, 100.0), (100.0, 250.0)),
                ((100.0, 250.0), (300.0, 100.0)),
            ] {
                jwm.features
                    .recording
                    .begin_initial_region_selection("unused.mp4".into());
                jwm.last_mouse_root = (900.0, 800.0);
                capture_press(&mut jwm, &mut backend, start.0, start.1);
                if deliver_motion {
                    jwm.handle_event(
                        &mut backend,
                        BackendEvent::MotionNotify {
                            target: HitTarget::Background { output: None },
                            root_x: 200.0,
                            root_y: 175.0,
                            time: 1050,
                        },
                    )
                    .unwrap();
                }
                capture_release(&mut jwm, &mut backend, end.0, end.1);
                assert_eq!(
                    jwm.features.recording.region,
                    Some(Rect::new(100, 100, 200, 150))
                );
                assert!(!jwm.features.recording.is_region_dragging());
                jwm.cancel_recording_region_interaction(&mut backend);
                assert!(!jwm.features.recording.selecting_region);
            }
        }
    }

    #[test]
    fn capture_recording_move_and_resize_finish_at_release() {
        use crate::core::types::Rect;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.s_w = 1920;
        jwm.s_h = 1080;
        jwm.features
            .recording
            .begin_initial_region_selection("unused.mp4".into());
        jwm.features
            .recording
            .set_region(Rect::new(100, 100, 200, 150));
        capture_press(&mut jwm, &mut backend, 180.0, 160.0);
        capture_release(&mut jwm, &mut backend, 230.0, 210.0);
        assert_eq!(
            jwm.features.recording.region,
            Some(Rect::new(150, 150, 200, 150))
        );
        capture_press(&mut jwm, &mut backend, 350.0, 300.0);
        capture_release(&mut jwm, &mut backend, 400.0, 350.0);
        assert_eq!(
            jwm.features.recording.region,
            Some(Rect::new(150, 150, 250, 200))
        );
    }

    #[test]
    fn capture_tiny_empty_desktop_drag_stays_available_for_retry() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.s_w = 1920;
        jwm.s_h = 1080;
        for delta in [0.0, 1.0] {
            jwm.features.screenshot.start();
            capture_press(&mut jwm, &mut backend, 100.0, 100.0);
            capture_release(&mut jwm, &mut backend, 100.0 + delta, 100.0 + delta);
            assert!(jwm.features.screenshot.active);
            assert!(!jwm.features.screenshot.committed);
            assert!(!jwm.features.screenshot.dragging);
            jwm.cancel_screenshot_select(&mut backend);
            jwm.features
                .recording
                .begin_initial_region_selection("unused.mp4".into());
            capture_press(&mut jwm, &mut backend, 100.0, 100.0);
            capture_release(&mut jwm, &mut backend, 100.0 + delta, 100.0 + delta);
            assert!(jwm.features.recording.selecting_region);
            assert!(jwm.features.recording.region.is_none());
            assert!(!jwm.features.recording.is_region_dragging());
            jwm.cancel_recording_region_interaction(&mut backend);
        }
    }

    #[test]
    fn the_screenshot_wheel_swallow_pairs_press_with_release() {
        // The screenshot stroke-width wheel arms a one-shot release swallow
        // (capture.rs), which on X11 the wheel's real paired release clears.
        // A backend synthesizing only the press would leave the latch armed
        // to eat the next unrelated release — pin the contract from the
        // consumer's side.
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.screenshot.active = true;
        jwm.features.screenshot.committed = true;
        let width_before = jwm.features.screenshot.stroke_width();

        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            4,
            0,
        );
        assert_eq!(jwm.features.screenshot.stroke_width(), width_before + 1);

        <Jwm as WMController>::on_button_release(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            1,
            0,
        );
        assert!(
            !jwm.features.capture.take_swallowed_button_release(),
            "the wheel's paired release consumed the swallow — a leftover \
             latch would eat the next real release"
        );
    }

    #[test]
    fn swapping_panels_keeps_the_compositor_the_first_one_leased() {
        // A session running without compositing leases one for the lifetime of
        // a panel. Handing the screen from one panel to the next must not
        // release that lease and take it again: every hidden window would be
        // parked and unparked mid-swap, for a transition the user reads as one
        // motion.
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        backend.compositor_enabled = false;

        jwm.app_launcher(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(jwm.features.system_ui_temporary_compositor);
        assert_eq!(backend.compositor_transitions, [true]);

        jwm.calendar(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(jwm.features.system_ui.is_calendar());
        assert!(jwm.features.system_ui_temporary_compositor);
        assert_eq!(backend.compositor_transitions, [true], "compositor flapped");

        // The lease is still honoured when the last panel finally closes.
        jwm.close_system_ui(&mut backend);
        assert!(!backend.compositor_enabled);
        assert!(!jwm.features.system_ui_temporary_compositor);
        assert_eq!(backend.compositor_transitions, [true, false]);
    }

    #[test]
    fn the_keybinding_viewer_grabs_the_pointer_like_other_panels() {
        // Outside-click dismiss needs the grab; without it presses fall
        // through to the windows under the card.
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();

        jwm.show_keybindings(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        assert_eq!(
            backend.input_ops.pointer_grabs.load(AtomicOrdering::SeqCst),
            1,
            "the keybinding viewer must take the pointer"
        );

        jwm.calendar(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(jwm.features.system_ui.is_calendar());
        assert_eq!(
            backend.input_ops.pointer_grabs.load(AtomicOrdering::SeqCst),
            2,
            "take-over re-grabs rather than inheriting a missing grab"
        );
        // Hand-over must not flap: no ungrab between the two panels.
        assert_eq!(
            backend
                .input_ops
                .pointer_ungrabs
                .load(AtomicOrdering::SeqCst),
            0
        );
    }

    #[test]
    fn shell_hub_republishes_on_scale_only_layout_event() {
        use crate::jwm::features::system_ui::{
            ControlEntry, ControlKind, SHELL_HUB_VISIBLE_LINES, SystemUiState,
        };

        let (mut jwm, _, _, _) = jwm_with_tab_group();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = SystemUiState::ControlCenter {
            entries: vec![ControlEntry {
                kind: ControlKind::Volume,
                percent: 50,
                enabled: false,
                label: String::new(),
            }],
            selected: 0,
            armed: false,
            shell_hub: true,
            visible_lines: SHELL_HUB_VISIBLE_LINES,
            grid: None,
            search: None,
            launcher_return: None,
        };
        jwm.sync_system_ui(&mut backend);
        let initial = backend.system_ui_updates.last().unwrap().as_ref().unwrap();
        let viewport = initial.viewport;
        assert_eq!(initial.content_scale, None);

        for scale in [Some(1.25), Some(1.5), None] {
            backend.system_ui_scale = scale;
            let before = backend.system_ui_updates.len();
            jwm.handle_event(&mut backend, BackendEvent::ScreenLayoutChanged)
                .unwrap();
            assert!(backend.system_ui_updates.len() > before);
            let overlay = backend.system_ui_updates.last().unwrap().as_ref().unwrap();
            assert_eq!(overlay.viewport, viewport);
            assert_eq!(overlay.content_scale, scale);
            assert_eq!(
                jwm.features.system_ui.selected_control(),
                Some(ControlKind::Volume)
            );
        }
    }

    #[test]
    fn clicking_outside_the_keybinding_viewer_closes_it() {
        use crate::backend::api::SystemUiHitTarget;

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.show_keybindings(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        assert!(jwm.features.system_ui.is_active());

        backend.system_ui_hit = SystemUiHitTarget::Outside;
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            1,
            0,
        );
        assert!(
            !jwm.features.system_ui.is_active(),
            "outside click is the pointer twin of Esc"
        );
    }

    #[test]
    fn queued_swipe_cannot_act_after_lock_or_configuration_change() {
        let (mut jwm, monitor, _, _) = jwm_with_tab_group();
        let mut backend = RenderSpyBackend::new();
        let before = jwm.state.monitors[monitor].get_active_tags();
        let cfg = crate::config::CONFIG.load();
        let signature = cfg.gesture_swipe_signature();
        // A completed gesture is queued, then the lock takes ownership.
        let queued = BackendEvent::GestureSwipeAction {
            fingers: 3,
            direction: "left",
            config_signature: signature,
        };
        jwm.features.system_ui = crate::jwm::features::SystemUiState::lock();
        EventHandler::handle_event(&mut jwm, &mut backend, queued).unwrap();
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), before);
        assert!(jwm.features.system_ui.is_locked());

        jwm.features.system_ui = crate::jwm::features::SystemUiState::Inactive;
        EventHandler::handle_event(
            &mut jwm,
            &mut backend,
            BackendEvent::GestureSwipeAction {
                fingers: 3,
                direction: "left",
                config_signature: "old policy".into(),
            },
        )
        .unwrap();
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), before);

        // Positive control: this fixture really has a usable bound action.
        let expected = jwm.calculate_next_tag(-1);
        assert_ne!(expected, before);
        let cfg = crate::config::CONFIG.load();
        EventHandler::handle_event(
            &mut jwm,
            &mut backend,
            BackendEvent::GestureSwipeAction {
                fingers: 3,
                direction: "left",
                config_signature: cfg.gesture_swipe_signature(),
            },
        )
        .unwrap();
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), expected);
    }

    fn send_test_scroll(
        jwm: &mut Jwm,
        backend: &mut RenderSpyBackend,
        packet: crate::backend::scroll::PointerScroll,
    ) {
        EventHandler::handle_event(
            jwm,
            backend,
            BackendEvent::PointerScroll {
                target: HitTarget::Background { output: None },
                state: 0,
                root_x: 10.0,
                root_y: 10.0,
                scroll: packet,
            },
        )
        .unwrap();
    }

    fn test_scroll(
        device: &str,
        delta: (f64, f64),
        phase: crate::backend::scroll::ScrollPhase,
    ) -> crate::backend::scroll::PointerScroll {
        crate::backend::scroll::PointerScroll {
            device: device.into(),
            delta,
            phase,
            ..Default::default()
        }
    }

    #[test]
    fn precision_scroll_moves_the_list_continuously_without_changing_its_action() {
        use crate::backend::scroll::ScrollPhase;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = crate::jwm::features::SystemUiState::wifi_picker("");
        let rows: Vec<_> = (0..40)
            .map(|i| wifi_row(&format!("Network {i:02}")))
            .collect();
        jwm.features.system_ui.set_wifi_networks(&rows);
        backend.system_ui_hit = SystemUiHitTarget::Item(2, 0.0);
        let selected = jwm.features.system_ui.selected_wifi().unwrap().0;
        send_test_scroll(
            &mut jwm,
            &mut backend,
            test_scroll("pad", (0.0, 5.0), ScrollPhase::Started),
        );
        assert_eq!(jwm.features.system_ui.pointer_scroll_fraction(), 0.25);
        assert_eq!(jwm.features.system_ui.selected_wifi().unwrap().0, selected);
        backend.system_ui_hit = SystemUiHitTarget::Unavailable;
        send_test_scroll(
            &mut jwm,
            &mut backend,
            test_scroll("pad", (0.0, 20.0), ScrollPhase::Moved),
        );
        assert_eq!(
            jwm.features.system_ui.pointer_scroll_fraction(),
            0.25,
            "texture rebuilds between frames preserve the captured scroll owner"
        );
        backend.system_ui_hit = SystemUiHitTarget::Item(2, 0.0);
        send_test_scroll(
            &mut jwm,
            &mut backend,
            test_scroll("pad", (12.0, 0.1), ScrollPhase::Moved),
        );
        assert_eq!(
            jwm.features.system_ui.pointer_scroll_fraction(),
            0.25,
            "horizontal jitter is inert"
        );
        backend.system_ui_hit = SystemUiHitTarget::Outside;
        send_test_scroll(
            &mut jwm,
            &mut backend,
            test_scroll("pad", (0.0, 10.0), ScrollPhase::Moved),
        );
        backend.system_ui_hit = SystemUiHitTarget::Panel;
        send_test_scroll(
            &mut jwm,
            &mut backend,
            test_scroll("pad", (0.0, 10.0), ScrollPhase::Moved),
        );
        assert_eq!(
            jwm.features.system_ui.pointer_scroll_fraction(),
            0.25,
            "leaving the control fences re-entry until lift"
        );
        send_test_scroll(
            &mut jwm,
            &mut backend,
            test_scroll("pad", (0.0, 0.0), ScrollPhase::Ended),
        );
        send_test_scroll(
            &mut jwm,
            &mut backend,
            test_scroll("pad", (8.0, 1.0), ScrollPhase::Started),
        );
        send_test_scroll(
            &mut jwm,
            &mut backend,
            test_scroll("pad", (0.0, 1.0), ScrollPhase::Moved),
        );
        assert_eq!(
            jwm.features.system_ui.pointer_scroll_fraction(),
            0.25,
            "a horizontal gesture's later pure-vertical jitter remains inert"
        );
    }

    #[test]
    fn modal_takeover_rejects_queued_precision_scroll_from_the_previous_owner() {
        use crate::backend::scroll::ScrollPhase;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = crate::jwm::features::SystemUiState::wifi_picker("");
        let rows: Vec<_> = (0..40)
            .map(|i| wifi_row(&format!("Network {i:02}")))
            .collect();
        jwm.features.system_ui.set_wifi_networks(&rows);
        backend.system_ui_hit = SystemUiHitTarget::Panel;
        let stale = test_scroll("pad", (0.0, 10.0), ScrollPhase::Started);
        jwm.cancel_pointer_scroll(&mut backend);
        send_test_scroll(&mut jwm, &mut backend, stale.clone());
        assert_eq!(jwm.features.system_ui.pointer_scroll_fraction(), 0.0);
        let current = crate::backend::scroll::PointerScroll {
            owner_epoch: backend.scroll_epoch,
            ..stale
        };
        send_test_scroll(&mut jwm, &mut backend, current);
        assert_eq!(jwm.features.system_ui.pointer_scroll_fraction(), 0.5);
    }

    #[test]
    fn precision_scroll_cannot_adjust_a_different_slider_after_a_background_refresh() {
        use crate::backend::scroll::ScrollPhase;
        use crate::jwm::features::system_ui::{ControlEntry, ControlKind, SystemUiState};
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = SystemUiState::ControlCenter {
            entries: vec![ControlEntry {
                kind: ControlKind::Volume,
                percent: 50,
                enabled: false,
                label: String::new(),
            }],
            selected: 0,
            armed: false,
            shell_hub: false,
            visible_lines: crate::jwm::features::system_ui::SHELL_HUB_VISIBLE_LINES,
            grid: None,
            search: None,
            launcher_return: None,
        };
        backend.system_ui_hit = SystemUiHitTarget::Item(0, 0.0);
        send_test_scroll(
            &mut jwm,
            &mut backend,
            test_scroll("pad", (0.0, 8.0), ScrollPhase::Started),
        );
        if let SystemUiState::ControlCenter { entries, .. } = &mut jwm.features.system_ui {
            entries[0].kind = ControlKind::Brightness;
        }
        backend.system_ui_hit = SystemUiHitTarget::Unavailable;
        send_test_scroll(
            &mut jwm,
            &mut backend,
            test_scroll("pad", (0.0, 8.0), ScrollPhase::Moved),
        );
        backend.system_ui_hit = SystemUiHitTarget::Item(0, 0.0);
        send_test_scroll(
            &mut jwm,
            &mut backend,
            test_scroll("pad", (0.0, 64.0), ScrollPhase::Moved),
        );
        let SystemUiState::ControlCenter { entries, .. } = &jwm.features.system_ui else {
            panic!("panel changed");
        };
        assert_eq!(
            entries[0].percent, 50,
            "an old volume gesture cannot adjust a newly inserted brightness row"
        );
    }

    #[test]
    fn finger_hold_cancels_only_its_own_list_inertia_and_removes_the_wakeup() {
        use crate::backend::scroll::ScrollPhase;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = crate::jwm::features::SystemUiState::wifi_picker("");
        let rows: Vec<_> = (0..40)
            .map(|i| wifi_row(&format!("Network {i:02}")))
            .collect();
        jwm.features.system_ui.set_wifi_networks(&rows);
        backend.system_ui_hit = SystemUiHitTarget::Panel;
        for (time, phase) in [
            (0, ScrollPhase::Started),
            (10, ScrollPhase::Moved),
            (20, ScrollPhase::Moved),
            (21, ScrollPhase::Ended),
        ] {
            let dy = if phase == ScrollPhase::Ended {
                0.0
            } else {
                5.0
            };
            let mut packet = test_scroll("pad", (0.0, dy), phase);
            packet.time = time;
            send_test_scroll(&mut jwm, &mut backend, packet);
        }
        assert!(
            jwm.features
                .pointer_scroll
                .next_wakeup(std::time::Instant::now())
                .is_some()
        );
        send_test_scroll(
            &mut jwm,
            &mut backend,
            test_scroll("other", (0.0, 0.0), ScrollPhase::Cancelled),
        );
        assert!(
            jwm.features
                .pointer_scroll
                .next_wakeup(std::time::Instant::now())
                .is_some()
        );
        send_test_scroll(
            &mut jwm,
            &mut backend,
            test_scroll("pad", (0.0, 0.0), ScrollPhase::Cancelled),
        );
        assert_eq!(
            jwm.features
                .pointer_scroll
                .next_wakeup(std::time::Instant::now()),
            None
        );
    }

    #[test]
    fn calendar_copy_range_uses_both_pressed_endpoints_and_orders_dates() {
        use crate::backend::api::CalendarAction::{Copy, CopyRange, Select, ToggleRange};
        use crate::jwm::features::SystemUiState;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let selected = chrono::NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        let anchor = selected.succ_opt().unwrap();
        jwm.features.system_ui = SystemUiState::calendar(anchor.and_hms_opt(8, 30, 0).unwrap());

        let mark = ToggleRange {
            selected: anchor,
            anchor: None,
        };
        backend.system_ui_hit = SystemUiHitTarget::Calendar(mark);
        capture_press(&mut jwm, &mut backend, 10., 12.);
        backend.system_ui_hit = SystemUiHitTarget::Calendar(Select(selected));
        capture_release(&mut jwm, &mut backend, 30., 12.);
        assert_eq!(jwm.features.system_ui.calendar_anchor(), None);

        backend.system_ui_hit = SystemUiHitTarget::Calendar(mark);
        capture_press(&mut jwm, &mut backend, 10., 12.);
        capture_release(&mut jwm, &mut backend, 10., 12.);
        jwm.activate_calendar(&mut backend, Select(selected));
        let copy = CopyRange { anchor, selected };
        backend.system_ui_hit = SystemUiHitTarget::Calendar(copy);
        capture_press(&mut jwm, &mut backend, 10., 12.);
        capture_release(&mut jwm, &mut backend, 10., 12.);
        assert_eq!(backend.clipboard_offers, ["2026-12-31/2027-01-01"]);

        // Even if the previous frame still reports CopyRange, a new
        // single-day selection must not silently replace the clipboard.
        capture_press(&mut jwm, &mut backend, 10., 12.);
        jwm.activate_calendar(
            &mut backend,
            ToggleRange {
                selected,
                anchor: Some(anchor),
            },
        );
        capture_release(&mut jwm, &mut backend, 10., 12.);
        assert_eq!(backend.clipboard_offers.len(), 1);
        assert!(matches!(
            jwm.features.system_ui,
            SystemUiState::Calendar { copied: None, .. }
        ));
        jwm.activate_calendar(&mut backend, Copy(selected));
        assert_eq!(
            backend.clipboard_offers,
            ["2026-12-31/2027-01-01", "2026-12-31"]
        );
    }

    #[test]
    fn calendar_week_click_requires_a_matching_release_and_defers_copy() {
        use crate::backend::api::CalendarAction;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let day = chrono::NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();
        let monday = chrono::NaiveDate::from_ymd_opt(2026, 12, 28).unwrap();
        let sunday = chrono::NaiveDate::from_ymd_opt(2027, 1, 3).unwrap();
        jwm.features.system_ui =
            crate::jwm::features::SystemUiState::calendar(day.and_hms_opt(8, 30, 0).unwrap());
        let week = SystemUiHitTarget::Calendar(CalendarAction::week_of(day).unwrap());
        backend.system_ui_hit = week;
        capture_press(&mut jwm, &mut backend, 10., 12.);
        backend.system_ui_hit = SystemUiHitTarget::Calendar(CalendarAction::Select(monday));
        capture_release(&mut jwm, &mut backend, 46., 12.);
        assert_eq!(jwm.features.system_ui.calendar_anchor(), None);
        assert_eq!(jwm.features.system_ui.selected_date(), Some(day));
        backend.system_ui_hit = week;
        capture_press(&mut jwm, &mut backend, 10., 12.);
        capture_release(&mut jwm, &mut backend, 10., 12.);
        assert_eq!(jwm.features.system_ui.calendar_anchor(), Some(monday));
        assert_eq!(jwm.features.system_ui.selected_date(), Some(sunday));
        assert!(backend.clipboard_offers.is_empty());
        jwm.activate_calendar(
            &mut backend,
            CalendarAction::copy_selection(sunday, Some(monday)),
        );
        assert_eq!(backend.clipboard_offers, ["2026-12-28/2027-01-03"]);
    }

    #[test]
    fn calendar_press_can_be_cancelled_and_does_not_follow_a_new_date() {
        use crate::backend::api::CalendarAction;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let date = chrono::NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        let next = date.succ_opt().unwrap();
        jwm.features.system_ui =
            crate::jwm::features::SystemUiState::calendar(date.and_hms_opt(8, 30, 0).unwrap());
        let cell = |date| SystemUiHitTarget::Calendar(CalendarAction::Select(date));
        backend.system_ui_hit = cell(next);
        capture_press(&mut jwm, &mut backend, 10., 12.);
        assert_eq!(jwm.features.system_ui.selected_date(), Some(date));
        backend.system_ui_hit = cell(date);
        capture_release(&mut jwm, &mut backend, 30., 12.);
        assert_eq!(jwm.features.system_ui.selected_date(), Some(date));
        backend.system_ui_hit = cell(next);
        capture_press(&mut jwm, &mut backend, 10., 12.);
        capture_release(&mut jwm, &mut backend, 10., 12.);
        assert_eq!(jwm.features.system_ui.selected_date(), Some(next));
        assert_eq!(jwm.features.system_ui.calendar_view().unwrap().year, 2027);
    }

    #[test]
    fn precision_navigation_keeps_each_device_separate_and_commits_once() {
        use crate::backend::scroll::ScrollPhase;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let date = chrono::NaiveDate::from_ymd_opt(2026, 1, 15)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap();
        jwm.features.system_ui = crate::jwm::features::SystemUiState::calendar(date);
        backend.system_ui_hit = SystemUiHitTarget::Panel;
        send_test_scroll(
            &mut jwm,
            &mut backend,
            test_scroll("internal", (20.0, 0.0), ScrollPhase::Started),
        );
        send_test_scroll(
            &mut jwm,
            &mut backend,
            test_scroll("external", (20.0, 0.0), ScrollPhase::Started),
        );
        assert_eq!(jwm.features.system_ui.calendar_view().unwrap().month, 1);
        send_test_scroll(
            &mut jwm,
            &mut backend,
            test_scroll("internal", (21.0, 0.0), ScrollPhase::Moved),
        );
        assert_eq!(jwm.features.system_ui.calendar_view().unwrap().month, 2);
        send_test_scroll(
            &mut jwm,
            &mut backend,
            test_scroll("internal", (100.0, 0.0), ScrollPhase::Moved),
        );
        assert_eq!(jwm.features.system_ui.calendar_view().unwrap().month, 2);
    }

    #[test]
    fn precision_capture_adjustment_pairs_the_synthetic_release() {
        use crate::backend::scroll::ScrollPhase;
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.screenshot.active = true;
        jwm.features.screenshot.committed = true;
        let width = jwm.features.screenshot.stroke_width();
        send_test_scroll(
            &mut jwm,
            &mut backend,
            test_scroll("pad", (0.0, -3.0), ScrollPhase::Started),
        );
        assert_eq!(jwm.features.screenshot.stroke_width(), width);
        send_test_scroll(
            &mut jwm,
            &mut backend,
            test_scroll("pad", (0.0, -14.0), ScrollPhase::Moved),
        );
        assert_eq!(jwm.features.screenshot.stroke_width(), width + 1);
        assert!(!jwm.features.capture.take_swallowed_button_release());
        send_test_scroll(
            &mut jwm,
            &mut backend,
            test_scroll("pad", (50.0, 0.0), ScrollPhase::Moved),
        );
        assert_eq!(jwm.features.screenshot.stroke_width(), width + 1);
    }

    fn send_test_swipe(
        jwm: &mut Jwm,
        backend: &mut RenderSpyBackend,
        event: crate::backend::gesture_swipe::SwipeInput,
    ) {
        EventHandler::handle_event(jwm, backend, BackendEvent::GestureSwipe(event)).unwrap();
    }

    #[test]
    fn touchpad_workspace_preview_does_not_change_tags_until_release_and_commits_once() {
        use crate::backend::gesture_swipe::SwipeInput;
        let (mut jwm, monitor, _, _) = jwm_with_tab_group();
        let mut backend = RenderSpyBackend::new();
        let cfg = crate::config::CONFIG.load();
        let id = crate::backend::gesture_swipe::next_swipe_id();
        let before = jwm.state.monitors[monitor].get_active_tags();
        let expected = jwm.calculate_next_tag(-1);
        let mut destination = crate::core::models::WMClient::new(WindowId::from_raw(0x990));
        destination.mon = Some(monitor);
        destination.state.tags = expected;
        destination.geometry.x = -1600;
        destination.geometry.y = 40;
        destination.geometry.w = 800;
        destination.geometry.h = 600;
        destination.geometry.hidden_x = Some(-1600);
        destination.geometry.hidden_restore_rect =
            Some(crate::core::types::Rect::new(20, 40, 800, 600));
        let destination_key = jwm.insert_client(destination);
        jwm.attach_to_monitor(destination_key, monitor);
        let parked = jwm.state.clients[destination_key].geometry.clone();
        send_test_swipe(
            &mut jwm,
            &mut backend,
            SwipeInput::Begin {
                id,
                fingers: 3,
                config_signature: cfg.gesture_swipe_signature(),
            },
        );
        send_test_swipe(
            &mut jwm,
            &mut backend,
            SwipeInput::Update {
                id,
                dx: -90.0,
                dy: 0.0,
                time: 10,
            },
        );
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), before);
        assert!(
            !backend.swipe_progress.is_empty(),
            "the full workspace compositor receives interactive progress"
        );
        let scene = jwm.build_compositor_scene(&backend, &std::collections::HashMap::new());
        assert!(
            scene.contains(&(0x990, 20, 40, 800, 600)),
            "preview uses the visible restore rectangle"
        );
        assert_eq!(
            jwm.state.clients[destination_key].geometry, parked,
            "preview cannot consume parked input geometry"
        );
        send_test_swipe(
            &mut jwm,
            &mut backend,
            SwipeInput::End {
                id,
                cancelled: false,
                time: 20,
            },
        );
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), expected);
        assert_eq!(backend.swipe_finishes, [(true, true)]);
        send_test_swipe(
            &mut jwm,
            &mut backend,
            SwipeInput::End {
                id,
                cancelled: false,
                time: 21,
            },
        );
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), expected);
    }

    #[test]
    fn touchpad_cancel_and_capture_takeover_never_change_the_source_workspace() {
        use crate::backend::gesture_swipe::SwipeInput;
        for capture in [false, true] {
            let (mut jwm, monitor, _, _) = jwm_with_tab_group();
            let mut backend = RenderSpyBackend::new();
            let before = jwm.state.monitors[monitor].get_active_tags();
            let cfg = crate::config::CONFIG.load();
            let id = crate::backend::gesture_swipe::next_swipe_id();
            send_test_swipe(
                &mut jwm,
                &mut backend,
                SwipeInput::Begin {
                    id,
                    fingers: 3,
                    config_signature: cfg.gesture_swipe_signature(),
                },
            );
            send_test_swipe(
                &mut jwm,
                &mut backend,
                SwipeInput::Update {
                    id,
                    dx: -100.0,
                    dy: 0.0,
                    time: 10,
                },
            );
            if capture {
                jwm.features.screenshot.active = true;
            }
            send_test_swipe(
                &mut jwm,
                &mut backend,
                SwipeInput::End {
                    id,
                    cancelled: !capture,
                    time: 20,
                },
            );
            assert_eq!(jwm.state.monitors[monitor].get_active_tags(), before);
            assert_eq!(backend.swipe_finishes, [(false, !capture)]);
        }
    }

    #[test]
    fn three_finger_actions_use_left_right_tags_and_preserve_a_restore_choice() {
        use crate::backend::gesture_swipe::{SwipeInput, next_swipe_id};
        let (mut jwm, monitor, _, _) = jwm_with_tab_group();
        let mut backend = RenderSpyBackend::new();
        let source = jwm.state.monitors[monitor].get_active_tags();
        let left = jwm.calculate_next_tag(-1);
        let swipe = |jwm: &mut Jwm, backend: &mut RenderSpyBackend, dx, dy| {
            let id = next_swipe_id();
            send_test_swipe(
                jwm,
                backend,
                SwipeInput::Begin {
                    id,
                    fingers: 3,
                    config_signature: crate::config::CONFIG.load().gesture_swipe_signature(),
                },
            );
            send_test_swipe(
                jwm,
                backend,
                SwipeInput::Update {
                    id,
                    dx,
                    dy,
                    time: 100,
                },
            );
            send_test_swipe(
                jwm,
                backend,
                SwipeInput::End {
                    id,
                    cancelled: false,
                    time: 120,
                },
            );
        };
        swipe(&mut jwm, &mut backend, -100.0, 0.0);
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), left);
        swipe(&mut jwm, &mut backend, 100.0, 0.0);
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), source);
        let selected = jwm.get_selected_client_key().unwrap();
        let window = jwm.state.clients[selected].win;
        swipe(&mut jwm, &mut backend, 0.0, -100.0);
        assert!(jwm.state.clients[selected].state.is_hidden);
        swipe(&mut jwm, &mut backend, 0.0, 100.0);
        assert!(jwm.features.system_ui.is_restore_preview());
        assert!(
            jwm.state.clients[selected].state.is_hidden,
            "opening the picker cannot restore a window"
        );
        assert_eq!(
            backend
                .system_ui_updates
                .last()
                .unwrap()
                .as_ref()
                .unwrap()
                .window_preview,
            Some(window)
        );
        backend.system_ui_hit = SystemUiHitTarget::Preview;
        jwm.dispatch_pointer_press(
            &mut backend,
            HitTarget::Background { output: None },
            0,
            1,
            0,
        );
        assert!(!jwm.state.clients[selected].state.is_hidden);
        assert!(!jwm.features.system_ui.is_active());
    }

    #[test]
    fn touchpad_queued_begin_cannot_revive_after_modal_entry_and_exit() {
        use crate::backend::gesture_swipe::{SwipeInput, next_swipe_id};
        let (mut jwm, monitor, _, _) = jwm_with_tab_group();
        let mut backend = RenderSpyBackend::new();
        let before = jwm.state.monitors[monitor].get_active_tags();
        let id = next_swipe_id();
        let begin = SwipeInput::Begin {
            id,
            fingers: 3,
            config_signature: crate::config::CONFIG.load().gesture_swipe_signature(),
        };
        // Physical Begin was queued before a capture briefly took ownership.
        jwm.cancel_touchpad_gesture(&mut backend, false);
        send_test_swipe(&mut jwm, &mut backend, begin);
        send_test_swipe(
            &mut jwm,
            &mut backend,
            SwipeInput::Update {
                id,
                dx: -200.0,
                dy: 0.0,
                time: 10,
            },
        );
        send_test_swipe(
            &mut jwm,
            &mut backend,
            SwipeInput::End {
                id,
                cancelled: false,
                time: 20,
            },
        );
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), before);
        assert!(backend.swipe_progress.is_empty());
    }

    fn start_four_finger_swipe(
        jwm: &mut Jwm,
        backend: &mut RenderSpyBackend,
        dx: f64,
        dy: f64,
    ) -> u64 {
        use crate::backend::gesture_swipe::{SwipeInput, next_swipe_id};
        let id = next_swipe_id();
        send_test_swipe(
            jwm,
            backend,
            SwipeInput::Begin {
                id,
                fingers: 4,
                config_signature: crate::config::CONFIG.load().gesture_swipe_signature(),
            },
        );
        send_test_swipe(
            jwm,
            backend,
            SwipeInput::Update {
                id,
                dx,
                dy,
                time: 100,
            },
        );
        id
    }

    fn end_four_finger_swipe(
        jwm: &mut Jwm,
        backend: &mut RenderSpyBackend,
        id: u64,
        cancelled: bool,
    ) {
        send_test_swipe(
            jwm,
            backend,
            crate::backend::gesture_swipe::SwipeInput::End {
                id,
                cancelled,
                time: 300,
            },
        );
    }

    #[test]
    fn four_finger_window_preview_commits_only_at_release_and_never_minimizes_live_content() {
        // This ownership test needs one stable CONFIG snapshot. Unrelated parallel
        // config-publication tests intentionally invalidate gesture generations;
        // isolate this fixture instead of weakening production invalidation.
        const CHILD: &str = "JWM_TEST_TOUCHPAD_OWNERSHIP_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().expect("unit-test executable"))
                .args(["--exact", "jwm::event_dispatcher::tests::four_finger_window_preview_commits_only_at_release_and_never_minimizes_live_content", "--test-threads=1", "--nocapture"])
                .env(CHILD, "1")
                .output()
                .expect("run isolated regression fixture");
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
                "isolated regression failed: stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let (mut jwm, monitor, first, _) = jwm_with_tab_group();
        let mut backend = RenderSpyBackend::new();
        jwm.focus(&mut backend, Some(first)).unwrap();
        let before = jwm.get_selected_client_key();
        let tags = jwm.state.monitors[monitor].get_active_tags();
        let id = start_four_finger_swipe(&mut jwm, &mut backend, 100.0, 0.0);
        assert!(jwm.touchpad_switcher_active());
        jwm.tick_touchpad_gesture(&mut backend);
        assert!(
            jwm.touchpad_switcher_active(),
            "the touchpad owns its own modal preview"
        );
        assert_eq!(jwm.get_selected_client_key(), before);
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), tags);
        assert_eq!(
            backend
                .input_ops
                .pointer_grabs
                .load(AtomicOrdering::Relaxed),
            0,
            "taking a new pointer grab would cancel the native swipe"
        );
        assert_eq!(
            backend
                .system_ui_updates
                .last()
                .unwrap()
                .as_ref()
                .unwrap()
                .touchpad_swipe_id,
            Some(id)
        );
        let target = jwm.features.system_ui.selected_switcher_window().unwrap();
        assert_ne!(
            Some(target),
            before.map(|key| jwm.state.clients[key].win.raw())
        );
        assert_eq!(
            backend
                .system_ui_updates
                .last()
                .unwrap()
                .as_ref()
                .unwrap()
                .window_preview,
            Some(WindowId::from_raw(target))
        );
        assert!(
            backend.compositor_static_ensures.is_empty(),
            "a live thumbnail cannot acquire minimized ownership"
        );
        end_four_finger_swipe(&mut jwm, &mut backend, id, false);
        assert_eq!(
            jwm.get_selected_client_key()
                .map(|key| jwm.state.clients[key].win.raw()),
            Some(target)
        );
        assert!(!jwm.features.system_ui.is_active());
        assert!(!jwm.touchpad_switcher_active());
        assert!(
            backend
                .input_ops
                .pointer_ungrabs
                .load(AtomicOrdering::Relaxed)
                > 0
        );
        let selected = jwm.get_selected_client_key();
        end_four_finger_swipe(&mut jwm, &mut backend, id, false);
        assert_eq!(
            jwm.get_selected_client_key(),
            selected,
            "duplicate release cannot switch again"
        );
    }

    #[test]
    fn four_finger_window_preview_reversal_cancel_and_focus_handoff_preserve_selection() {
        use crate::backend::gesture_swipe::SwipeInput;
        for cancellation in ["device", "reverse", "focus", "key", "panel"] {
            let (mut jwm, _, first, second) = jwm_with_tab_group();
            let mut backend = RenderSpyBackend::new();
            jwm.focus(&mut backend, Some(first)).unwrap();
            let id = start_four_finger_swipe(&mut jwm, &mut backend, -100.0, 0.0);
            assert!(jwm.touchpad_switcher_active());
            match cancellation {
                "reverse" => send_test_swipe(
                    &mut jwm,
                    &mut backend,
                    SwipeInput::Update {
                        id,
                        dx: 99.0,
                        dy: 0.0,
                        time: 180,
                    },
                ),
                "focus" => jwm.focus(&mut backend, Some(second)).unwrap(),
                "key" => jwm
                    .handle_event(
                        &mut backend,
                        BackendEvent::KeyPress {
                            keycode: 27,
                            state: 0,
                            time: 180,
                            repeat: false,
                        },
                    )
                    .unwrap(),
                "panel" => {
                    jwm.prepare_system_ui(
                        &mut backend,
                        "test incoming panel",
                        crate::jwm::features::toggles::SystemUiPointerGrab::Buttons,
                    )
                    .unwrap();
                    jwm.features.system_ui = crate::jwm::features::SystemUiState::clipboard_picker(
                        &jwm.features.clipboard,
                    );
                }
                _ => {}
            }
            end_four_finger_swipe(&mut jwm, &mut backend, id, cancellation == "device");
            assert_eq!(
                jwm.get_selected_client_key(),
                Some(if cancellation == "focus" {
                    second
                } else {
                    first
                }),
                "{cancellation}"
            );
            assert!(!jwm.touchpad_switcher_active());
            if cancellation == "panel" {
                assert!(
                    jwm.features.system_ui.is_clipboard_picker(),
                    "stale release cannot dismiss the incoming owner"
                );
            } else {
                assert!(!jwm.features.system_ui.is_active(), "{cancellation}");
            }
        }
    }

    #[test]
    fn four_finger_long_swipe_browses_the_frozen_snapshot_and_can_restore_a_minimized_choice() {
        use crate::backend::gesture_swipe::SwipeInput;
        let (mut jwm, monitor, first, second) = jwm_with_tab_group();
        let mut backend = RenderSpyBackend::new();
        let mut extra = crate::core::models::WMClient::new(WindowId::from_raw(0x303));
        extra.mon = Some(monitor);
        extra.state.tags = 1;
        extra.geometry.w = 800;
        extra.geometry.h = 600;
        let third = jwm.insert_client(extra);
        jwm.attach_to_monitor(third, monitor);
        jwm.set_client_minimized(&mut backend, second, true)
            .unwrap();
        jwm.focus(&mut backend, Some(first)).unwrap();
        let id = start_four_finger_swipe(&mut jwm, &mut backend, 90.0, 0.0);
        let first_choice = jwm.features.system_ui.selected_switcher_window();
        send_test_swipe(
            &mut jwm,
            &mut backend,
            SwipeInput::Update {
                id,
                dx: 90.0,
                dy: 0.0,
                time: 150,
            },
        );
        let second_choice = jwm.features.system_ui.selected_switcher_window();
        assert_ne!(first_choice, second_choice);
        assert_eq!(jwm.get_selected_client_key(), Some(first));
        // Choose the minimized row with net displacement, without restoring it early.
        let target = jwm.state.clients[second].win.raw();
        if second_choice != Some(target) {
            send_test_swipe(
                &mut jwm,
                &mut backend,
                SwipeInput::Update {
                    id,
                    dx: -90.0,
                    dy: 0.0,
                    time: 180,
                },
            );
        }
        assert_eq!(
            jwm.features.system_ui.selected_switcher_window(),
            Some(target)
        );
        assert!(jwm.state.clients[second].state.is_hidden);
        end_four_finger_swipe(&mut jwm, &mut backend, id, false);
        assert!(!jwm.state.clients[second].state.is_hidden);
        assert_eq!(jwm.get_selected_client_key(), Some(second));
        assert!(!jwm.state.clients[third].state.is_hidden);
    }

    #[test]
    fn four_finger_expose_gestures_browse_and_return_without_switching_tags() {
        use crate::backend::api::ExposeNavDirection;
        let (mut jwm, monitor, first, second) = jwm_with_tab_group();
        let mut backend = RenderSpyBackend::new();
        jwm.focus(&mut backend, Some(first)).unwrap();
        let tags = jwm.state.monitors[monitor].get_active_tags();
        let id = start_four_finger_swipe(&mut jwm, &mut backend, 0.0, -100.0);
        assert!(!jwm.features.expose_active);
        end_four_finger_swipe(&mut jwm, &mut backend, id, false);
        assert!(jwm.features.expose_active);
        for dx in [-100.0, 100.0] {
            let id = start_four_finger_swipe(&mut jwm, &mut backend, dx, 0.0);
            jwm.tick_touchpad_gesture(&mut backend);
            end_four_finger_swipe(&mut jwm, &mut backend, id, false);
        }
        assert!(matches!(
            backend.expose_moves.as_slice(),
            [ExposeNavDirection::Left, ExposeNavDirection::Right]
        ));
        backend.expose_selected = Some(jwm.state.clients[second].win);
        let id = start_four_finger_swipe(&mut jwm, &mut backend, 0.0, 100.0);
        end_four_finger_swipe(&mut jwm, &mut backend, id, false);
        assert!(!jwm.features.expose_active);
        assert_eq!(jwm.get_selected_client_key(), Some(second));
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), tags);
        assert!(
            !jwm.showing_desktop(),
            "down in expose confirms instead of minimizing the workspace"
        );
    }

    #[test]
    fn four_finger_show_desktop_restores_only_its_snapshot_and_keeps_other_tags_untouched() {
        let (mut jwm, monitor, first, second) = jwm_with_tab_group();
        let mut backend = RenderSpyBackend::new();
        jwm.set_client_minimized(&mut backend, second, true)
            .unwrap();
        jwm.focus(&mut backend, Some(first)).unwrap();
        let id = start_four_finger_swipe(&mut jwm, &mut backend, 0.0, 100.0);
        end_four_finger_swipe(&mut jwm, &mut backend, id, false);
        assert!(jwm.showing_desktop());
        assert!(jwm.state.clients[first].state.is_hidden);
        assert!(jwm.state.clients[second].state.is_hidden);
        let before = jwm.state.monitors[monitor].get_active_tags();
        jwm.view(&mut backend, &WMArgEnum::UInt(2)).unwrap();
        assert!(!jwm.showing_desktop());
        jwm.show_desktop(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(jwm.state.clients[first].state.is_hidden);
        jwm.view(&mut backend, &WMArgEnum::UInt(before)).unwrap();
        let id = start_four_finger_swipe(&mut jwm, &mut backend, 0.0, 100.0);
        end_four_finger_swipe(&mut jwm, &mut backend, id, false);
        assert!(!jwm.showing_desktop());
        assert!(!jwm.state.clients[first].state.is_hidden);
        assert!(
            jwm.state.clients[second].state.is_hidden,
            "a preexisting minimized window stays minimized"
        );
        assert_eq!(jwm.get_selected_client_key(), Some(first));
    }

    #[test]
    fn show_desktop_relinquishes_a_manually_restored_or_retagged_window() {
        for retagged in [false, true] {
            let (mut jwm, _, first, second) = jwm_with_tab_group();
            let mut backend = RenderSpyBackend::new();
            jwm.focus(&mut backend, Some(first)).unwrap();
            jwm.show_desktop(&mut backend, &WMArgEnum::Int(0)).unwrap();
            if retagged {
                jwm.state.clients[second].state.tags = 2;
            } else {
                jwm.set_client_minimized(&mut backend, second, false)
                    .unwrap();
                jwm.set_client_minimized(&mut backend, second, true)
                    .unwrap();
            }
            jwm.show_desktop(&mut backend, &WMArgEnum::Int(0)).unwrap();
            assert!(!jwm.state.clients[first].state.is_hidden);
            assert!(jwm.state.clients[second].state.is_hidden);
        }
    }

    #[test]
    fn touchpad_other_device_end_and_focus_change_cannot_commit_the_wrong_target() {
        use crate::backend::gesture_swipe::SwipeInput;
        let (mut jwm, monitor, first, second) = jwm_with_tab_group();
        let mut backend = RenderSpyBackend::new();
        let before = jwm.state.monitors[monitor].get_active_tags();
        let cfg = crate::config::CONFIG.load();
        let id = crate::backend::gesture_swipe::next_swipe_id();
        send_test_swipe(
            &mut jwm,
            &mut backend,
            SwipeInput::Begin {
                id,
                fingers: 3,
                config_signature: cfg.gesture_swipe_signature(),
            },
        );
        send_test_swipe(
            &mut jwm,
            &mut backend,
            SwipeInput::Update {
                id,
                dx: -100.0,
                dy: 0.0,
                time: 10,
            },
        );
        send_test_swipe(
            &mut jwm,
            &mut backend,
            SwipeInput::Begin {
                id: u64::MAX,
                fingers: 3,
                config_signature: cfg.gesture_swipe_signature(),
            },
        );
        send_test_swipe(
            &mut jwm,
            &mut backend,
            SwipeInput::End {
                id: u64::MAX,
                cancelled: false,
                time: 20,
            },
        );
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), before);
        assert!(backend.swipe_active);
        // Another device's delayed update/cancel must neither alter the
        // active fullscreen preview nor end its scanout exclusion lifetime.
        let progress = backend.swipe_progress.clone();
        for event in [
            SwipeInput::Update {
                id: u64::MAX,
                dx: 300.0,
                dy: 0.0,
                time: 20,
            },
            SwipeInput::End {
                id: u64::MAX,
                cancelled: true,
                time: 20,
            },
        ] {
            send_test_swipe(&mut jwm, &mut backend, event);
            assert!(backend.swipe_active);
            assert_eq!(backend.swipe_progress, progress);
            assert!(backend.swipe_finishes.is_empty());
        }
        let alternate = if jwm.get_selected_client_key() == Some(first) {
            second
        } else {
            first
        };
        jwm.state.monitors[monitor].set_selected_client_for_current_tag(Some(alternate));
        send_test_swipe(
            &mut jwm,
            &mut backend,
            SwipeInput::End {
                id,
                cancelled: false,
                time: 21,
            },
        );
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), before);
        assert_eq!(backend.swipe_finishes, [(false, false)]);
    }

    #[test]
    fn no_panel_takes_the_screen_from_the_lock_card() {
        // Mutual exclusion stops at the lock screen. This covers more than the
        // keyboard, which never reaches an opener while locked: `jwm_remote`
        // can call any of these by name over the IPC socket.
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();

        jwm.lock_screen(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(jwm.features.system_ui.is_locked());

        let openers: [crate::jwm::types::WMFuncType; 5] = [
            Jwm::app_launcher,
            Jwm::calendar,
            Jwm::notification_center,
            Jwm::control_center,
            Jwm::session_menu,
        ];
        for open in openers {
            open(&mut jwm, &mut backend, &WMArgEnum::Int(0)).unwrap();
            assert!(jwm.features.system_ui.is_locked());
        }

        // The layout picker and the keybinding viewer never ask
        // `toggle_off_system_ui`; they go straight to `prepare_system_ui`, and
        // the first of them is reachable over IPC (`jwm-tool msg
        // layout_picker`). They have to be refused there instead — and loudly,
        // because unlike a swallowed toggle this is somebody trying to get in.
        for attempt in [
            Jwm::layout_picker as crate::jwm::types::WMFuncType,
            Jwm::show_keybindings,
        ] {
            assert!(attempt(&mut jwm, &mut backend, &WMArgEnum::Int(0)).is_err());
            assert!(jwm.features.system_ui.is_locked());
        }

        // Still a lock, not a lock-shaped panel: the password buffer survived.
        jwm.features.system_ui.push_char('x');
        assert!(jwm.features.system_ui.overlay_text().contains("JWM LOCKED"));
    }

    /// Two side-by-side 1920x1080 outputs, numbered 0 and 1, selection on 0.
    fn jwm_with_two_monitors() -> (Jwm, crate::jwm::MonitorKey, crate::jwm::MonitorKey) {
        let mut jwm = empty_jwm();

        let mut left = jwm.createmon(true);
        left.num = 0;
        left.geometry.m_x = 0;
        left.geometry.m_w = 1920;
        left.geometry.m_h = 1080;
        left.geometry.w_x = 0;
        left.geometry.w_w = 1920;
        left.geometry.w_h = 1080;
        let left = jwm.insert_monitor(left);

        let mut right = jwm.createmon(true);
        right.num = 1;
        right.geometry.m_x = 1920;
        right.geometry.m_w = 1920;
        right.geometry.m_h = 1080;
        right.geometry.w_x = 1920;
        right.geometry.w_w = 1920;
        right.geometry.w_h = 1080;
        let right = jwm.insert_monitor(right);

        jwm.state.sel_mon = Some(left);
        jwm.s_w = 3840;
        jwm.s_h = 1080;
        (jwm, left, right)
    }

    #[test]
    fn bar_secondary_workspace_command_toggles_only_the_target_monitors_view() {
        use crate::core::models::WMClient;
        use xbar_core::shared_structures::SharedCommand;

        let (mut jwm, left, right) = jwm_with_two_monitors();
        let mut backend = RenderSpyBackend::new();
        jwm.state.monitors[left].tag_set = [1 << 4; 2];
        jwm.state.monitors[right].tag_set = [1 << 7; 2];
        let mut keys = Vec::new();
        for (index, monitor, tags) in [(0, left, 1 << 4), (1, right, 1 << 7)] {
            let mut client = WMClient::new(WindowId::from_raw(0x7bc00 + index));
            client.mon = Some(monitor);
            client.state.tags = tags;
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, monitor);
            jwm.state.monitors[monitor].sel = Some(key);
            keys.push((key, tags));
        }
        // The command's target monitor wins even when another monitor's bar
        // queue delivered it and the keyboard focus was elsewhere.
        jwm.process_bar_commands(
            &mut backend,
            vec![(0, SharedCommand::toggle_tag(1 << 2, 1))],
        );
        assert_eq!(jwm.state.monitors[left].get_active_tags(), 1 << 4);
        assert_eq!(
            jwm.state.monitors[right].get_active_tags(),
            (1 << 7) | (1 << 2)
        );
        for &(key, original_tags) in &keys {
            assert_eq!(
                jwm.state.clients[key].state.tags, original_tags,
                "workspace selection must not retag applications"
            );
        }
        jwm.process_bar_commands(
            &mut backend,
            vec![(0, SharedCommand::toggle_tag(1 << 2, 1))],
        );
        assert_eq!(jwm.state.monitors[right].get_active_tags(), 1 << 7);
        // The ordinary IPC/key action keeps its existing client-tag meaning.
        jwm.toggletag(&mut backend, &WMArgEnum::UInt(1 << 1))
            .unwrap();
        assert_eq!(jwm.state.clients[keys[1].0].state.tags, (1 << 7) | (1 << 1));
        assert_eq!(jwm.state.monitors[right].get_active_tags(), 1 << 7);
    }

    /// The selection cannot be left on a monitor that just went behind an
    /// opaque shade: the keyboard would be typing into windows nobody can
    /// see. It moves to an unlocked output, and the direction keys step over
    /// the shade rather than landing on it.
    #[test]
    fn locking_the_monitor_in_use_moves_the_selection_off_it_and_keeps_it_off() {
        let (mut jwm, left, right) = jwm_with_two_monitors();
        let mut backend = RenderSpyBackend::new();

        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(-1)).unwrap();

        assert!(jwm.monitor_is_locked(0));
        assert_eq!(jwm.state.sel_mon, Some(right));

        // Both directions, because the ring is walked either way.
        for direction in [1, -1] {
            jwm.focusmon(&mut backend, &WMArgEnum::Int(direction))
                .unwrap();
            assert_eq!(
                jwm.state.sel_mon,
                Some(right),
                "focusmon {direction} must step over the shade"
            );
        }

        // And the shade itself reached the compositor, with the rectangle of
        // the output it covers.
        let shades = backend.monitor_shade_pushes.last().expect("a shade push");
        assert_eq!(shades.len(), 1);
        assert_eq!(
            (
                shades[0].num,
                shades[0].x,
                shades[0].width,
                shades[0].height
            ),
            (0, 0, 1920, 1080)
        );
        assert!(jwm.monitor_key_is_locked(left));
    }

    /// A panel drawn on the monitor going dark would end up under the shade:
    /// invisible, still holding the keyboard, and dismissible only by a key
    /// whose target the user cannot see.
    #[test]
    fn a_panel_on_the_monitor_being_locked_comes_down_with_it() {
        let (mut jwm, _left, _right) = jwm_with_two_monitors();
        let mut backend = RenderSpyBackend::new();

        jwm.control_center(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        assert!(jwm.features.system_ui.is_active());

        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(!jwm.features.system_ui.is_active());
        assert!(jwm.monitor_is_locked(0));
    }

    /// A shade over every output is a black session with an unlocked
    /// keyboard behind it — worse than either thing alone. The last unlocked
    /// monitor is refused, loudly, and the session lock is named in the
    /// refusal because it is what the user actually wants there.
    #[test]
    fn the_last_unlocked_monitor_is_refused() {
        let (mut jwm, _left, _right) = jwm_with_two_monitors();
        let mut backend = RenderSpyBackend::new();

        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(0)).unwrap();
        let refusal = jwm
            .lock_monitor(&mut backend, &WMArgEnum::Int(1))
            .expect_err("the last unlocked monitor must be refused");
        assert!(refusal.to_string().contains("lock_screen"));
        assert!(!jwm.monitor_is_locked(1));
    }

    #[test]
    fn a_single_output_session_is_refused() {
        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();

        assert!(jwm.lock_monitor(&mut backend, &WMArgEnum::Int(-1)).is_err());
        assert!(jwm.features.monitor_lock.is_empty());
    }

    /// Nothing draws a shade without a compositor, and a lock the user cannot
    /// see is a monitor they believe is covered and is not.
    #[test]
    fn a_monitor_is_never_locked_without_a_compositor_to_draw_the_shade() {
        let (mut jwm, _left, _right) = jwm_with_two_monitors();
        let mut backend = RenderSpyBackend::new();
        backend.compositor_enabled = false;

        assert!(jwm.lock_monitor(&mut backend, &WMArgEnum::Int(0)).is_err());
        assert!(jwm.features.monitor_lock.is_empty());
    }

    /// The same key both locks and asks: pressed on a monitor that is already
    /// locked it opens that monitor's password card, drawn on that monitor
    /// rather than over the whole desktop.
    #[test]
    fn the_lock_key_on_a_locked_monitor_asks_for_the_password_on_that_monitor() {
        let (mut jwm, _left, _right) = jwm_with_two_monitors();
        let mut backend = RenderSpyBackend::new();

        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(0)).unwrap();
        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(0)).unwrap();

        assert_eq!(jwm.features.system_ui.monitor_lock_target(), Some(0));
        assert!(jwm.features.system_ui.is_locked());
        // Not the session lock: the desktop around it is still in use, and
        // the card belongs to the output it would uncover.
        assert!(!jwm.features.system_ui.is_session_lock());
        let viewport = jwm.system_ui_viewport();
        assert_eq!(
            (viewport.x, viewport.y, viewport.width, viewport.height),
            (0, 0, 1920, 1080)
        );
        assert!(jwm.features.system_ui.overlay_text().contains("MONITOR 0"));
    }

    /// Backing out of the prompt is not an unlock: the card goes, the shade
    /// stays, and the keyboard goes back to the monitors that are not locked.
    /// (Which key does that, and when, is
    /// `escape_closes_an_idle_monitor_prompt_and_nothing_else`.)
    #[test]
    fn closing_a_monitor_prompt_leaves_the_shade_up() {
        let (mut jwm, _left, _right) = jwm_with_two_monitors();
        let mut backend = RenderSpyBackend::new();

        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(0)).unwrap();
        // No argument: the most recently locked monitor.
        jwm.unlock_monitor(&mut backend, &WMArgEnum::Int(-1))
            .unwrap();
        assert_eq!(jwm.features.system_ui.monitor_lock_target(), Some(0));
        assert!(jwm.features.system_ui.lock_is_idle());

        jwm.close_system_ui(&mut backend);
        assert!(!jwm.features.system_ui.is_active(), "the card is gone");
        assert!(jwm.monitor_is_locked(0), "the shade is not");
        assert_eq!(
            backend
                .monitor_shade_pushes
                .last()
                .expect("a shade push")
                .len(),
            1
        );
    }

    /// The session lock outranks a monitor's unlock prompt and takes the
    /// screen from it — otherwise a prompt left up would keep the idle timer
    /// from ever locking the session. The shade it was asking about stays.
    #[test]
    fn the_session_lock_takes_over_a_monitor_prompt_and_leaves_the_shade() {
        let (mut jwm, _left, _right) = jwm_with_two_monitors();
        let mut backend = RenderSpyBackend::new();

        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(0)).unwrap();
        jwm.unlock_monitor(&mut backend, &WMArgEnum::Int(0))
            .unwrap();

        jwm.lock_screen(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(jwm.features.system_ui.is_session_lock());
        assert_eq!(jwm.features.system_ui.monitor_lock_target(), None);
        assert!(jwm.monitor_is_locked(0));
        // The session card owns every output again, shade or no shade.
        let viewport = jwm.system_ui_viewport();
        assert_eq!((viewport.width, viewport.height), (3840, 1080));
    }

    /// The authenticated unlock takes one shade off and leaves the others.
    #[test]
    fn lifting_one_lock_leaves_the_others_and_re_pushes_what_is_left() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        for (num, x) in [(0, 0), (1, 1920), (2, 3840)] {
            let mut monitor = jwm.createmon(true);
            monitor.num = num;
            monitor.geometry.m_x = x;
            monitor.geometry.m_w = 1920;
            monitor.geometry.m_h = 1080;
            let key = jwm.insert_monitor(monitor);
            if num == 2 {
                jwm.state.sel_mon = Some(key);
            }
        }
        jwm.s_w = 5760;
        jwm.s_h = 1080;

        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(0)).unwrap();
        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(1)).unwrap();

        assert!(jwm.lift_monitor_lock(&mut backend, 0));
        assert!(!jwm.lift_monitor_lock(&mut backend, 0), "already lifted");
        assert!(!jwm.monitor_is_locked(0));
        assert!(jwm.monitor_is_locked(1));

        let shades = backend.monitor_shade_pushes.last().expect("a shade push");
        assert_eq!(shades.len(), 1);
        assert_eq!(shades[0].num, 1);
    }

    /// The shade carries no input region, so without this a press over it
    /// would be delivered to whichever window is invisible underneath.
    #[test]
    fn a_press_over_a_shade_is_swallowed() {
        let (mut jwm, _left, _right) = jwm_with_two_monitors();
        let mut backend = RenderSpyBackend::new();

        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(0)).unwrap();

        assert!(jwm.point_is_locked(10.0, 10.0));
        assert!(!jwm.point_is_locked(1920.0, 10.0));

        jwm.last_mouse_root = (10.0, 10.0);
        jwm.on_button_press_internal(
            &mut backend,
            HitTarget::Background { output: None },
            0,
            1,
            0,
        )
        .unwrap();
        assert_eq!(
            jwm.state.sel_mon,
            Some(_right),
            "a click behind the shade must not move the selection"
        );
    }

    /// Unplugging the one unlocked output would otherwise leave a desktop
    /// shaded end to end — and nowhere to draw the prompt that would lift any
    /// of it. The invariant survives the display change: the oldest lock
    /// gives way, and the selection follows it onto the clear screen.
    #[test]
    fn a_display_change_never_leaves_every_monitor_shaded() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let mut keys = Vec::new();
        for (num, x) in [(0, 0), (1, 1920), (2, 3840)] {
            let mut monitor = jwm.createmon(true);
            monitor.num = num;
            monitor.geometry.m_x = x;
            monitor.geometry.m_w = 1920;
            monitor.geometry.m_h = 1080;
            keys.push(jwm.insert_monitor(monitor));
        }
        jwm.state.sel_mon = keys.last().copied();
        jwm.s_w = 5760;
        jwm.s_h = 1080;

        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(0)).unwrap();
        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(1)).unwrap();

        // The unlocked output goes away, and the pointer leaves the selection
        // on one of the shaded ones — what `updategeom` does before it prunes.
        let gone = keys[2];
        jwm.state.monitor_order.retain(|&key| key != gone);
        jwm.state.monitors.remove(gone);
        jwm.state.sel_mon = Some(keys[1]);

        jwm.prune_monitor_locks(&mut backend);

        assert!(!jwm.monitor_is_locked(0), "the oldest lock gives way");
        assert!(jwm.monitor_is_locked(1), "the newest one is kept");
        assert_eq!(
            jwm.state.sel_mon,
            Some(keys[0]),
            "the selection must end up on a monitor that is not shaded"
        );
        assert_eq!(
            backend
                .monitor_shade_pushes
                .last()
                .expect("a shade push")
                .len(),
            1
        );
    }

    /// One key, both directions. The selection can never be on a locked
    /// monitor, so "the monitor I am on" follows the pointer once it is over
    /// a shade — the only place the two can disagree — and the key that put
    /// the shade up asks for the password that lifts it.
    #[test]
    fn the_lock_key_follows_the_pointer_onto_a_shade_and_asks_there() {
        let (mut jwm, _left, right) = jwm_with_two_monitors();
        let mut backend = RenderSpyBackend::new();

        // Pointer on the left monitor, which is also the selected one.
        *backend.input_ops.pointer.lock().unwrap() = (40.0, 40.0);
        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(-1)).unwrap();
        assert!(jwm.monitor_is_locked(0));
        assert_eq!(jwm.state.sel_mon, Some(right), "the selection moved off it");

        // The pointer is still over the shade. The same key now asks for the
        // password that lifts it, on that monitor.
        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(-1)).unwrap();
        assert_eq!(jwm.features.system_ui.monitor_lock_target(), Some(0));
        assert!(jwm.monitor_is_locked(0), "asking is not unlocking");
        let viewport = jwm.system_ui_viewport();
        assert_eq!(
            (viewport.x, viewport.width),
            (0, 1920),
            "the card belongs to the monitor under the pointer"
        );
    }

    /// Off the shade the key means what it always meant: lock the monitor in
    /// use. The pointer only overrides the selection where a shade is.
    #[test]
    fn the_lock_key_off_a_shade_still_means_the_monitor_in_use() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let mut keys = Vec::new();
        for num in 0..3 {
            let mut monitor = jwm.createmon(true);
            monitor.num = num;
            monitor.geometry.m_x = num * 1920;
            monitor.geometry.m_w = 1920;
            monitor.geometry.m_h = 1080;
            keys.push(jwm.insert_monitor(monitor));
        }
        jwm.state.sel_mon = Some(keys[0]);
        jwm.s_w = 5760;
        jwm.s_h = 1080;

        *backend.input_ops.pointer.lock().unwrap() = (40.0, 40.0);
        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(-1)).unwrap();
        assert!(jwm.monitor_is_locked(0));

        // Pointer moved onto the middle monitor, which is not shaded: the
        // key locks that one rather than reaching back for the shade.
        jwm.state.sel_mon = Some(keys[1]);
        *backend.input_ops.pointer.lock().unwrap() = (1960.0, 40.0);
        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(-1)).unwrap();
        assert!(jwm.monitor_is_locked(1));
        assert!(
            !jwm.features.system_ui.is_active(),
            "locking a second monitor is not a prompt"
        );
    }

    /// The control center is the feature's discoverable route, and the one
    /// that needs no pointer: it opens on an unlocked monitor — the selection
    /// is never on a shaded one — and carries both directions as rows.
    #[test]
    fn the_control_center_locks_this_monitor_and_goes_down_with_it() {
        use crate::backend::common_define::keys;
        use crate::jwm::features::ControlKind;

        let (mut jwm, _left, right) = jwm_with_two_monitors();
        let mut backend = RenderSpyBackend::new();

        jwm.control_center(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        // The growing Hub is scrollable. Select the action as a user would,
        // then verify its visible row, rather than assuming every session
        // action fits in the first viewport above the Music/Video entries.
        jwm.features
            .system_ui
            .restore_control_selection_kind(Some(ControlKind::LockMonitor), 0);
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::LockMonitor)
        );
        assert!(
            jwm.features
                .system_ui
                .overlay_text()
                .contains("Lock This Monitor")
        );

        jwm.handle_control_center_key(
            &mut backend,
            ControlKind::LockMonitor,
            keys::KEY_Return,
            Mods::empty(),
        );

        assert!(jwm.monitor_is_locked(0));
        assert_eq!(jwm.state.sel_mon, Some(right));
        // The panel was drawn on the monitor that just went dark, so it
        // cannot be left standing under the shade.
        assert!(!jwm.features.system_ui.is_active());
    }

    #[test]
    fn the_control_center_row_asks_for_a_locked_monitors_password() {
        use crate::backend::common_define::keys;
        use crate::jwm::features::ControlKind;

        let (mut jwm, _left, _right) = jwm_with_two_monitors();
        let mut backend = RenderSpyBackend::new();

        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(0)).unwrap();
        jwm.control_center(&mut backend, &WMArgEnum::Int(0))
            .unwrap();

        jwm.features
            .system_ui
            .restore_control_selection_kind(Some(ControlKind::UnlockMonitor), 0);
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::UnlockMonitor)
        );

        let text = jwm.features.system_ui.overlay_text();
        assert!(text.contains("Unlock Monitor 0"), "{text}");
        assert!(
            !text.contains("Lock This Monitor"),
            "the other monitor is the last unlocked one: {text}"
        );

        jwm.handle_control_center_key(
            &mut backend,
            ControlKind::UnlockMonitor,
            keys::KEY_Return,
            Mods::empty(),
        );

        assert_eq!(jwm.features.system_ui.monitor_lock_target(), Some(0));
        assert!(jwm.monitor_is_locked(0), "asking is not unlocking");
    }

    /// The row's presence and the action's refusal are the same question
    /// asked twice. A row the action would refuse is a dead row; a refusal
    /// with no row is a feature the user cannot find.
    #[test]
    fn the_control_center_row_agrees_with_what_the_lock_action_allows() {
        for monitors in 1..=3 {
            let mut jwm = empty_jwm();
            let mut backend = RenderSpyBackend::new();
            for num in 0..monitors {
                let mut monitor = jwm.createmon(true);
                monitor.num = num;
                monitor.geometry.m_x = num * 1920;
                monitor.geometry.m_w = 1920;
                monitor.geometry.m_h = 1080;
                let key = jwm.insert_monitor(monitor);
                if num == 0 {
                    jwm.state.sel_mon = Some(key);
                }
            }
            jwm.s_w = monitors * 1920;
            jwm.s_h = 1080;

            // Lock the monitor in use until the action says no; the row must
            // have said the same thing every time.
            loop {
                // The row is about locking a *new* monitor, so the action has
                // to be asked the same question: with the pointer on the
                // monitor in use, never parked on a shade, where a negative
                // argument means "ask to unlock this one" instead.
                if let Some(rect) = jwm
                    .state
                    .sel_mon
                    .and_then(|key| jwm.state.monitors.get(key))
                    .map(|monitor| monitor.geometry.clone())
                {
                    *backend.input_ops.pointer.lock().unwrap() =
                        (f64::from(rect.m_x) + 8.0, f64::from(rect.m_y) + 8.0);
                }
                let offered = jwm.can_lock_another_monitor();
                let locked = jwm.lock_monitor(&mut backend, &WMArgEnum::Int(-1)).is_ok();
                assert_eq!(
                    offered,
                    locked,
                    "with {monitors} monitors and {} locked, the row and the action disagreed",
                    jwm.features.monitor_lock.len()
                );
                if !locked {
                    break;
                }
            }
        }
    }

    /// The shade hides a monitor's windows from the room, so the lists that
    /// could put them back on an unlocked screen drop them too — and they
    /// would be dead rows regardless, since focus refuses to land there.
    #[test]
    fn a_locked_monitors_windows_leave_the_lists_that_would_show_them() {
        use crate::core::models::WMClient;

        let (mut jwm, left, right) = jwm_with_two_monitors();
        let mut backend = RenderSpyBackend::new();

        for (raw, monitor) in [(0x401_u64, left), (0x402, right)] {
            let mut client = WMClient::new(WindowId::from_raw(raw));
            client.mon = Some(monitor);
            client.state.tags = 0b01;
            client.name = format!("window-{raw:x}");
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, monitor);
        }

        assert_eq!(jwm.window_switcher_snapshot().len(), 2);
        assert_eq!(jwm.launcher_window_snapshot().len(), 2);

        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(0)).unwrap();

        let switcher = jwm.window_switcher_snapshot();
        assert_eq!(switcher.len(), 1);
        assert_eq!(switcher[0].monitor, 1);
        let launcher = jwm.launcher_window_snapshot();
        assert_eq!(launcher.len(), 1);
        assert_eq!(launcher[0].monitor, 1);

        // And they come back with the shade.
        assert!(jwm.lift_monitor_lock(&mut backend, 0));
        assert_eq!(jwm.window_switcher_snapshot().len(), 2);
        assert_eq!(jwm.launcher_window_snapshot().len(), 2);
    }

    /// Handing the compositor back would uncover the monitors it is shading.
    #[test]
    fn the_compositor_cannot_be_switched_off_under_a_shade() {
        let (mut jwm, _left, _right) = jwm_with_two_monitors();
        let mut backend = RenderSpyBackend::new();

        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(
            jwm.togglecompositor(&mut backend, &WMArgEnum::Int(0))
                .is_err()
        );
        assert!(backend.compositor_enabled);
    }

    #[test]
    fn the_lock_action_never_unlocks() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();

        jwm.lock_screen(&mut backend, &WMArgEnum::Int(0)).unwrap();
        jwm.lock_screen(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(jwm.features.system_ui.is_locked());
    }

    #[test]
    fn persistent_compositor_stays_enabled_after_system_ui_closes() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();

        jwm.lock_screen(&mut backend, &WMArgEnum::Int(0)).unwrap();
        jwm.close_system_ui(&mut backend);

        assert!(backend.compositor_enabled);
        assert!(backend.compositor_transitions.is_empty());
    }

    #[test]
    fn unavailable_compositor_never_enters_an_invisible_lock_state() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        backend.compositor_enabled = false;
        backend.compositor_supported = false;

        let error = jwm
            .lock_screen(&mut backend, &WMArgEnum::Int(0))
            .unwrap_err()
            .to_string();

        assert!(error.contains("could not start compositor"));
        assert!(!jwm.features.system_ui.is_active());
        assert!(!jwm.features.system_ui_temporary_compositor);
        assert!(!backend.compositor_enabled);
    }

    #[test]
    fn failed_direct_compositor_enable_is_reported_to_the_caller() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        backend.compositor_enabled = false;
        backend.compositor_supported = false;

        let error = jwm
            .togglecompositor(&mut backend, &WMArgEnum::Int(0))
            .expect_err("the IPC action must not acknowledge a failed renderer start");

        assert!(error.to_string().contains("without reaching enabled state"));
        assert!(!backend.compositor_enabled);
        assert_eq!(backend.compositor_transitions, [true]);
        assert_eq!(jwm.features.compositor_transition.attempts, 1);
        assert_eq!(
            jwm.features.compositor_transition.last_requested_active,
            Some(true)
        );
        assert_eq!(jwm.features.compositor_transition.last_success, Some(false));
        assert!(
            jwm.features
                .compositor_transition
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("without reaching enabled state"))
        );
    }

    #[test]
    fn compositor_only_visual_modes_cannot_enter_in_native_mode() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        backend.compositor_enabled = false;

        assert!(
            jwm.toggle_debug_hud(&mut backend, &WMArgEnum::Int(0))
                .is_err()
        );
        assert!(
            jwm.toggle_magnifier(&mut backend, &WMArgEnum::Int(0))
                .is_err()
        );
        assert!(!jwm.debug_hud_on);
        assert!(!jwm.features.magnifier.enabled);
    }

    #[test]
    fn compositor_disable_is_deferred_while_lock_screen_is_modal() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        jwm.features.system_ui = crate::jwm::features::SystemUiState::lock();

        jwm.togglecompositor(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        assert!(backend.compositor_enabled);
        assert!(jwm.features.system_ui_temporary_compositor);

        jwm.close_system_ui(&mut backend);
        assert!(!backend.compositor_enabled);
        assert_eq!(backend.compositor_transitions, [false]);
    }

    #[test]
    fn x11_compositor_transition_swaps_native_borders_and_replays_window_state() {
        let (mut jwm, _client, window) = jwm_with_transition_client();
        let mut backend = RenderSpyBackend::new();
        backend.x11_client_list = true;

        jwm.togglecompositor(&mut backend, &WMArgEnum::Int(0))
            .unwrap();

        assert!(!backend.compositor_enabled);
        assert_eq!(backend.compositor_transitions, [false]);
        assert_eq!(jwm.features.compositor_transition.attempts, 1);
        assert_eq!(
            jwm.features.compositor_transition.last_requested_active,
            Some(false)
        );
        assert_eq!(jwm.features.compositor_transition.last_success, Some(true));
        assert_eq!(
            *backend
                .window_ops
                .decoration_styles
                .lock()
                .expect("decoration styles lock"),
            // Stage before removing the overlay, then refresh after applying
            // native colour schemes. Both writes must keep native borders.
            [(window, 6, Pixel(0)), (window, 6, Pixel(0))]
        );

        jwm.togglecompositor(&mut backend, &WMArgEnum::Int(0))
            .unwrap();

        assert!(backend.compositor_enabled);
        assert_eq!(backend.compositor_transitions, [false, true]);
        assert_eq!(
            *backend
                .window_ops
                .decoration_styles
                .lock()
                .expect("decoration styles lock"),
            [
                (window, 6, Pixel(0)),
                (window, 6, Pixel(0)),
                (window, 0, Pixel(0))
            ]
        );
        assert_eq!(backend.compositor_urgency, [(window, true)]);
        assert_eq!(backend.compositor_pip_updates, [(window, true)]);
        assert_eq!(backend.compositor_config_applies, 1);
        assert_eq!(backend.compositor_monitor_updates, 1);
        assert_eq!(jwm.features.compositor_transition.attempts, 2);
        assert_eq!(
            jwm.features.compositor_transition.last_requested_active,
            Some(true)
        );
        assert_eq!(jwm.features.compositor_transition.last_success, Some(true));
        assert!(
            jwm.features
                .compositor_transition
                .last_attempt_unix_ms
                .is_some()
        );
        assert_eq!(jwm.features.compositor_transition.last_error, None);
    }

    #[test]
    fn x11_compositor_transition_hands_animation_geometry_to_native_and_back() {
        use crate::core::animation::{AnimationKind, ClientAnimation, Easing};
        use crate::core::types::Rect;

        let (mut jwm, client, window) = jwm_with_transition_client();
        let mut backend = RenderSpyBackend::new();
        backend.x11_client_list = true;
        let from = Rect::new(20, 40, 300, 240);
        let target = Rect::new(300, 200, 900, 600);
        jwm.animations.active.insert(
            client,
            ClientAnimation {
                from,
                to: target,
                started_at: std::time::Instant::now() - std::time::Duration::from_secs(30),
                duration: std::time::Duration::from_secs(120),
                easing: Easing::Linear,
                kind: AnimationKind::Layout,
            },
        );

        jwm.togglecompositor(&mut backend, &WMArgEnum::Int(0))
            .unwrap();

        let native = backend.window_ops.get_geometry(window).unwrap();
        assert!(native.x > from.x && native.x < target.x);
        assert!(native.y > from.y && native.y < target.y);
        assert!(native.w > from.w as u32 && native.w < target.w as u32);
        assert!(native.h > from.h as u32 && native.h < target.h as u32);
        assert_eq!(native.border, 6);

        jwm.togglecompositor(&mut backend, &WMArgEnum::Int(0))
            .unwrap();

        let composited = backend.window_ops.get_geometry(window).unwrap();
        assert_eq!(composited.x, target.x);
        assert_eq!(composited.y, target.y);
        assert_eq!(composited.w, target.w as u32);
        assert_eq!(composited.h, target.h as u32);
        assert_eq!(composited.border, 0);
    }

    #[test]
    fn failed_native_presentation_staging_attempts_every_client_and_rolls_back() {
        use crate::core::models::WMClient;

        let (mut jwm, _first, first_window) = jwm_with_transition_client();
        let second_window = WindowId::from_raw(0xc011_005f);
        let mut second = WMClient::new(second_window);
        second.geometry.border_w = 4;
        jwm.insert_client(second);

        let mut backend = RenderSpyBackend::new();
        backend.x11_client_list = true;
        backend
            .window_ops
            .fail_decoration_once
            .store(true, AtomicOrdering::Relaxed);

        let error = jwm
            .togglecompositor(&mut backend, &WMArgEnum::Int(0))
            .expect_err("partial native staging must abort and report the transition");

        assert!(error.to_string().contains("decoration failure"));
        assert!(backend.compositor_enabled);
        assert!(backend.compositor_transitions.is_empty());
        let attempts = backend
            .window_ops
            .decoration_styles
            .lock()
            .expect("decoration styles lock");
        for (window, native_border) in [(first_window, 6), (second_window, 4)] {
            assert!(attempts.contains(&(window, native_border, Pixel(0))));
            assert!(
                attempts.contains(&(window, 0, Pixel(0))),
                "rollback must restore the composited border for {window:?}"
            );
        }
    }

    #[test]
    fn compositor_enable_presentation_failure_is_reported_after_reconciling_later_clients() {
        use crate::core::models::WMClient;

        let (mut jwm, _first, first_window) = jwm_with_transition_client();
        let second_window = WindowId::from_raw(0xc011_0060);
        let mut second = WMClient::new(second_window);
        second.geometry.border_w = 4;
        jwm.insert_client(second);

        let mut backend = RenderSpyBackend::new();
        backend.compositor_enabled = false;
        backend.x11_client_list = true;
        backend
            .window_ops
            .fail_decoration_once
            .store(true, AtomicOrdering::Relaxed);

        let error = jwm
            .togglecompositor(&mut backend, &WMArgEnum::Int(0))
            .expect_err("a partially reconciled enable must not be acknowledged as successful");

        assert!(backend.compositor_enabled);
        assert_eq!(backend.compositor_transitions, [true]);
        assert!(error.to_string().contains("decoration failure"));
        assert_eq!(jwm.features.compositor_transition.attempts, 1);
        assert_eq!(
            jwm.features.compositor_transition.last_requested_active,
            Some(true)
        );
        assert_eq!(jwm.features.compositor_transition.last_success, Some(false));
        assert!(
            jwm.features
                .compositor_transition
                .last_error
                .as_deref()
                .is_some_and(|error| {
                    error.contains("compositor is enabled") && error.contains("decoration failure")
                })
        );
        // The backend already reached ON before the client presentation error.
        // Keep it usable by replaying runtime state even though the caller sees
        // the partial failure.
        assert_eq!(backend.compositor_config_applies, 1);
        assert_eq!(backend.compositor_monitor_updates, 1);
        let attempts = backend
            .window_ops
            .decoration_styles
            .lock()
            .expect("decoration styles lock");
        assert!(attempts.contains(&(first_window, 0, Pixel(0))));
        assert!(attempts.contains(&(second_window, 0, Pixel(0))));
    }

    #[test]
    fn compositor_enable_reapplies_an_existing_idle_dim() {
        let mut jwm = empty_jwm();
        let settings = crate::jwm::features::idle::IdleSettings::from_secs(1, 0.25, 0, 0, false);
        let actions = jwm.idle.poll(
            &settings,
            std::time::Duration::from_secs(2),
            false,
            false,
            std::time::Instant::now(),
        );
        assert!(
            actions
                .iter()
                .any(|action| matches!(action, crate::jwm::features::idle::IdleAction::Dim(_)))
        );

        let mut backend = RenderSpyBackend::new();
        backend.compositor_enabled = false;
        jwm.togglecompositor(&mut backend, &WMArgEnum::Int(0))
            .unwrap();

        assert!(backend.compositor_enabled);
        assert_eq!(backend.compositor_brightness.len(), 1);
        assert!(backend.compositor_brightness[0] < 1.0);
    }

    #[test]
    fn compositor_disable_closes_overview_and_expose_and_releases_their_grabs() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let root = backend.root_window().expect("test backend root");

        jwm.features.overview.active = true;
        backend.key_ops.grab_keyboard(root).unwrap();
        jwm.apply_expose_action(
            &mut backend,
            crate::jwm::features::ExposeAction::Enter {
                windows: vec![(WindowId::from_raw(0xe001), 10, 10, 640, 480, String::new())],
            },
        )
        .unwrap();
        assert_eq!(
            backend.key_ops.keyboard_grabs.load(AtomicOrdering::Relaxed),
            2
        );
        assert_eq!(
            backend
                .input_ops
                .pointer_grabs
                .load(AtomicOrdering::Relaxed),
            1
        );

        jwm.togglecompositor(&mut backend, &WMArgEnum::Int(0))
            .unwrap();

        assert!(!jwm.features.overview.active);
        assert!(!jwm.features.expose_active);
        assert_eq!(
            backend
                .key_ops
                .keyboard_ungrabs
                .load(AtomicOrdering::Relaxed),
            2
        );
        assert_eq!(
            backend
                .input_ops
                .pointer_ungrabs
                .load(AtomicOrdering::Relaxed),
            1
        );
        assert!(!backend.compositor_enabled);
    }

    #[test]
    fn compositor_disable_parks_hidden_clients_before_backend_teardown() {
        let (mut jwm, _target, _target_window) = jwm_with_hidden_activation_target();
        let mut backend = RenderSpyBackend::new();
        backend.x11_client_list = true;

        jwm.togglecompositor(&mut backend, &WMArgEnum::Int(0))
            .unwrap();

        assert!(!backend.compositor_enabled);
        assert_eq!(backend.compositor_transitions, [false]);
        assert_eq!(
            *backend
                .window_ops
                .compositor_disable_trace
                .lock()
                .expect("compositor disable trace lock"),
            ["park", "disable"]
        );
    }

    #[test]
    fn failed_hidden_client_parking_prevents_backend_compositor_disable() {
        let (mut jwm, _target, _target_window) = jwm_with_hidden_activation_target();
        let mut backend = RenderSpyBackend::new();
        backend.x11_client_list = true;
        backend
            .window_ops
            .fail_configure
            .store(true, AtomicOrdering::Relaxed);

        let error = jwm
            .togglecompositor(&mut backend, &WMArgEnum::Int(0))
            .expect_err("a failed parking barrier must be visible to IPC callers");

        assert!(backend.compositor_enabled);
        assert!(backend.compositor_transitions.is_empty());
        assert!(error.to_string().contains("parking failure"));
        assert_eq!(
            *backend
                .window_ops
                .compositor_disable_trace
                .lock()
                .expect("compositor disable trace lock"),
            ["park"]
        );
    }

    #[test]
    fn failed_parking_barrier_preserves_active_compositor_modes() {
        let (mut jwm, _target, _target_window) = jwm_with_hidden_activation_target();
        let mut backend = RenderSpyBackend::new();
        backend.x11_client_list = true;
        jwm.features.overview.active = true;
        jwm.apply_expose_action(
            &mut backend,
            crate::jwm::features::ExposeAction::Enter {
                windows: vec![(WindowId::from_raw(0xe002), 20, 20, 500, 400, String::new())],
            },
        )
        .unwrap();
        backend
            .window_ops
            .fail_configure
            .store(true, AtomicOrdering::Relaxed);

        jwm.togglecompositor(&mut backend, &WMArgEnum::Int(0))
            .expect_err("parking failure must keep the compositor and its modes intact");

        assert!(backend.compositor_enabled);
        assert!(jwm.features.overview.active);
        assert!(jwm.features.expose_active);
        assert_eq!(
            backend
                .key_ops
                .keyboard_ungrabs
                .load(AtomicOrdering::Relaxed),
            0
        );
        assert_eq!(
            backend
                .input_ops
                .pointer_ungrabs
                .load(AtomicOrdering::Relaxed),
            0
        );
    }

    #[test]
    fn far_left_topology_repark_retries_without_busy_loop_and_converges() {
        let (mut jwm, target, target_window) = jwm_with_hidden_activation_target();
        let original_order = jwm.state.clients[target].state.minimized_order;
        let original_restore = jwm.state.clients[target].geometry.hidden_restore_rect;
        let mut backend = RenderSpyBackend::new();
        backend.x11_client_list = true;
        // Settle the independent config-poll deadline so the assertions below
        // isolate the hidden-park scheduler's wakeup behavior.
        let settled_at = std::time::Instant::now();
        jwm.poll_config_reload(&mut backend, settled_at);
        jwm.last_battery_poll = Some(settled_at);
        jwm.last_idle_poll = Some(settled_at);
        jwm.last_ping_time = Some(settled_at);
        jwm.features.resource_sampler.defer_for_test(settled_at);
        // The default shared shell also owns startup maintenance. Keep that
        // independent deadline in the future without spawning a host, so the
        // needs_tick assertions below measure only the repark retry policy.
        jwm.desktop_shell.defer_for_test(settled_at);
        backend
            .window_ops
            .fail_position
            .store(true, AtomicOrdering::Relaxed);

        jwm.add_monitor(output_info(99, -4000));
        for monitor_id in jwm
            .state
            .monitors
            .values()
            .map(|monitor| monitor.num)
            .collect::<Vec<_>>()
        {
            jwm.secondary_bar_retry_after
                .insert(monitor_id, settled_at + std::time::Duration::from_secs(5));
        }
        jwm.repark_all_hidden_clients(&mut backend);

        assert!(jwm.has_hidden_client_park_retry(target));
        jwm.defer_hidden_client_park_retry_for_test(target, std::time::Duration::from_secs(1));
        assert_eq!(
            backend
                .window_ops
                .geometry
                .lock()
                .expect("map restore geometry lock")
                .x,
            120,
            "the injected first failure must leave the server geometry stale"
        );
        assert!(
            !<Jwm as EventHandler>::needs_tick(&jwm),
            "a future retry deadline must not force a 1ms X11 poll loop"
        );
        assert!(
            <Jwm as EventHandler>::next_wakeup(&jwm).is_some_and(|delay| !delay.is_zero()),
            "the event loop must receive the future retry deadline"
        );

        backend
            .window_ops
            .fail_configure
            .store(true, AtomicOrdering::Relaxed);
        jwm.force_hidden_client_park_retry_due(target);
        assert!(<Jwm as EventHandler>::needs_tick(&jwm));
        assert_eq!(
            <Jwm as EventHandler>::next_wakeup(&jwm),
            Some(std::time::Duration::ZERO)
        );
        jwm.tick_hidden_client_park_retries(&mut backend, std::time::Instant::now());

        assert!(jwm.has_hidden_client_park_retry(target));
        assert!(
            !<Jwm as EventHandler>::needs_tick(&jwm),
            "a failed due attempt must back off instead of remaining due"
        );
        assert!(<Jwm as EventHandler>::next_wakeup(&jwm).is_some_and(|delay| !delay.is_zero()));

        backend
            .window_ops
            .fail_configure
            .store(false, AtomicOrdering::Relaxed);
        jwm.force_hidden_client_park_retry_due(target);
        jwm.tick_hidden_client_park_retries(&mut backend, std::time::Instant::now());

        assert!(!jwm.has_hidden_client_park_retry(target));
        let geometry = *backend
            .window_ops
            .geometry
            .lock()
            .expect("map restore geometry lock");
        assert!(
            geometry
                .x
                .saturating_add(i32::try_from(geometry.w).unwrap_or(i32::MAX))
                <= jwm.desktop_left_edge(),
            "the successful retry must read back a fully parked current-topology geometry"
        );
        let client = &jwm.state.clients[target];
        assert!(client.state.is_hidden);
        assert_eq!(client.state.minimized_order, original_order);
        assert_eq!(client.geometry.hidden_restore_rect, original_restore);
        assert!(backend.compositor_minimized_updates.is_empty());
        assert_eq!(target_window, client.win);
    }

    #[test]
    fn failed_temporary_compositor_release_keeps_the_lease_retryable() {
        let (mut jwm, _target, _target_window) = jwm_with_hidden_activation_target();
        let mut backend = RenderSpyBackend::new();
        backend.x11_client_list = true;
        backend
            .window_ops
            .fail_configure
            .store(true, AtomicOrdering::Relaxed);
        jwm.features.system_ui_temporary_compositor = true;

        jwm.close_system_ui(&mut backend);

        assert!(backend.compositor_enabled);
        assert!(jwm.features.system_ui_temporary_compositor);
        assert!(backend.compositor_transitions.is_empty());
    }

    #[test]
    fn refused_temporary_compositor_release_does_not_drop_the_lease_flag() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        backend.compositor_supported = false;
        jwm.features.system_ui_temporary_compositor = true;

        jwm.close_system_ui(&mut backend);

        assert!(backend.compositor_enabled);
        assert!(jwm.features.system_ui_temporary_compositor);
        assert_eq!(backend.compositor_transitions, [false]);
    }

    /// A window manager with one empty monitor on a 1920x1080 screen, which is
    /// the least the layout picker needs to have something to switch.
    fn jwm_with_monitor() -> Jwm {
        use crate::core::models::{Pertag, WMMonitor};

        let mut jwm = empty_jwm();
        let mut monitor = WMMonitor::new();
        monitor.pertag = Some(Pertag::new(true, CONFIG.load().tags_length()));
        let key = jwm.state.monitors.insert(monitor);
        jwm.state.monitor_order.push(key);
        jwm.state.sel_mon = Some(key);
        jwm.s_w = 1920;
        jwm.s_h = 1080;
        jwm
    }

    fn solar_input_fixture() -> (Jwm, RenderSpyBackend) {
        let mut jwm = jwm_with_monitor();
        let mon = jwm
            .state
            .monitors
            .get_mut(jwm.state.sel_mon.unwrap())
            .unwrap();
        mon.geometry.m_w = 1920;
        mon.geometry.m_h = 1080;
        let mut backend = RenderSpyBackend::new();
        backend.solar_ready = true;
        backend
            .input_ops
            .solar_query_enabled
            .store(true, AtomicOrdering::Relaxed);
        *backend.input_ops.pointer.lock().unwrap() = (800.0, 500.0);
        backend
            .input_ops
            .solar_button_mask
            .store(1 << 8, AtomicOrdering::Relaxed);
        jwm.last_mouse_root = (800.0, 500.0);
        (jwm, backend)
    }

    fn astronomy_input_fixture() -> (Jwm, RenderSpyBackend) {
        let (mut jwm, mut backend) = solar_input_fixture();
        backend.solar_ready = false;
        backend.astronomy_ready = true;
        jwm.last_mouse_root = (800.0, 500.0);
        (jwm, backend)
    }

    fn astronomy_motion(jwm: &mut Jwm, backend: &mut RenderSpyBackend, x: f64, y: f64) {
        jwm.handle_event(
            backend,
            BackendEvent::MotionNotify {
                target: HitTarget::Background { output: None },
                root_x: x,
                root_y: y,
                time: 1010,
            },
        )
        .unwrap();
    }

    fn desktop_press(jwm: &mut Jwm, backend: &mut RenderSpyBackend, detail: u8, x: f64) {
        jwm.handle_event(
            backend,
            BackendEvent::ButtonPress {
                target: HitTarget::Background { output: None },
                state: 0,
                detail,
                time: 1000,
                root_x: x,
                root_y: 500.0,
            },
        )
        .unwrap();
    }

    #[test]
    fn celestial_tour_hides_only_its_output_without_saving_a_tag_preference() {
        let (mut jwm, left, right) = jwm_with_two_monitors();
        let mut backend = RenderSpyBackend::new();
        jwm.state.sel_mon = Some(right);
        desktop_press(&mut jwm, &mut backend, 2, 2400.);
        assert!(jwm.monitor_shows_status_bar(right), "no live wallpaper");
        backend.astronomy_ready = true;
        for preference in [true, false] {
            let tags = jwm.state.monitors[right].pertag.as_mut().unwrap();
            tags.show_bars[tags.cur_tag] = preference;
            let saved = tags.show_bars.clone();
            desktop_press(&mut jwm, &mut backend, 2, 2400.);
            assert!(backend.celestial_touring);
            assert!(jwm.monitor_shows_status_bar(left));
            let info = jwm.query_show_bar_for_monitor(&backend, right);
            assert_eq!(info["show_bar"], preference);
            assert_eq!(info["bar_visible"], false);
            assert_eq!(
                jwm.desktop_shell_snapshot_json(&backend)["outputs"][1]["visible"],
                false
            );
            desktop_press(&mut jwm, &mut backend, 2, 2400.);
            assert!(!backend.celestial_touring);
            assert_eq!(jwm.monitor_shows_status_bar(right), preference);
            assert_eq!(
                jwm.state.monitors[right].pertag.as_ref().unwrap().show_bars,
                saved
            );
            assert!(jwm.layout_persist_dirty.is_none());
        }
    }

    #[test]
    fn celestial_tour_routes_edge_wheel_and_side_buttons_without_stealing_zoom_or_drag() {
        let (mut jwm, _, right) = jwm_with_two_monitors();
        jwm.state.sel_mon = Some(right);
        let mut backend = RenderSpyBackend::new();
        backend.solar_ready = true;
        desktop_press(&mut jwm, &mut backend, 9, 2500.);
        desktop_press(&mut jwm, &mut backend, 4, 1921.);
        desktop_press(&mut jwm, &mut backend, 2, 2500.);
        desktop_press(&mut jwm, &mut backend, 4, 2035.);
        desktop_press(&mut jwm, &mut backend, 5, 3725.);
        desktop_press(&mut jwm, &mut backend, 4, 2036.);
        desktop_press(&mut jwm, &mut backend, 5, 3724.);
        desktop_press(&mut jwm, &mut backend, 8, 2550.);
        desktop_press(&mut jwm, &mut backend, 9, 2600.);
        desktop_press(&mut jwm, &mut backend, 3, 2400.);
        desktop_press(&mut jwm, &mut backend, 1, 2000.);
        desktop_press(&mut jwm, &mut backend, 9, 2000.);
        desktop_press(&mut jwm, &mut backend, 2, 2000.);
        assert!(backend.celestial_touring && jwm.wallpaper_drag.is_some());
        capture_release(&mut jwm, &mut backend, 2000., 500.);
        assert_eq!(backend.solar_returns, [(2400., 500.)]);
        assert_eq!(
            backend.solar_zooms,
            [(1921., 500., 1.), (2036., 500., 1.), (3724., 500., -1.)]
        );
        assert_eq!(
            backend.celestial_steps,
            [
                (2035., 500., true),
                (3725., 500., false),
                (2550., 500., false),
                (2600., 500., true),
            ]
        );
    }

    #[test]
    fn celestial_tour_accepts_whole_wheel_steps_in_the_minimum_edge_band() {
        use crate::backend::scroll::{PointerScroll, ScrollSource};
        let (mut jwm, mut backend) = astronomy_input_fixture();
        let key = jwm.state.sel_mon.unwrap();
        jwm.state.monitors[key].geometry.m_w = 400;
        desktop_press(&mut jwm, &mut backend, 2, 200.);
        desktop_press(&mut jwm, &mut backend, 4, 31.);
        desktop_press(&mut jwm, &mut backend, 4, 32.);
        for _ in 0..2 {
            send_test_scroll(
                &mut jwm,
                &mut backend,
                PointerScroll {
                    source: ScrollSource::Wheel,
                    v120: Some((0., 60.)),
                    delta: (0., 7.5),
                    device: "wheel".into(),
                    ..Default::default()
                },
            );
        }
        assert_eq!(
            backend.celestial_steps,
            [(31., 500., true), (10., 10., false)]
        );
        assert_eq!(backend.astronomy_zooms, [(32., 500., 1.)]);
    }

    #[test]
    fn celestial_tour_releases_the_bar_on_view_or_renderer_loss() {
        for condition in 0..5 {
            let (mut jwm, mut backend) = astronomy_input_fixture();
            let key = jwm.state.sel_mon.unwrap();
            desktop_press(&mut jwm, &mut backend, 2, 800.);
            assert!(!jwm.monitor_shows_status_bar(key));
            match condition {
                0 => {
                    jwm.state.monitors[key].view_tag(2, false);
                }
                1 => jwm.state.sel_mon = None,
                2 => backend.compositor_enabled = false,
                3 => backend.celestial_touring = false,
                _ => jwm
                    .handle_event(
                        &mut backend,
                        BackendEvent::OutputPowerSet {
                            output_name: "test".into(),
                            on: false,
                        },
                    )
                    .unwrap(),
            }
            jwm.reconcile_celestial_tour(&mut backend);
            assert!(jwm.monitor_shows_status_bar(key));
            assert!(jwm.features.celestial_tour.is_none());
            assert!(!backend.celestial_touring);
            assert!(jwm.layout_persist_dirty.is_none());
        }
    }

    #[test]
    fn astronomy_drag_uses_ordered_events_even_when_live_pointer_has_released_over_a_window() {
        use AstronomyGestureEvent::*;
        let (mut jwm, mut backend) = astronomy_input_fixture();
        *backend.input_ops.pointer.lock().unwrap() = (1600.0, 700.0);
        *backend.input_ops.solar_pointer_child.lock().unwrap() = Some(WindowId::from_raw(123));
        backend
            .input_ops
            .solar_button_mask
            .store(0, AtomicOrdering::Relaxed);

        capture_press(&mut jwm, &mut backend, 800.25, 500.5);
        assert!(jwm.wallpaper_drag.is_some());
        // A timer between bounded batches sees the future release. It must
        // wait for an ordered native queue fence instead of losing the tail.
        jwm.tick_wallpaper_drag(&mut backend);
        assert!(jwm.wallpaper_drag.is_some());
        let token = backend
            .input_ops
            .pointer_drain_requests
            .load(AtomicOrdering::Relaxed);
        assert_ne!(token, 0);
        astronomy_motion(&mut jwm, &mut backend, 820.5, 540.25);
        capture_release(&mut jwm, &mut backend, 900.75, 480.5);
        jwm.handle_event(&mut backend, BackendEvent::PointerEventsDrained { token })
            .unwrap();

        assert_eq!(
            backend.astronomy_gestures,
            [
                Begin(800.25, 500.5),
                Motion(820.5, 540.25),
                Motion(900.75, 480.5),
                End(AstronomyDragEnd::Release),
            ]
        );
        assert_eq!(jwm.last_mouse_root, (900.75, 480.5));
        assert!(jwm.wallpaper_drag.is_none());
        assert_eq!(
            backend
                .input_ops
                .pointer_grabs
                .load(AtomicOrdering::Relaxed),
            1
        );
        assert_eq!(
            backend
                .input_ops
                .pointer_ungrabs
                .load(AtomicOrdering::Relaxed),
            1
        );
        assert_eq!(backend.track_releases, 0);
        assert!(backend.solar_deltas.is_empty());
    }

    #[test]
    fn astronomy_click_and_duplicate_motion_do_not_rotate_the_globe() {
        use AstronomyGestureEvent::*;
        let (mut jwm, mut backend) = astronomy_input_fixture();
        capture_press(&mut jwm, &mut backend, 800.0, 500.0);
        astronomy_motion(&mut jwm, &mut backend, 800.0, 500.0);
        capture_release(&mut jwm, &mut backend, 800.0, 500.0);
        assert_eq!(
            backend.astronomy_gestures,
            [Begin(800.0, 500.0), End(AstronomyDragEnd::Click)]
        );
        assert_eq!(
            backend
                .input_ops
                .pointer_ungrabs
                .load(AtomicOrdering::Relaxed),
            1
        );
    }

    #[test]
    fn astronomy_target_activation_requires_a_natural_release_within_the_whole_gesture_slop() {
        use AstronomyGestureEvent::*;
        for (motions, release, activate) in [
            (vec![], (800.0, 500.0), true),
            (vec![(802.0, 501.0)], (803.0, 502.0), true),
            (vec![], (804.0, 500.0), true),
            (vec![], (804.01, 500.0), false),
            (vec![(850.0, 510.0)], (800.0, 500.0), false),
            (vec![(803.0, 503.0)], (800.0, 500.0), false),
        ] {
            let (mut jwm, mut backend) = astronomy_input_fixture();
            capture_press(&mut jwm, &mut backend, 800.0, 500.0);
            for (x, y) in motions {
                astronomy_motion(&mut jwm, &mut backend, x, y);
            }
            capture_release(&mut jwm, &mut backend, release.0, release.1);
            assert_eq!(
                backend.astronomy_gestures.last(),
                Some(&End(if activate {
                    AstronomyDragEnd::Click
                } else {
                    AstronomyDragEnd::Release
                })),
                "release {release:?}"
            );
            assert!(!backend.astronomy_active);
            assert!(jwm.wallpaper_drag.is_none());
        }
    }

    #[test]
    fn astronomy_stationary_capture_cancellation_never_activates_a_deep_sky_target() {
        use AstronomyGestureEvent::*;
        for cancel_at_fence in [false, true] {
            let (mut jwm, mut backend) = astronomy_input_fixture();
            capture_press(&mut jwm, &mut backend, 800.0, 500.0);
            if cancel_at_fence {
                backend
                    .input_ops
                    .solar_button_mask
                    .store(0, AtomicOrdering::Relaxed);
                jwm.tick_wallpaper_drag(&mut backend);
                let token = backend
                    .input_ops
                    .pointer_drain_requests
                    .load(AtomicOrdering::Relaxed);
                jwm.handle_event(&mut backend, BackendEvent::PointerEventsDrained { token })
                    .unwrap();
            } else {
                jwm.cancel_wallpaper_drag(&mut backend);
            }
            assert_eq!(
                backend.astronomy_gestures,
                [Begin(800.0, 500.0), End(AstronomyDragEnd::Cancel)]
            );
            assert!(jwm.wallpaper_drag.is_none());
            assert_eq!(
                backend
                    .input_ops
                    .pointer_ungrabs
                    .load(AtomicOrdering::Relaxed),
                1
            );
        }
    }

    #[test]
    fn astronomy_secondary_button_releases_do_not_finish_a_left_drag() {
        use AstronomyGestureEvent::*;
        let (mut jwm, mut backend) = astronomy_input_fixture();
        capture_press(&mut jwm, &mut backend, 800.0, 500.0);
        for detail in [2, 3, 4, 5, 6, 7] {
            jwm.handle_event(
                &mut backend,
                BackendEvent::ButtonRelease {
                    target: HitTarget::Background { output: None },
                    detail,
                    time: 1001,
                    root_x: 850.0,
                    root_y: 550.0,
                },
            )
            .unwrap();
            assert!(jwm.wallpaper_drag.is_some());
            assert_eq!(backend.astronomy_gestures, [Begin(800.0, 500.0)]);
        }
        capture_release(&mut jwm, &mut backend, 900.0, 600.0);
        assert_eq!(
            backend.astronomy_gestures,
            [
                Begin(800.0, 500.0),
                Motion(900.0, 600.0),
                End(AstronomyDragEnd::Release)
            ]
        );
        assert_eq!(
            backend
                .input_ops
                .pointer_ungrabs
                .load(AtomicOrdering::Relaxed),
            1
        );
    }

    #[test]
    fn astronomy_capture_keeps_its_body_across_existing_windows_and_output_boundaries() {
        use AstronomyGestureEvent::*;
        let (mut jwm, mut backend) = astronomy_input_fixture();
        let mut other = crate::core::models::WMMonitor::new();
        (
            other.geometry.m_x,
            other.geometry.m_y,
            other.geometry.m_w,
            other.geometry.m_h,
        ) = (1920, 0, 3840, 2160);
        jwm.state.monitors.insert(other);
        let selected = jwm.state.sel_mon;
        capture_press(&mut jwm, &mut backend, 800.0, 500.0);
        *backend.input_ops.solar_pointer_child.lock().unwrap() = Some(WindowId::from_raw(123));
        *backend.input_ops.pointer.lock().unwrap() = (2400.0, 600.0);
        jwm.handle_event(
            &mut backend,
            BackendEvent::MotionNotify {
                target: HitTarget::Surface(WindowId::from_raw(123)),
                root_x: 2400.0,
                root_y: 600.0,
                time: 1010,
            },
        )
        .unwrap();
        jwm.tick_wallpaper_drag(&mut backend);
        assert!(jwm.wallpaper_drag.is_some());
        assert_eq!(jwm.state.sel_mon, selected);
        assert_eq!(
            backend.astronomy_gestures,
            [Begin(800.0, 500.0), Motion(2400.0, 600.0)]
        );
        // Moving through another globe is still part of this capture; begin
        // is called once, and the renderer owns the original body identity.
        astronomy_motion(&mut jwm, &mut backend, 1300.0, 500.0);
        capture_release(&mut jwm, &mut backend, 1400.0, 550.0);
        assert_eq!(
            backend
                .astronomy_gestures
                .iter()
                .filter(|e| matches!(e, Begin(..)))
                .count(),
            1
        );
        assert_eq!(
            backend
                .input_ops
                .pointer_ungrabs
                .load(AtomicOrdering::Relaxed),
            1
        );
    }

    #[test]
    fn astronomy_admission_respects_surfaces_modifiers_buttons_and_globe_hit_test() {
        for condition in 0..7 {
            let (mut jwm, mut backend) = astronomy_input_fixture();
            let target = if condition == 0 {
                HitTarget::Surface(WindowId::from_raw(456))
            } else {
                HitTarget::Background { output: None }
            };
            if condition == 1 {
                backend
                    .key_ops
                    .solar_modifiers
                    .store(Mods::SHIFT.bits() as u32, AtomicOrdering::Relaxed);
            }
            if condition == 2 {
                backend.astronomy_hit = false;
            }
            if condition == 3 {
                backend.astronomy_ready = false;
            }
            let detail = match condition {
                4 => 2,
                5 => 3,
                6 => 4,
                _ => 1,
            };
            jwm.handle_event(
                &mut backend,
                BackendEvent::ButtonPress {
                    target,
                    state: 0,
                    detail,
                    time: 1000,
                    root_x: 800.0,
                    root_y: 500.0,
                },
            )
            .unwrap();
            assert!(jwm.wallpaper_drag.is_none(), "condition {condition}");
            assert!(
                backend.astronomy_gestures.is_empty(),
                "condition {condition}"
            );
            assert_eq!(
                backend
                    .input_ops
                    .pointer_grabs
                    .load(AtomicOrdering::Relaxed),
                0
            );
            assert_eq!(
                backend
                    .input_ops
                    .pointer_ungrabs
                    .load(AtomicOrdering::Relaxed),
                0
            );
        }
    }

    #[test]
    fn astronomy_and_window_tabs_use_the_press_event_instead_of_the_future_pointer() {
        for press_on_tab in [false, true] {
            let (mut jwm, monitor, _first, _second) = jwm_with_tab_group();
            let mut backend = RenderSpyBackend::new();
            backend.astronomy_ready = true;
            let bar = jwm.monitor_tab_bar(monitor, 2).unwrap();
            let tab_point = (f64::from(bar[0] + 10.0), f64::from(bar[1] + bar[3] * 0.5));
            let globe_point = (800.0, 500.0);
            assert!(jwm.window_tab_at(tab_point.0, tab_point.1).is_some());
            assert!(jwm.window_tab_at(globe_point.0, globe_point.1).is_none());
            let (press, future) = if press_on_tab {
                (tab_point, globe_point)
            } else {
                (globe_point, tab_point)
            };
            *backend.input_ops.pointer.lock().unwrap() = future;
            capture_press(&mut jwm, &mut backend, press.0, press.1);
            assert_eq!(jwm.wallpaper_drag.is_some(), !press_on_tab);
            assert_eq!(jwm.tab_drag.is_some(), press_on_tab);
            assert_eq!(backend.astronomy_gestures.is_empty(), press_on_tab);
            jwm.cancel_wallpaper_drag(&mut backend);
        }
    }

    #[test]
    fn astronomy_cannot_acquire_over_an_existing_modal_or_monitor_lock() {
        for condition in 0..6 {
            let (mut jwm, mut backend) = astronomy_input_fixture();
            match condition {
                0 => jwm.features.screenshot.active = true,
                1 => jwm.features.recording.selecting_region = true,
                2 => jwm.features.annotation_active = true,
                3 => jwm.features.overview.active = true,
                4 => jwm.features.expose_active = true,
                _ => {
                    jwm.features.monitor_lock.lock(0, (0, 0, 1920, 1080));
                }
            }
            jwm.try_wallpaper_press(&mut backend, 1);
            assert!(jwm.wallpaper_drag.is_none());
            assert!(backend.astronomy_gestures.is_empty());
            assert_eq!(
                backend
                    .input_ops
                    .pointer_grabs
                    .load(AtomicOrdering::Relaxed),
                0
            );
        }
    }

    #[test]
    fn astronomy_failed_grab_aborts_capture_without_releasing_the_existing_owner() {
        use AstronomyGestureEvent::*;
        let (mut jwm, mut backend) = astronomy_input_fixture();
        backend
            .input_ops
            .solar_grab_fails
            .store(true, AtomicOrdering::Relaxed);
        capture_press(&mut jwm, &mut backend, 800.0, 500.0);
        jwm.cancel_wallpaper_drag(&mut backend);
        assert!(jwm.wallpaper_drag.is_none());
        assert!(!backend.astronomy_active);
        assert_eq!(backend.astronomy_gestures, [Begin(800.0, 500.0), Abort]);
        assert_eq!(
            backend
                .input_ops
                .pointer_grabs
                .load(AtomicOrdering::Relaxed),
            1
        );
        assert_eq!(
            backend
                .input_ops
                .pointer_ungrabs
                .load(AtomicOrdering::Relaxed),
            0
        );
    }

    #[test]
    fn astronomy_lost_release_or_query_failure_cancels_only_after_the_matching_drain_fence() {
        use AstronomyGestureEvent::*;
        for query_failure in [false, true] {
            let (mut jwm, mut backend) = astronomy_input_fixture();
            capture_press(&mut jwm, &mut backend, 800.0, 500.0);
            backend
                .input_ops
                .solar_query_fails
                .store(query_failure, AtomicOrdering::Relaxed);
            backend
                .input_ops
                .solar_button_mask
                .store(0, AtomicOrdering::Relaxed);
            jwm.tick_wallpaper_drag(&mut backend);
            jwm.tick_wallpaper_drag(&mut backend);
            assert!(jwm.wallpaper_drag.is_some());
            let token = backend
                .input_ops
                .pointer_drain_requests
                .load(AtomicOrdering::Relaxed);
            assert_eq!(token, 1, "one outstanding fence per capture");
            // The pending event is older than the query, and must be rendered
            // before an actually lost release can retire the grab.
            astronomy_motion(&mut jwm, &mut backend, 825.0, 510.0);
            jwm.handle_event(
                &mut backend,
                BackendEvent::PointerEventsDrained { token: token + 1 },
            )
            .unwrap();
            assert!(jwm.wallpaper_drag.is_some());
            jwm.handle_event(&mut backend, BackendEvent::PointerEventsDrained { token })
                .unwrap();
            assert!(jwm.wallpaper_drag.is_none());
            assert_eq!(
                backend.astronomy_gestures,
                [
                    Begin(800.0, 500.0),
                    Motion(825.0, 510.0),
                    End(AstronomyDragEnd::Cancel)
                ]
            );
            assert_eq!(
                backend
                    .input_ops
                    .pointer_ungrabs
                    .load(AtomicOrdering::Relaxed),
                1
            );
        }
    }

    #[test]
    fn astronomy_stale_drain_fence_cannot_cancel_a_later_gesture() {
        let (mut jwm, mut backend) = astronomy_input_fixture();
        capture_press(&mut jwm, &mut backend, 800.0, 500.0);
        backend
            .input_ops
            .solar_button_mask
            .store(0, AtomicOrdering::Relaxed);
        jwm.tick_wallpaper_drag(&mut backend);
        let old_token = backend
            .input_ops
            .pointer_drain_requests
            .load(AtomicOrdering::Relaxed);
        capture_release(&mut jwm, &mut backend, 900.0, 600.0);
        capture_press(&mut jwm, &mut backend, 1100.0, 550.0);
        jwm.handle_event(
            &mut backend,
            BackendEvent::PointerEventsDrained { token: old_token },
        )
        .unwrap();
        assert!(jwm.wallpaper_drag.is_some());
        assert_eq!(
            backend
                .input_ops
                .pointer_ungrabs
                .load(AtomicOrdering::Relaxed),
            1
        );
        jwm.tick_wallpaper_drag(&mut backend);
        let new_token = backend
            .input_ops
            .pointer_drain_requests
            .load(AtomicOrdering::Relaxed);
        assert_ne!(old_token, new_token);
        jwm.handle_event(
            &mut backend,
            BackendEvent::PointerEventsDrained { token: old_token },
        )
        .unwrap();
        assert!(jwm.wallpaper_drag.is_some());
        capture_release(&mut jwm, &mut backend, 1200.0, 600.0);
        assert_eq!(
            backend
                .input_ops
                .pointer_ungrabs
                .load(AtomicOrdering::Relaxed),
            2
        );
    }

    #[test]
    fn astronomy_motion_and_watchdog_cancel_invalidated_capture_without_retargeting() {
        use AstronomyGestureEvent::*;
        for condition in 0..8 {
            let (mut jwm, mut backend) = astronomy_input_fixture();
            capture_press(&mut jwm, &mut backend, 800.0, 500.0);
            match condition {
                0 => backend.astronomy_ready = false,
                1 => backend.astronomy_motion_fails = true,
                2 => jwm.state.monitors.values_mut().next().unwrap().geometry.m_w += 1,
                3 => jwm.features.screenshot.active = true,
                4 => jwm.features.recording.selecting_region = true,
                5 => jwm.features.annotation_active = true,
                6 => jwm.features.overview.active = true,
                _ => {
                    jwm.features.monitor_lock.lock(0, (0, 0, 1920, 1080));
                }
            }
            astronomy_motion(&mut jwm, &mut backend, 850.0, 550.0);
            jwm.tick_wallpaper_drag(&mut backend);
            assert!(jwm.wallpaper_drag.is_none(), "condition {condition}");
            assert_eq!(
                backend.astronomy_gestures,
                [Begin(800.0, 500.0), End(AstronomyDragEnd::Cancel)]
            );
            assert_eq!(
                backend
                    .input_ops
                    .pointer_ungrabs
                    .load(AtomicOrdering::Relaxed),
                1
            );
        }
    }

    #[test]
    fn astronomy_lifecycle_and_modal_handoff_release_only_the_wallpaper_owner() {
        use AstronomyGestureEvent::*;
        for event in [
            BackendEvent::WindowMapped(WindowId::from_raw(456)),
            BackendEvent::ScreenLayoutChanged,
            BackendEvent::OutputPowerSet {
                output_name: "test".into(),
                on: false,
            },
            BackendEvent::KeyPress {
                keycode: 0,
                state: 0,
                time: 1020,
                repeat: false,
            },
        ] {
            let (mut jwm, mut backend) = astronomy_input_fixture();
            capture_press(&mut jwm, &mut backend, 800.0, 500.0);
            assert!(jwm.maintenance_next_wakeup_at(std::time::Instant::now()) <= FRAME_INTERVAL);
            jwm.handle_event(&mut backend, event).unwrap();
            assert!(jwm.wallpaper_drag.is_none());
            assert_eq!(
                backend.astronomy_gestures,
                [Begin(800.0, 500.0), End(AstronomyDragEnd::Cancel)]
            );
            assert!(backend.input_ops().grab_pointer(0, None).unwrap());
            jwm.tick_wallpaper_drag(&mut backend);
            jwm.cancel_wallpaper_drag(&mut backend);
            assert_eq!(
                backend
                    .input_ops
                    .pointer_ungrabs
                    .load(AtomicOrdering::Relaxed),
                1
            );
        }
    }

    #[test]
    fn solar_desktop_drag_uses_ordered_motion_and_final_release_endpoint() {
        use SolarGestureEvent::*;
        let (mut jwm, mut backend) = solar_input_fixture();
        // The server is already over a different window with the button up.
        // Neither initial picking nor the watchdog may use that future point.
        *backend.input_ops.pointer.lock().unwrap() = (1600.0, 700.0);
        *backend.input_ops.solar_pointer_child.lock().unwrap() = Some(WindowId::from_raw(123));
        backend
            .input_ops
            .solar_button_mask
            .store(0, AtomicOrdering::Relaxed);
        capture_press(&mut jwm, &mut backend, 800.25, 500.5);
        jwm.tick_wallpaper_drag(&mut backend);
        assert!(jwm.wallpaper_drag.is_some());
        let token = backend
            .input_ops
            .pointer_drain_requests
            .load(AtomicOrdering::Relaxed);
        assert_ne!(token, 0);
        astronomy_motion(&mut jwm, &mut backend, 820.5, 540.25);
        capture_release(&mut jwm, &mut backend, 900.75, 480.5);
        jwm.handle_event(&mut backend, BackendEvent::PointerEventsDrained { token })
            .unwrap();
        jwm.cancel_wallpaper_drag(&mut backend);
        assert_eq!(
            backend.solar_gestures,
            [
                Begin(800.25, 500.5),
                Motion(820.5, 540.25),
                Motion(900.75, 480.5),
                End(false),
            ]
        );
        assert!(jwm.wallpaper_drag.is_none());
        assert_eq!(
            backend
                .input_ops
                .pointer_ungrabs
                .load(AtomicOrdering::Relaxed),
            1
        );
        assert_eq!(backend.track_releases, 0);
        assert!(backend.solar_deltas.is_empty());
    }

    #[test]
    fn solar_click_activation_requires_a_natural_release_within_the_whole_gesture_slop() {
        use SolarGestureEvent::*;
        for (motions, release, activate) in [
            (vec![], (800.0, 500.0), true),
            (vec![(802.0, 501.0)], (803.0, 502.0), true),
            (vec![], (804.0, 500.0), true),
            (vec![], (804.01, 500.0), false),
            (vec![(850.0, 510.0)], (800.0, 500.0), false),
            (vec![(803.0, 503.0)], (800.0, 500.0), false),
        ] {
            let (mut jwm, mut backend) = solar_input_fixture();
            capture_press(&mut jwm, &mut backend, 800.0, 500.0);
            for (x, y) in motions {
                astronomy_motion(&mut jwm, &mut backend, x, y);
            }
            capture_release(&mut jwm, &mut backend, release.0, release.1);
            assert_eq!(
                backend.solar_gestures.last(),
                Some(&End(activate)),
                "release {release:?}"
            );
            assert!(!backend.solar_active);
            assert!(jwm.wallpaper_drag.is_none());
        }
    }

    #[test]
    fn solar_secondary_releases_and_wheel_cannot_activate_or_reproject_a_capture() {
        use SolarGestureEvent::*;
        let (mut jwm, mut backend) = solar_input_fixture();
        capture_press(&mut jwm, &mut backend, 800.0, 500.0);
        for detail in [2, 3, 4, 5, 6, 7] {
            jwm.try_wallpaper_press(&mut backend, detail);
            jwm.handle_event(
                &mut backend,
                BackendEvent::ButtonRelease {
                    target: HitTarget::Background { output: None },
                    detail,
                    time: 1001,
                    root_x: 850.0,
                    root_y: 550.0,
                },
            )
            .unwrap();
            assert!(jwm.wallpaper_drag.is_some());
            assert_eq!(backend.solar_gestures, [Begin(800.0, 500.0)]);
        }
        assert!(backend.solar_zooms.is_empty());
        assert!(backend.solar_returns.is_empty());
        capture_release(&mut jwm, &mut backend, 800.0, 500.0);
        assert_eq!(backend.solar_gestures, [Begin(800.0, 500.0), End(true)]);
        assert_eq!(
            backend
                .input_ops
                .pointer_ungrabs
                .load(AtomicOrdering::Relaxed),
            1
        );
    }

    #[test]
    fn desktop_axis_accumulates_high_resolution_wheel_at_the_event_position() {
        use crate::backend::scroll::{PointerScroll, ScrollSource};
        let (mut jwm, mut backend) = solar_input_fixture();
        let mut wheel = |target, v120, x| {
            jwm.handle_event(
                &mut backend,
                BackendEvent::PointerScroll {
                    target,
                    state: 0,
                    root_x: x,
                    root_y: 500.5,
                    scroll: PointerScroll {
                        source: ScrollSource::Wheel,
                        v120: Some((0.0, v120)),
                        delta: (0.0, v120 / 8.0),
                        device: "wheel".into(),
                        ..Default::default()
                    },
                },
            )
            .unwrap();
        };
        wheel(HitTarget::Surface(WindowId::from_raw(19)), -120., 699.);
        let desktop = HitTarget::Background { output: None };
        wheel(desktop, -60., 700.);
        wheel(desktop, -60., 701.);
        wheel(desktop, 120., 702.);
        assert_eq!(backend.solar_zooms, [(701., 500.5, 1.), (702., 500.5, -1.)]);
        assert!(jwm.wallpaper_drag.is_none());
    }

    #[test]
    fn celestial_wheel_zooms_at_the_event_point_without_grabbing_or_using_future_pointer() {
        for solar in [false, true] {
            let (mut jwm, mut backend) = if solar {
                solar_input_fixture()
            } else {
                astronomy_input_fixture()
            };
            *backend.input_ops.pointer.lock().unwrap() = (1400.0, 200.0);
            *backend.input_ops.solar_pointer_child.lock().unwrap() = Some(WindowId::from_raw(321));
            for (detail, x, y) in [(4, 800.25, 500.5), (5, 850.5, 520.25)] {
                jwm.handle_event(
                    &mut backend,
                    BackendEvent::ButtonPress {
                        target: HitTarget::Background { output: None },
                        state: 0,
                        detail,
                        time: 1000,
                        root_x: x,
                        root_y: y,
                    },
                )
                .unwrap();
            }
            let expected = [(800.25, 500.5, 1.0), (850.5, 520.25, -1.0)];
            if solar {
                assert_eq!(backend.solar_zooms, expected);
                assert!(backend.astronomy_zooms.is_empty());
            } else {
                assert_eq!(backend.astronomy_zooms, expected);
                assert!(backend.solar_zooms.is_empty());
            }
            assert_eq!(
                backend
                    .input_ops
                    .pointer_grabs
                    .load(AtomicOrdering::Relaxed),
                0
            );
            assert!(jwm.wallpaper_drag.is_none());
        }
    }

    #[test]
    fn celestial_zoom_and_solar_return_respect_surface_modifier_modal_and_lock_priority() {
        for solar in [false, true] {
            for detail in [3, 4, 5] {
                for condition in 0..6 {
                    let (mut jwm, mut backend) = if solar {
                        solar_input_fixture()
                    } else {
                        astronomy_input_fixture()
                    };
                    let target = if condition == 1 {
                        HitTarget::Surface(WindowId::from_raw(456))
                    } else {
                        HitTarget::Background { output: None }
                    };
                    match condition {
                        2 => backend
                            .key_ops
                            .solar_modifiers
                            .store(Mods::SHIFT.bits() as u32, AtomicOrdering::Relaxed),
                        3 => jwm.features.screenshot.active = true,
                        4 => {
                            jwm.features.monitor_lock.lock(0, (0, 0, 1920, 1080));
                        }
                        5 => {
                            backend.solar_hit = false;
                            backend.astronomy_hit = false;
                        }
                        _ => {}
                    }
                    jwm.handle_event(
                        &mut backend,
                        BackendEvent::ButtonPress {
                            target,
                            state: 0,
                            detail,
                            time: 1000,
                            root_x: 800.25,
                            root_y: 500.5,
                        },
                    )
                    .unwrap();
                    let accepted = condition == 0;
                    assert_eq!(
                        backend.solar_returns.len(),
                        usize::from(accepted && solar && detail == 3)
                    );
                    assert_eq!(
                        backend.solar_zooms.len(),
                        usize::from(accepted && solar && detail != 3)
                    );
                    assert_eq!(
                        backend.astronomy_zooms.len(),
                        usize::from(accepted && !solar && detail != 3)
                    );
                    assert_eq!(
                        backend
                            .input_ops
                            .pointer_grabs
                            .load(AtomicOrdering::Relaxed),
                        0
                    );
                }
            }
        }
    }

    #[test]
    fn solar_missing_release_and_query_failure_wait_for_native_fence_without_activating_planet() {
        use SolarGestureEvent::*;
        for query_fails in [false, true] {
            let (mut jwm, mut backend) = solar_input_fixture();
            capture_press(&mut jwm, &mut backend, 800.0, 500.0);
            backend
                .input_ops
                .solar_query_fails
                .store(query_fails, AtomicOrdering::Relaxed);
            backend
                .input_ops
                .solar_button_mask
                .store(0, AtomicOrdering::Relaxed);
            jwm.tick_wallpaper_drag(&mut backend);
            jwm.tick_wallpaper_drag(&mut backend);
            assert!(jwm.wallpaper_drag.is_some());
            assert_eq!(
                backend
                    .input_ops
                    .pointer_drain_requests
                    .load(AtomicOrdering::Relaxed),
                1
            );
            jwm.handle_event(
                &mut backend,
                BackendEvent::PointerEventsDrained { token: 1 },
            )
            .unwrap();
            assert!(jwm.wallpaper_drag.is_none());
            assert_eq!(backend.solar_gestures, [Begin(800.0, 500.0), End(false)]);
            assert_eq!(
                backend
                    .input_ops
                    .pointer_ungrabs
                    .load(AtomicOrdering::Relaxed),
                1
            );
        }
    }

    #[test]
    fn solar_stale_native_fence_cannot_cancel_a_new_planet_click() {
        use SolarGestureEvent::*;
        let (mut jwm, mut backend) = solar_input_fixture();
        capture_press(&mut jwm, &mut backend, 800.0, 500.0);
        backend
            .input_ops
            .solar_button_mask
            .store(0, AtomicOrdering::Relaxed);
        jwm.tick_wallpaper_drag(&mut backend);
        capture_release(&mut jwm, &mut backend, 800.0, 500.0);
        capture_press(&mut jwm, &mut backend, 900.0, 550.0);
        jwm.handle_event(
            &mut backend,
            BackendEvent::PointerEventsDrained { token: 1 },
        )
        .unwrap();
        assert!(jwm.wallpaper_drag.is_some());
        capture_release(&mut jwm, &mut backend, 900.0, 550.0);
        assert_eq!(
            backend.solar_gestures,
            [
                Begin(800.0, 500.0),
                End(true),
                Begin(900.0, 550.0),
                End(true)
            ]
        );
        assert_eq!(
            backend
                .input_ops
                .pointer_ungrabs
                .load(AtomicOrdering::Relaxed),
            2
        );
    }

    #[test]
    fn solar_press_refuses_stale_geometry_or_failed_grab_without_releasing_another_owner() {
        use SolarGestureEvent::*;
        for condition in 0..4 {
            let (mut jwm, mut backend) = solar_input_fixture();
            match condition {
                0 => backend.solar_ready = false,
                1 => backend
                    .input_ops
                    .solar_grab_fails
                    .store(true, AtomicOrdering::Relaxed),
                2 => backend.solar_hit = false,
                _ => jwm.last_mouse_root = (f64::NAN, 500.0),
            }
            jwm.try_wallpaper_press(&mut backend, 1);
            jwm.cancel_wallpaper_drag(&mut backend);
            assert!(jwm.wallpaper_drag.is_none());
            assert_eq!(
                backend
                    .input_ops
                    .pointer_ungrabs
                    .load(AtomicOrdering::Relaxed),
                0
            );
            if condition == 1 {
                assert_eq!(backend.solar_gestures, [Begin(800.0, 500.0), Abort]);
            } else {
                assert!(backend.solar_gestures.is_empty());
            }
        }
    }

    #[test]
    fn solar_drag_preserves_event_coordinates_on_portrait_and_negative_origin_outputs() {
        use SolarGestureEvent::*;
        for (width, height, origin) in [
            (1920, 1080, (0, 0)),
            (2560, 1440, (0, 0)),
            (3840, 2160, (-3840, -2160)),
            (1080, 1920, (-1080, 0)),
            (2160, 3840, (0, -3840)),
        ] {
            let (mut jwm, mut backend) = solar_input_fixture();
            let g = &mut jwm.state.monitors.values_mut().next().unwrap().geometry;
            (g.m_x, g.m_y, g.m_w, g.m_h) = (origin.0, origin.1, width, height);
            let start = (
                (origin.0 + width / 2) as f64,
                (origin.1 + height / 2) as f64,
            );
            let step = (width.min(height) / 10) as f64;
            jwm.last_mouse_root = start;
            jwm.try_wallpaper_press(&mut backend, 1);
            astronomy_motion(&mut jwm, &mut backend, start.0 + step, start.1 - step);
            assert_eq!(
                backend.solar_gestures,
                [
                    Begin(start.0, start.1),
                    Motion(start.0 + step, start.1 - step)
                ]
            );
            jwm.cancel_wallpaper_drag(&mut backend);
            assert_eq!(backend.solar_gestures.last(), Some(&End(false)));
        }
    }

    #[test]
    fn solar_panorama_drag_keeps_its_capture_across_output_and_existing_window_boundaries() {
        use SolarGestureEvent::*;
        let (mut jwm, mut backend) = solar_input_fixture();
        let mut other = crate::core::models::WMMonitor::new();
        (
            other.geometry.m_x,
            other.geometry.m_y,
            other.geometry.m_w,
            other.geometry.m_h,
        ) = (1920, 0, 3840, 2160);
        jwm.state.monitors.insert(other);
        capture_press(&mut jwm, &mut backend, 1919.0, 500.0);
        let selected = jwm.state.sel_mon;
        *backend.input_ops.pointer.lock().unwrap() = (2300.0, 1100.0);
        *backend.input_ops.solar_pointer_child.lock().unwrap() = Some(WindowId::from_raw(456));
        jwm.tick_wallpaper_drag(&mut backend);
        assert!(jwm.wallpaper_drag.is_some());
        jwm.handle_event(
            &mut backend,
            BackendEvent::MotionNotify {
                target: HitTarget::Surface(WindowId::from_raw(456)),
                root_x: 2300.0,
                root_y: 1100.0,
                time: 1001,
            },
        )
        .unwrap();
        assert!(jwm.wallpaper_drag.is_some());
        assert_eq!(jwm.state.sel_mon, selected);
        assert_eq!(
            backend.solar_gestures,
            [Begin(1919.0, 500.0), Motion(2300.0, 1100.0)]
        );
        capture_release(&mut jwm, &mut backend, 2301.0, 1100.0);
        assert_eq!(backend.solar_gestures.last(), Some(&End(false)));
        assert_eq!(
            backend
                .input_ops
                .pointer_ungrabs
                .load(AtomicOrdering::Relaxed),
            1
        );
    }

    #[test]
    fn solar_capture_invalidations_cancel_without_clicking_a_planet() {
        use SolarGestureEvent::*;
        for condition in 0..5 {
            let (mut jwm, mut backend) = solar_input_fixture();
            capture_press(&mut jwm, &mut backend, 800.0, 500.0);
            match condition {
                0 => {
                    jwm.state.monitors.values_mut().next().unwrap().geometry.m_w += 1;
                    jwm.tick_wallpaper_drag(&mut backend);
                }
                1 => {
                    backend.solar_ready = false;
                    jwm.tick_wallpaper_drag(&mut backend);
                }
                2 => {
                    backend.solar_motion_fails = true;
                    astronomy_motion(&mut jwm, &mut backend, 801.0, 500.0);
                }
                3 => {
                    astronomy_motion(&mut jwm, &mut backend, f64::NAN, 500.0);
                }
                _ => {
                    jwm.features.monitor_lock.lock(0, (0, 0, 1920, 1080));
                    jwm.tick_wallpaper_drag(&mut backend);
                }
            }
            assert!(jwm.wallpaper_drag.is_none());
            assert_eq!(backend.solar_gestures, [Begin(800.0, 500.0), End(false)]);
            assert_eq!(
                backend
                    .input_ops
                    .pointer_ungrabs
                    .load(AtomicOrdering::Relaxed),
                1
            );
        }
    }

    #[test]
    fn solar_actual_press_dispatch_only_accepts_unmodified_background() {
        for condition in 0..3 {
            let (mut jwm, mut backend) = solar_input_fixture();
            if condition == 2 {
                backend
                    .key_ops
                    .solar_modifiers
                    .store(Mods::SHIFT.bits() as u32, AtomicOrdering::Relaxed);
            }
            let target = if condition == 1 {
                HitTarget::Surface(WindowId::from_raw(456))
            } else {
                HitTarget::Background { output: None }
            };
            jwm.handle_event(
                &mut backend,
                BackendEvent::ButtonPress {
                    target,
                    state: 0,
                    detail: 1,
                    time: 10,
                    root_x: 800.0,
                    root_y: 500.0,
                },
            )
            .unwrap();
            assert_eq!(jwm.wallpaper_drag.is_some(), condition == 0);
            jwm.cancel_wallpaper_drag(&mut backend);
        }
    }

    #[test]
    fn solar_actual_lifecycle_events_retire_owned_grab_without_activating_a_planet() {
        use SolarGestureEvent::*;
        for event in [
            BackendEvent::WindowMapped(WindowId::from_raw(456)),
            BackendEvent::OutputPowerSet {
                output_name: "test".into(),
                on: false,
            },
            BackendEvent::KeyPress {
                keycode: 0,
                state: 0,
                time: 10,
                repeat: false,
            },
        ] {
            let (mut jwm, mut backend) = solar_input_fixture();
            jwm.try_wallpaper_press(&mut backend, 1);
            jwm.handle_event(&mut backend, event).unwrap();
            assert!(jwm.wallpaper_drag.is_none());
            assert_eq!(backend.solar_gestures, [Begin(800.0, 500.0), End(false)]);
            assert_eq!(
                backend
                    .input_ops
                    .pointer_ungrabs
                    .load(AtomicOrdering::Relaxed),
                1
            );
        }
    }

    #[test]
    fn solar_drag_schedules_watchdog_and_modal_transfer_never_releases_the_new_owner() {
        use SolarGestureEvent::*;
        let (mut jwm, mut backend) = solar_input_fixture();
        jwm.try_wallpaper_press(&mut backend, 1);
        assert!(jwm.maintenance_next_wakeup_at(std::time::Instant::now()) <= FRAME_INTERVAL);
        // This is the transfer order used by every modal grab entrypoint.
        jwm.cancel_wallpaper_drag(&mut backend);
        assert!(backend.input_ops().grab_pointer(0, None).unwrap());
        jwm.tick_wallpaper_drag(&mut backend);
        jwm.cancel_wallpaper_drag(&mut backend);
        assert_eq!(backend.solar_gestures, [Begin(800.0, 500.0), End(false)]);
        assert_eq!(
            backend
                .input_ops
                .pointer_ungrabs
                .load(AtomicOrdering::Relaxed),
            1
        );
        assert_eq!(
            backend
                .input_ops
                .pointer_grabs
                .load(AtomicOrdering::Relaxed),
            2
        );
    }

    fn output_info(id: u64, x: i32) -> OutputInfo {
        OutputInfo {
            id: OutputId(id),
            name: format!("test-{id}"),
            x,
            y: 0,
            width: 1920,
            height: 1080,
            scale: 1.0,
            refresh_rate: 60_000,
            transform: 0,
            hdr_capable: false,
            hdr_metadata: None,
            identity: crate::backend::api::OutputIdentity::connector_only(format!("test-{id}")),
            physical_width_mm: 0,
            physical_height_mm: 0,
            preferred_width: 0,
            preferred_height: 0,
            preferred_refresh_mhz: 0,
        }
    }

    fn jwm_with_hidden_activation_target() -> (Jwm, ClientKey, WindowId) {
        use crate::core::models::WMClient;

        let mut jwm = empty_jwm();
        let mut monitor = jwm.createmon(true);
        monitor.geometry.m_w = 1920;
        monitor.geometry.m_h = 1080;
        monitor.geometry.w_w = 1920;
        monitor.geometry.w_h = 1080;
        let monitor_key = jwm.insert_monitor(monitor);
        jwm.state.sel_mon = Some(monitor_key);
        jwm.s_w = 1920;
        jwm.s_h = 1080;

        let current_window = WindowId::from_raw(0x101);
        let mut current = WMClient::new(current_window);
        current.mon = Some(monitor_key);
        current.state.tags = 0b01;
        current.geometry.x = 40;
        current.geometry.y = 80;
        current.geometry.w = 800;
        current.geometry.h = 600;
        let current_key = jwm.insert_client(current);
        jwm.attach_to_monitor(current_key, monitor_key);

        let target_window = WindowId::from_raw(0x202);
        let mut target = WMClient::new(target_window);
        target.mon = Some(monitor_key);
        target.state.tags = 0b10;
        target.state.is_hidden = true;
        target.state.minimized_order = 7;
        target.geometry.x = -1600;
        target.geometry.old_x = 120;
        target.geometry.y = 100;
        target.geometry.old_y = 100;
        target.geometry.w = 800;
        target.geometry.h = 600;
        let target_key = jwm.insert_client(target);
        jwm.attach_to_monitor(target_key, monitor_key);

        if let Some(monitor) = jwm.state.monitors.get_mut(monitor_key) {
            monitor.set_selected_client_for_current_tag(Some(current_key));
        }

        (jwm, target_key, target_window)
    }

    fn assert_activation_revealed_target(jwm: &Jwm, target: ClientKey) {
        let client = &jwm.state.clients[target];
        assert!(!client.state.is_hidden);
        assert_eq!(client.state.minimized_order, 0);
        assert_eq!(jwm.state.sel_mon, client.mon);
        let monitor = jwm.state.monitors.get(client.mon.unwrap()).unwrap();
        assert_eq!(monitor.get_active_tags(), 0b10);
        assert_eq!(monitor.sel, Some(target));
    }

    fn jwm_with_cross_monitor_hidden_map_target() -> (Jwm, ClientKey, WindowId, ClientKey) {
        use crate::core::models::WMClient;

        let mut jwm = empty_jwm();

        let mut source_monitor = jwm.createmon(true);
        source_monitor.num = 0;
        source_monitor.geometry.m_x = 0;
        source_monitor.geometry.m_w = 1280;
        source_monitor.geometry.m_h = 720;
        source_monitor.geometry.w_x = 0;
        source_monitor.geometry.w_w = 1280;
        source_monitor.geometry.w_h = 720;
        let source_monitor = jwm.insert_monitor(source_monitor);

        let mut target_monitor = jwm.createmon(true);
        target_monitor.num = 1;
        target_monitor.geometry.m_x = 1280;
        target_monitor.geometry.m_w = 1920;
        target_monitor.geometry.m_h = 1080;
        target_monitor.geometry.w_x = 1280;
        target_monitor.geometry.w_w = 1920;
        target_monitor.geometry.w_h = 1080;
        let target_monitor = jwm.insert_monitor(target_monitor);

        jwm.state.sel_mon = Some(source_monitor);
        jwm.s_w = 3200;
        jwm.s_h = 1080;

        let source_window = WindowId::from_raw(0x301);
        let mut source = WMClient::new(source_window);
        source.mon = Some(source_monitor);
        source.state.tags = 0b01;
        source.geometry.x = 80;
        source.geometry.y = 80;
        source.geometry.w = 900;
        source.geometry.h = 560;
        let source_client = jwm.insert_client(source);
        jwm.attach_to_monitor(source_client, source_monitor);
        jwm.state.monitors[source_monitor].set_selected_client_for_current_tag(Some(source_client));

        let target_window = WindowId::from_raw(0x302);
        let mut target = WMClient::new(target_window);
        target.mon = Some(target_monitor);
        target.state.tags = 0b10;
        target.state.is_hidden = true;
        target.state.minimized_order = 11;
        target.geometry.x = -1000;
        target.geometry.hidden_x = Some(-1000);
        target.geometry.old_x = 1440;
        target.geometry.y = 120;
        target.geometry.old_y = 120;
        target.geometry.w = 1000;
        target.geometry.h = 700;
        let target_client = jwm.insert_client(target);
        jwm.attach_to_monitor(target_client, target_monitor);

        (jwm, target_client, target_window, source_client)
    }

    #[test]
    fn net_active_window_ignores_shell_surfaces_without_revealing_their_tag() {
        for dock in [true, false] {
            let (mut jwm, target, window) = jwm_with_hidden_activation_target();
            let mut backend = RenderSpyBackend::new();
            let state = &mut jwm.state.clients[target].state;
            state.is_dock = dock;
            state.is_desktop = !dock;
            let monitor = jwm.state.sel_mon.unwrap();
            let selected = jwm.state.monitors[monitor].sel;

            jwm.handle_event(&mut backend, BackendEvent::ActiveWindowMessage { window })
                .unwrap();

            assert_eq!(jwm.state.monitors[monitor].get_active_tags(), 0b01);
            assert_eq!(jwm.state.monitors[monitor].sel, selected);
            assert!(jwm.state.clients[target].state.is_hidden);
            assert_eq!(jwm.state.clients[target].state.minimized_order, 7);
            assert!(jwm.reveal_and_focus(&mut backend, window).is_err());
        }
    }

    #[test]
    fn net_active_window_reveals_a_minimized_window_on_another_tag() {
        let (mut jwm, target, target_window) = jwm_with_hidden_activation_target();
        let mut backend = RenderSpyBackend::new();

        jwm.handle_event(
            &mut backend,
            BackendEvent::ActiveWindowMessage {
                window: target_window,
            },
        )
        .unwrap();

        assert_activation_revealed_target(&jwm, target);
    }

    #[test]
    fn manager_owned_unmaps_keep_the_client_managed_for_every_reason() {
        for reason in [
            ManagedUnmapReason::SwallowDiscard,
            ManagedUnmapReason::IconifyRetain { generation: 17 },
        ] {
            let (mut jwm, target, target_window) = jwm_with_hidden_activation_target();
            let mut backend = RenderSpyBackend::new();

            jwm.handle_event(
                &mut backend,
                BackendEvent::WindowManagerUnmapped {
                    window: target_window,
                    reason,
                },
            )
            .unwrap();

            assert_eq!(jwm.wintoclient(target_window), Some(target));
        }
    }

    #[test]
    fn configure_unmap_reconverges_a_hidden_client_to_iconic_state() {
        let (mut jwm, target, target_window) = jwm_with_hidden_activation_target();
        let mut backend = RenderSpyBackend::new();
        backend.property_ops.wm_state.store(
            i64::from(crate::jwm::types::NORMAL_STATE),
            AtomicOrdering::Relaxed,
        );

        jwm.handle_event(
            &mut backend,
            BackendEvent::WindowUnmapped {
                window: target_window,
                from_configure: true,
            },
        )
        .unwrap();

        assert_eq!(jwm.wintoclient(target_window), Some(target));
        assert_eq!(
            backend.property_ops.wm_state.load(AtomicOrdering::Relaxed),
            i64::from(crate::jwm::types::ICONIC_STATE)
        );
    }

    #[test]
    fn mapped_hidden_ineligible_client_retires_the_late_live_visual() {
        let (mut jwm, target, target_window) = jwm_with_hidden_activation_target();
        let mut backend = RenderSpyBackend::new();
        jwm.state.clients[target].state.skip_taskbar = true;

        jwm.handle_event(&mut backend, BackendEvent::WindowMapped(target_window))
            .unwrap();

        assert!(jwm.state.clients[target].state.is_hidden);
        assert_eq!(backend.compositor_forgotten_visuals, vec![target_window]);
        assert!(backend.compositor_minimized_updates.is_empty());
    }

    #[test]
    fn external_unmap_still_withdraws_and_unmanages_the_client() {
        let (mut jwm, _target, target_window) = jwm_with_hidden_activation_target();
        let mut backend = RenderSpyBackend::new();

        jwm.handle_event(
            &mut backend,
            BackendEvent::WindowUnmapped {
                window: target_window,
                from_configure: false,
            },
        )
        .unwrap();

        assert_eq!(jwm.wintoclient(target_window), None);
    }

    #[test]
    fn foreign_toplevel_activate_reveals_a_minimized_window_on_another_tag() {
        let (mut jwm, target, target_window) = jwm_with_hidden_activation_target();
        let mut backend = RenderSpyBackend::new();

        jwm.handle_event(
            &mut backend,
            BackendEvent::ForeignToplevelActivate(target_window),
        )
        .unwrap();

        assert_activation_revealed_target(&jwm, target);
    }

    #[test]
    fn foreign_toplevel_unminimize_reveals_a_minimized_window_on_another_tag() {
        let (mut jwm, target, target_window) = jwm_with_hidden_activation_target();
        let mut backend = RenderSpyBackend::new();
        jwm.schedule_hidden_client_park_retry(target, std::time::Instant::now());
        assert!(jwm.has_hidden_client_park_retry(target));
        backend
            .property_ops
            .ewmh_hidden
            .store(true, AtomicOrdering::Relaxed);
        backend.property_ops.wm_state.store(
            i64::from(crate::jwm::types::ICONIC_STATE),
            AtomicOrdering::Relaxed,
        );

        jwm.handle_event(
            &mut backend,
            BackendEvent::ForeignToplevelSetMinimized(target_window, false),
        )
        .unwrap();

        assert_activation_revealed_target(&jwm, target);
        assert!(!jwm.has_hidden_client_park_retry(target));
        assert_eq!(
            backend.property_ops.wm_state.load(AtomicOrdering::Relaxed),
            i64::from(crate::jwm::types::NORMAL_STATE)
        );
        assert!(
            !backend
                .property_ops
                .ewmh_hidden
                .load(AtomicOrdering::Relaxed)
        );
    }

    #[test]
    fn ewmh_hidden_remove_reveals_a_minimized_window_on_another_tag() {
        let (mut jwm, target, target_window) = jwm_with_hidden_activation_target();
        let mut backend = RenderSpyBackend::new();
        backend
            .property_ops
            .ewmh_hidden
            .store(true, AtomicOrdering::Relaxed);
        backend.property_ops.wm_state.store(
            i64::from(crate::jwm::types::ICONIC_STATE),
            AtomicOrdering::Relaxed,
        );

        jwm.on_window_state_request(
            &mut backend,
            target_window,
            NetWmAction::Remove,
            NetWmState::Hidden,
        );

        assert_activation_revealed_target(&jwm, target);
        assert_eq!(
            backend.property_ops.wm_state.load(AtomicOrdering::Relaxed),
            i64::from(crate::jwm::types::NORMAL_STATE)
        );
        assert!(
            !backend
                .property_ops
                .ewmh_hidden
                .load(AtomicOrdering::Relaxed)
        );
    }

    #[test]
    fn repeated_external_unminimize_does_not_activate_an_off_tag_visible_client() {
        let (mut jwm, target, target_window) = jwm_with_hidden_activation_target();
        let monitor = jwm.state.clients[target].mon.unwrap();
        let current = jwm.state.monitors[monitor].sel.expect("current selection");
        jwm.state.clients[target].state.is_hidden = false;
        jwm.state.clients[target].state.minimized_order = 0;
        let mut backend = RenderSpyBackend::new();

        jwm.handle_event(
            &mut backend,
            BackendEvent::ForeignToplevelSetMinimized(target_window, false),
        )
        .unwrap();

        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), 0b01);
        assert_eq!(jwm.state.monitors[monitor].sel, Some(current));
        assert_eq!(jwm.get_selected_client_key(), Some(current));
    }

    #[test]
    fn x11_map_request_deiconifies_a_managed_window_across_monitor_and_tag() {
        let (mut jwm, target, target_window, _) = jwm_with_cross_monitor_hidden_map_target();
        let target_monitor = jwm.state.clients[target].mon.unwrap();
        let mut backend = RenderSpyBackend::new();
        backend.x11_client_list = true;
        backend
            .property_ops
            .ewmh_hidden
            .store(true, AtomicOrdering::Relaxed);
        backend.property_ops.wm_state.store(
            i64::from(crate::jwm::types::ICONIC_STATE),
            AtomicOrdering::Relaxed,
        );

        // Both X11 transports bridge any MapRequest they receive to
        // WindowCreated. This is a dispatcher regression, not an end-to-end
        // XMapWindow test: an off-screen minimized client remains mapped, so
        // an ordinary XMapWindow normally emits no request. A duplicate queued
        // or synthetic request must still avoid replaying reverse Genie.
        for _ in 0..2 {
            jwm.handle_event(&mut backend, BackendEvent::WindowCreated(target_window))
                .unwrap();
        }

        assert_activation_revealed_target(&jwm, target);
        assert_eq!(jwm.state.sel_mon, Some(target_monitor));
        assert_eq!(
            backend.property_ops.wm_state.load(AtomicOrdering::Relaxed),
            i64::from(crate::jwm::types::NORMAL_STATE)
        );
        assert!(
            !backend
                .property_ops
                .ewmh_hidden
                .load(AtomicOrdering::Relaxed)
        );
        assert_eq!(
            backend.compositor_minimized_updates,
            vec![(target_window, false)]
        );
    }

    #[test]
    fn native_window_created_duplicate_does_not_deiconify_a_dock_item() {
        let (mut jwm, target, target_window, source) = jwm_with_cross_monitor_hidden_map_target();
        let source_monitor = jwm.state.clients[source].mon;
        let mut backend = RenderSpyBackend::new();
        backend
            .property_ops
            .ewmh_hidden
            .store(true, AtomicOrdering::Relaxed);
        backend.property_ops.wm_state.store(
            i64::from(crate::jwm::types::ICONIC_STATE),
            AtomicOrdering::Relaxed,
        );

        // Native Wayland uses WindowCreated for a lifecycle notification, not
        // an ICCCM map request, and does not advertise `_NET_CLIENT_LIST`.
        jwm.handle_event(&mut backend, BackendEvent::WindowCreated(target_window))
            .unwrap();

        assert!(jwm.state.clients[target].state.is_hidden);
        assert_eq!(jwm.state.sel_mon, source_monitor);
        assert_eq!(jwm.get_selected_client_key(), Some(source));
        assert_eq!(
            backend.property_ops.wm_state.load(AtomicOrdering::Relaxed),
            i64::from(crate::jwm::types::ICONIC_STATE)
        );
        assert!(
            backend
                .property_ops
                .ewmh_hidden
                .load(AtomicOrdering::Relaxed)
        );
        assert!(backend.compositor_minimized_updates.is_empty());
    }

    #[test]
    fn output_change_withdraws_physical_dock_targets_before_relayout() {
        use crate::core::models::WMClient;

        let mut jwm = empty_jwm();
        let mut monitor = jwm.createmon(true);
        monitor.num = 3;
        monitor.geometry.m_w = 1920;
        monitor.geometry.m_h = 1080;
        monitor.geometry.w_w = 1920;
        monitor.geometry.w_h = 1080;
        let monitor_key = jwm.insert_monitor(monitor);
        let output_id = OutputId(77);
        jwm.state.output_map.insert(monitor_key, output_id);
        jwm.state.sel_mon = Some(monitor_key);

        let window = WindowId::from_raw(0x303);
        let mut client = WMClient::new(window);
        client.mon = Some(monitor_key);
        client.state.tags = 1;
        client.state.is_hidden = true;
        let client_key = jwm.insert_client(client);
        jwm.attach_to_monitor(client_key, monitor_key);

        jwm.minimized_dock_shelves
            .insert(3, CompositorRect::new(1700.0, 4.0, 180.0, 36.0));
        jwm.active_minimized_preview = Some((3, window));

        let mut backend = RenderSpyBackend::new();
        jwm.handle_output_changed(
            &mut backend,
            OutputInfo {
                id: output_id,
                name: "Virtual-1".into(),
                x: -1280,
                y: 20,
                width: 1280,
                height: 720,
                scale: 1.5,
                refresh_rate: 60_000,
                transform: 0,
                hdr_capable: false,
                hdr_metadata: None,
                identity: crate::backend::api::OutputIdentity::connector_only("Virtual-1"),
                physical_width_mm: 0,
                physical_height_mm: 0,
                preferred_width: 0,
                preferred_height: 0,
                preferred_refresh_mhz: 0,
            },
        )
        .unwrap();

        assert!(!jwm.minimized_dock_shelves.contains_key(&3));
        assert_eq!(jwm.active_minimized_preview, None);
        assert_eq!(backend.dock_preview_updates, vec![(None, None)]);
        assert_eq!(backend.dock_geometry_updates, vec![(window, None)]);
        assert!(jwm.pending_bar_updates.contains(&3));
        let geometry = &jwm.state.monitors[monitor_key].geometry;
        assert_eq!(
            (geometry.m_x, geometry.m_y, geometry.m_w, geometry.m_h),
            (-1280, 20, 1280, 720)
        );
    }

    #[test]
    fn hidden_bars_neither_launch_nor_wake_until_the_active_tag_requests_them() {
        let mut jwm = empty_jwm();
        let mut monitor = jwm.createmon(false);
        monitor.num = 5;
        let key = jwm.insert_monitor(monitor);
        let now = std::time::Instant::now();
        let mut backend = RenderSpyBackend::new();
        assert_eq!(jwm.secondary_bar_next_wakeup(now), None);
        jwm.ensure_secondary_bars_running(&mut backend, now);
        assert!(jwm.secondary_bars.is_empty());
        assert!(jwm.secondary_bar_failures.is_empty());
        jwm.note_secondary_bar_failure(5, now, "previous attempt");
        let delay = std::time::Duration::from_secs(5);
        assert_eq!(jwm.secondary_bar_next_wakeup(now + delay), None);
        jwm.ensure_secondary_bars_running(&mut backend, now);
        let tags = jwm.state.monitors[key].pertag.as_mut().unwrap();
        tags.show_bars[tags.cur_tag] = true;
        assert_eq!(jwm.secondary_bar_next_wakeup(now), Some(delay));
        assert_eq!(
            jwm.secondary_bar_next_wakeup(now + delay),
            Some(std::time::Duration::ZERO)
        );
    }

    #[test]
    fn failed_bar_cleanup_withdraws_overlays_and_arms_bounded_retry() {
        use crate::core::models::WMClient;

        let mut jwm = empty_jwm();
        let mut monitor = jwm.createmon(true);
        monitor.num = 5;
        let monitor_key = jwm.insert_monitor(monitor);

        let window = WindowId::from_raw(0x505);
        let mut client = WMClient::new(window);
        client.mon = Some(monitor_key);
        client.state.tags = 1;
        client.state.is_hidden = true;
        let client_key = jwm.insert_client(client);
        jwm.attach_to_monitor(client_key, monitor_key);
        jwm.minimized_dock_shelves
            .insert(5, CompositorRect::new(10.0, 20.0, 100.0, 30.0));
        jwm.active_minimized_preview = Some((5, window));

        let mut backend = RenderSpyBackend::new();
        let now = std::time::Instant::now();
        jwm.handle_secondary_bar_failure(&mut backend, 5, now, "test crash");

        assert_eq!(backend.dock_preview_updates, vec![(None, None)]);
        assert_eq!(backend.dock_geometry_updates, vec![(window, None)]);
        assert!(!jwm.minimized_dock_shelves.contains_key(&5));
        assert_eq!(jwm.secondary_bar_failures.get(&5), Some(&1));
        assert_eq!(
            jwm.secondary_bar_retry_after.get(&5).copied(),
            now.checked_add(std::time::Duration::from_secs(5))
        );
        assert_eq!(
            jwm.secondary_bar_next_wakeup(now),
            Some(std::time::Duration::from_secs(5))
        );
        assert_eq!(
            jwm.secondary_bar_next_wakeup(now + std::time::Duration::from_secs(5)),
            Some(std::time::Duration::ZERO)
        );
    }

    #[test]
    fn bar_health_deadline_and_sigchld_force_the_same_supervisor_path() {
        let mut jwm = empty_jwm();
        let mut monitor = jwm.createmon(true);
        monitor.num = 5;
        jwm.insert_monitor(monitor);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = format!("/tmp/jwm-bar-health-{}-{nonce}", std::process::id());
        let ring = std::sync::Arc::new(
            xbar_core::shared_structures::SharedRingBufferOptions::new()
                .create(&path)
                .unwrap(),
        );
        let mut child = std::process::Command::new("/bin/true").spawn().unwrap();
        child.wait().unwrap();
        let now = std::time::Instant::now();
        jwm.secondary_bars.insert(
            5,
            crate::jwm::types::SecondaryBarInstance {
                monitor_id: 5,
                launch_config: crate::jwm::types::BarLaunchConfig::for_monitor(
                    &crate::config::CONFIG.load(),
                    5,
                ),
                last_strut: None,
                tag_targets: Default::default(),
                shmem: ring,
                command_notifier: None,
                pid: child.id(),
                child,
                client_key: None,
                window: Some(WindowId::from_raw(0x505)),
                has_focus: false,
                last_spawn: now,
                next_health_check: now + std::time::Duration::from_secs(1),
            },
        );
        assert_eq!(
            jwm.secondary_bar_next_wakeup(now),
            Some(std::time::Duration::from_secs(1))
        );
        assert_eq!(
            jwm.secondary_bar_next_wakeup(now + std::time::Duration::from_secs(1)),
            Some(std::time::Duration::ZERO)
        );

        let mut backend = RenderSpyBackend::new();
        jwm.on_child_process_exited(&mut backend);
        assert!(!jwm.secondary_bars.contains_key(&5));
        assert_eq!(jwm.secondary_bar_failures.get(&5), Some(&1));
        assert!(jwm.secondary_bar_retry_after.contains_key(&5));
    }

    #[test]
    fn stopped_bar_notifier_revokes_async_readiness_and_is_removed() {
        let mut jwm = empty_jwm();
        jwm.async_update_notifier =
            Some(crate::backend::update_notifier::AsyncUpdateNotifier::new().unwrap());
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = format!(
            "/tmp/jwm-bar-readiness-health-{}-{nonce}",
            std::process::id()
        );
        let ring = std::sync::Arc::new(
            xbar_core::shared_structures::SharedRingBufferOptions::new()
                .command_capacity(8)
                .adaptive_poll_spins(0)
                .create(&path)
                .unwrap(),
        );
        let notifier =
            xbar_core::SharedEventNotifier::for_commands(std::sync::Arc::clone(&ring), true)
                .unwrap();
        let mut child = std::process::Command::new("/bin/true").spawn().unwrap();
        child.wait().unwrap();
        let now = std::time::Instant::now();
        jwm.secondary_bars.insert(
            5,
            crate::jwm::types::SecondaryBarInstance {
                monitor_id: 5,
                launch_config: crate::jwm::types::BarLaunchConfig::for_monitor(
                    &crate::config::CONFIG.load(),
                    5,
                ),
                last_strut: None,
                tag_targets: Default::default(),
                shmem: ring,
                command_notifier: Some(notifier),
                pid: child.id(),
                child,
                client_key: None,
                window: Some(WindowId::from_raw(0x505)),
                has_focus: false,
                last_spawn: now,
                next_health_check: now + std::time::Duration::from_secs(1),
            },
        );

        assert!(<Jwm as EventHandler>::async_update_readiness_healthy(&jwm));
        jwm.secondary_bars[&5]
            .command_notifier
            .as_ref()
            .unwrap()
            .request_shutdown();
        assert!(
            !<Jwm as EventHandler>::async_update_readiness_healthy(&jwm),
            "a stopped bridge must restore the X11 idle safety poll"
        );

        jwm.process_commands_from_status_bar(&mut RenderSpyBackend::new());
        assert!(jwm.secondary_bars[&5].command_notifier.is_none());
    }

    /// The Wi-Fi forget slot is registered with the readiness hub like every
    /// other background-job slot: until its completion can wake the loop,
    /// the idle poll fallback must stay.
    #[test]
    fn a_parked_wifi_forget_is_registered_with_the_readiness_hub() {
        let mut jwm = empty_jwm();
        assert!(jwm.background_job_readiness_is_complete());

        jwm.features.wifi_forget = Some(crate::jwm::features::connectivity::BackgroundJob::spawn(
            || Ok::<String, String>("done".into()),
        ));
        assert!(
            !jwm.background_job_readiness_is_complete(),
            "an untracked forget must keep the idle poll fallback"
        );

        jwm.async_update_notifier =
            Some(crate::backend::update_notifier::AsyncUpdateNotifier::new().unwrap());
        let job = crate::jwm::features::connectivity::BackgroundJob::spawn(|| {
            Ok::<String, String>("done".into())
        });
        jwm.features.wifi_forget = Some(jwm.track_background_job(job));
        assert!(
            jwm.background_job_readiness_is_complete(),
            "a tracked forget rides the readiness hub like every other slot"
        );
    }

    /// Screenshot completion watchers are the same class of slot: dropping
    /// the composited idle poll is only safe once every watcher can wake the
    /// loop, so an untracked capture follow-up must restore the safety net.
    #[test]
    fn a_parked_screenshot_completion_is_registered_with_the_readiness_hub() {
        let mut jwm = empty_jwm();
        assert!(jwm.background_job_readiness_is_complete());

        jwm.features.screenshot_completions.push(
            crate::jwm::features::connectivity::BackgroundJob::spawn(|| {
                crate::jwm::features::screenshot::ScreenshotCompletion::Failed("test".into())
            })
            .into(),
        );
        assert!(
            !jwm.background_job_readiness_is_complete(),
            "an untracked screenshot completion must keep the idle poll fallback"
        );

        jwm.async_update_notifier =
            Some(crate::backend::update_notifier::AsyncUpdateNotifier::new().unwrap());
        let job = crate::jwm::features::connectivity::BackgroundJob::spawn(|| {
            crate::jwm::features::screenshot::ScreenshotCompletion::Failed("test".into())
        });
        jwm.features.screenshot_completions = vec![jwm.track_background_job(job).into()];
        assert!(
            jwm.background_job_readiness_is_complete(),
            "a tracked screenshot completion rides the readiness hub"
        );
    }

    /// The wallpaper picker's directory listing is one more background-job
    /// slot: a listing that cannot wake the loop must keep the idle poll, or
    /// an open picker would sit on "scanning" until unrelated input arrived.
    #[test]
    fn a_parked_wallpaper_listing_is_registered_with_the_readiness_hub() {
        let mut jwm = empty_jwm();
        assert!(jwm.background_job_readiness_is_complete());

        jwm.features.wallpaper_listing =
            Some(crate::jwm::features::connectivity::BackgroundJob::spawn(
                || (std::path::PathBuf::new(), Vec::new()).into(),
            ));
        assert!(
            !jwm.background_job_readiness_is_complete(),
            "an untracked wallpaper listing must keep the idle poll fallback"
        );

        jwm.async_update_notifier =
            Some(crate::backend::update_notifier::AsyncUpdateNotifier::new().unwrap());
        let job = crate::jwm::features::connectivity::BackgroundJob::spawn(|| {
            (std::path::PathBuf::new(), Vec::new()).into()
        });
        jwm.features.wallpaper_listing = Some(jwm.track_background_job(job));
        assert!(
            jwm.background_job_readiness_is_complete(),
            "a tracked wallpaper listing rides the readiness hub"
        );
    }

    #[test]
    fn native_wallpaper_work_uses_readiness_and_releases_the_idle_poll_after_completion() {
        use crate::jwm::features::connectivity::BackgroundJob;
        let mut jwm = empty_jwm();
        let (job, _finish) = BackgroundJob::controlled_for_test();
        jwm.features.native_root_job = Some(job);
        assert!(
            !jwm.background_job_readiness_is_complete(),
            "an untracked native fill or decode must retain the polling fallback"
        );
        jwm.async_update_notifier =
            Some(crate::backend::update_notifier::AsyncUpdateNotifier::new().unwrap());
        let job = jwm.features.native_root_job.take().unwrap();
        jwm.features.native_root_job = Some(jwm.track_background_job(job));
        assert!(jwm.background_job_readiness_is_complete());
        jwm.features.native_root_job = None;
        assert!(jwm.background_job_readiness_is_complete());
    }

    #[test]
    fn media_workers_keep_idle_poll_until_readiness_is_registered() {
        use crate::jwm::features::connectivity::BackgroundJob;
        let mut jwm = empty_jwm();
        let (scan, _publish) = BackgroundJob::controlled_for_test();
        jwm.features.media_library.scans[0] = Some(scan);
        assert!(!jwm.background_job_readiness_is_complete());
        jwm.async_update_notifier =
            Some(crate::backend::update_notifier::AsyncUpdateNotifier::new().unwrap());
        let scan = jwm.features.media_library.scans[0].take().unwrap();
        jwm.features.media_library.scans[0] = Some(jwm.track_background_job(scan));
        assert!(jwm.background_job_readiness_is_complete());
        let (launch, _finish) = BackgroundJob::controlled_for_test();
        jwm.features.media_library.launch = Some(launch);
        assert!(!jwm.background_job_readiness_is_complete());
        let launch = jwm.features.media_library.launch.take().unwrap();
        jwm.features.media_library.launch = Some(jwm.track_background_job(launch));
        assert!(jwm.background_job_readiness_is_complete());
    }

    /// A key-stopped microphone recording finishes its file on a worker that
    /// cannot wake the loop; the maintenance tick is what adopts its outcome,
    /// so the loop keeps waking at frame rate until the worker returns.
    #[test]
    fn chord_deadline_participates_in_maintenance_without_a_second_keypress() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        backend.compositor_enabled = false;
        // Same non-composited, empty spy setup as the existing maintenance tests.
        // No outputs, bars, native-wallpaper support or connectivity jobs exist.
        let before = std::time::Instant::now();
        EventHandler::update(&mut jwm, &mut backend).unwrap();
        assert!(jwm.maintenance_next_wakeup_at(before) > FRAME_INTERVAL);
        let deadline = before + std::time::Duration::from_millis(5);
        jwm.chord_armed_until = Some(deadline);
        assert_eq!(
            jwm.maintenance_next_wakeup_at(before),
            std::time::Duration::from_millis(5)
        );
        assert_eq!(
            jwm.maintenance_next_wakeup_at(deadline),
            std::time::Duration::ZERO
        );
    }

    #[test]
    fn expired_chord_releases_the_keyboard_on_update_without_another_key() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        backend.compositor_enabled = false;
        jwm.chord_compiled = Some(crate::config::CompiledChord {
            leader: (Mods::empty(), u32::from(b'z')),
            timeout: std::time::Duration::from_millis(100),
            bindings: Vec::new(),
        });
        jwm.on_key_press_internal(&mut backend, b'z', 0).unwrap();
        assert_eq!(
            backend.key_ops.keyboard_grabs.load(AtomicOrdering::Relaxed),
            1
        );
        jwm.chord_armed_until =
            Some(std::time::Instant::now() - std::time::Duration::from_millis(1));
        EventHandler::update(&mut jwm, &mut backend).unwrap();
        assert!(
            jwm.chord_armed_until.is_none(),
            "a timed-out chord cannot retain an active grab"
        );
        assert_eq!(
            backend
                .key_ops
                .keyboard_ungrabs
                .load(AtomicOrdering::Relaxed),
            1
        );
    }

    #[test]
    fn chord_cleanup_preserves_a_modal_that_took_over_the_keyboard() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let now = std::time::Instant::now();
        jwm.chord_armed_until = Some(now);
        jwm.features.system_ui = crate::jwm::features::SystemUiState::lock();
        jwm.expire_chord(&mut backend, now);
        assert!(jwm.chord_armed_until.is_none());
        assert_eq!(
            backend
                .key_ops
                .keyboard_ungrabs
                .load(AtomicOrdering::Relaxed),
            0
        );
        assert!(jwm.features.system_ui.is_locked());
        // The reload path uses this same cleanup, without waiting for expiry.
        jwm.chord_armed_until = Some(now + std::time::Duration::from_secs(1));
        jwm.cancel_chord(&mut backend);
        assert_eq!(
            backend
                .key_ops
                .keyboard_ungrabs
                .load(AtomicOrdering::Relaxed),
            0
        );
        jwm.features.system_ui.cancel();
        jwm.chord_armed_until = Some(now);
        jwm.cancel_chord(&mut backend);
        jwm.cancel_chord(&mut backend);
        assert_eq!(
            backend
                .key_ops
                .keyboard_ungrabs
                .load(AtomicOrdering::Relaxed),
            1
        );
    }

    #[test]
    fn an_active_audio_clock_gets_a_one_second_maintenance_deadline() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        backend.compositor_enabled = false;
        let now = std::time::Instant::now();
        EventHandler::update(&mut jwm, &mut backend).unwrap();
        let idle_deadline = jwm.maintenance_next_wakeup_at(now);
        assert_eq!(audio_recording_maintenance_interval(false, false), None);
        assert_eq!(
            audio_recording_maintenance_interval(true, false),
            Some(std::time::Duration::from_secs(1))
        );
        assert_eq!(
            audio_recording_maintenance_interval(false, true),
            Some(FRAME_INTERVAL)
        );
        assert_eq!(
            audio_recording_maintenance_interval(true, true),
            Some(FRAME_INTERVAL)
        );
        jwm.features.audio_recording.active = true;
        jwm.features.audio_recording.started_at = Some(now);
        assert_eq!(
            jwm.maintenance_next_wakeup_at(now),
            idle_deadline.min(std::time::Duration::from_secs(1))
        );
        jwm.features.audio_recording.active = false;
        assert!(!jwm.features.audio_recording.is_finalizing());
        assert_eq!(jwm.maintenance_next_wakeup_at(now), idle_deadline);
    }

    #[test]
    fn a_finalizing_audio_recording_keeps_the_maintenance_tick_scheduled() {
        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        backend.compositor_enabled = false;
        // Taken before the update so every periodic deadline it arms is a
        // full interval away from here, whatever the machine's speed.
        let before = std::time::Instant::now();
        EventHandler::update(&mut jwm, &mut backend).unwrap();
        assert!(
            jwm.maintenance_next_wakeup_at(before) > FRAME_INTERVAL,
            "nothing is due at frame rate before the recording stops"
        );

        let (release, finalize) = std::sync::mpsc::channel::<()>();
        jwm.features.audio_recording =
            crate::jwm::features::audio_recording::AudioRecordingState::recording_for_test(
                "jwm-finalizing-tick.wav",
                move |_stop| {
                    // The bound only keeps a regression from hanging.
                    let _ = finalize.recv_timeout(std::time::Duration::from_secs(30));
                    Ok(())
                },
            );
        assert_eq!(jwm.features.audio_recording.begin_stop(), None);
        assert!(jwm.features.audio_recording.is_finalizing());
        assert!(
            jwm.maintenance_next_wakeup_at(before) <= FRAME_INTERVAL,
            "the tick must come back for the finalizing worker"
        );

        release.send(()).unwrap();
        while jwm.features.audio_recording.is_finalizing() {
            jwm.poll_audio_recording(&mut backend);
            std::thread::yield_now();
        }
        assert!(
            jwm.maintenance_next_wakeup_at(before) > FRAME_INTERVAL,
            "a settled recording stops holding the tick at frame rate"
        );
    }

    #[test]
    fn orphan_bar_is_retired_before_a_mapping_bar_blocks_creation() {
        let mut jwm = empty_jwm();
        let mut monitor = jwm.createmon(true);
        monitor.num = 0;
        jwm.insert_monitor(monitor);
        let now = std::time::Instant::now();
        for monitor_id in [0, 9] {
            let path = format!("/tmp/jwm-bar-orphan-{}-{monitor_id}", std::process::id());
            let ring = std::sync::Arc::new(
                xbar_core::shared_structures::SharedRingBufferOptions::new()
                    .reclaim_stale(true)
                    .open_or_create(&path)
                    .unwrap(),
            );
            let mut child = std::process::Command::new("/bin/true").spawn().unwrap();
            child.wait().unwrap();
            jwm.secondary_bars.insert(
                monitor_id,
                crate::jwm::types::SecondaryBarInstance {
                    monitor_id,
                    launch_config: crate::jwm::types::BarLaunchConfig::for_monitor(
                        &crate::config::CONFIG.load(),
                        monitor_id,
                    ),
                    last_strut: None,
                    tag_targets: Default::default(),
                    shmem: ring,
                    command_notifier: None,
                    pid: child.id(),
                    child,
                    client_key: None,
                    window: None,
                    has_focus: false,
                    last_spawn: now,
                    next_health_check: now + std::time::Duration::from_secs(1),
                },
            );
        }
        assert_eq!(
            jwm.secondary_bar_next_wakeup(now),
            Some(std::time::Duration::ZERO)
        );

        let mut backend = RenderSpyBackend::new();
        jwm.ensure_secondary_bars_running(&mut backend, now);

        assert!(jwm.secondary_bars.contains_key(&0));
        assert!(!jwm.secondary_bars.contains_key(&9));
        assert!(
            jwm.secondary_bar_next_wakeup(now)
                .is_some_and(|delay| !delay.is_zero())
        );
        jwm.retire_secondary_bar(&mut backend, 0);
    }

    #[test]
    fn non_tail_hotplug_reuses_the_free_monitor_number_without_collision() {
        let mut jwm = empty_jwm();
        let mut first = jwm.createmon(true);
        first.num = 0;
        let first_key = jwm.insert_monitor(first);
        let mut second = jwm.createmon(true);
        second.num = 1;
        let second_key = jwm.insert_monitor(second);
        let first_output = OutputId(10);
        jwm.state.output_map.insert(first_key, first_output);
        jwm.state.output_map.insert(second_key, OutputId(11));
        jwm.state.sel_mon = Some(second_key);

        let mut backend = RenderSpyBackend::new();
        jwm.handle_output_removed(&mut backend, first_output)
            .unwrap();
        jwm.add_monitor(OutputInfo {
            id: OutputId(12),
            name: "Virtual-3".into(),
            x: 1920,
            y: 0,
            width: 1920,
            height: 1080,
            scale: 1.0,
            refresh_rate: 60_000,
            transform: 0,
            hdr_capable: false,
            hdr_metadata: None,
            identity: crate::backend::api::OutputIdentity::connector_only("Virtual-3"),
            physical_width_mm: 0,
            physical_height_mm: 0,
            preferred_width: 0,
            preferred_height: 0,
            preferred_refresh_mhz: 0,
        });

        let mut nums: Vec<_> = jwm
            .state
            .monitors
            .values()
            .map(|monitor| monitor.num)
            .collect();
        nums.sort_unstable();
        assert_eq!(nums, vec![0, 1]);
        assert_ne!(jwm.get_monitor_by_id(0), jwm.get_monitor_by_id(1));
        assert!(jwm.get_monitor_by_id(0).is_some());
        assert!(jwm.get_monitor_by_id(1).is_some());
    }

    fn current_layout(jwm: &Jwm) -> crate::core::layout::LayoutEnum {
        let key = jwm.state.sel_mon.unwrap();
        let monitor = jwm.state.monitors.get(key).unwrap();
        (*monitor.lt).clone()
    }

    #[test]
    fn layout_picker_tick_dismisses_a_preview_after_monitor_switch() {
        use crate::core::layout::LayoutEnum;
        use std::rc::Rc;
        let (mut jwm, left, right) = jwm_with_two_monitors();
        let mut backend = RenderSpyBackend::new();
        let left_tag = jwm.state.monitors[left].pertag.as_ref().unwrap().cur_tag;
        let right_tag = jwm.state.monitors[right].pertag.as_ref().unwrap().cur_tag;
        jwm.set_new_layout(left, &Rc::new(LayoutEnum::TILE), left_tag);
        jwm.set_new_layout(right, &Rc::new(LayoutEnum::MONOCLE), right_tag);
        jwm.layout_picker(&mut backend, &WMArgEnum::Int(1)).unwrap();
        jwm.focusmon(&mut backend, &WMArgEnum::Int(1)).unwrap();
        jwm.tick_layout_picker(&mut backend, std::time::Instant::now());
        assert!(jwm.features.system_ui.layout_picker().is_none());
        assert_eq!(*jwm.state.monitors[left].lt, LayoutEnum::TILE);
        assert_eq!(*jwm.state.monitors[right].lt, LayoutEnum::MONOCLE);
    }

    #[test]
    fn layout_picker_wheel_before_the_next_tick_cannot_step_a_different_monitor() {
        let (mut jwm, left, right) = jwm_with_two_monitors();
        let mut backend = RenderSpyBackend::new();
        let original = current_layout(&jwm);
        jwm.layout_picker(&mut backend, &WMArgEnum::Int(1)).unwrap();
        assert_ne!(current_layout(&jwm), original);
        jwm.focusmon(&mut backend, &WMArgEnum::Int(1)).unwrap();
        assert_eq!(jwm.state.sel_mon, Some(right));
        let destination = jwm.state.monitors[right].clone();

        // The wheel press reaches the old strip before the frame tick.
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            5,
            0,
        );
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(*jwm.state.monitors[left].lt, original);
        assert_eq!(jwm.state.monitors[right], destination);

        // A fresh cycle on the destination still works normally.
        jwm.cyclelayout(&mut backend, &WMArgEnum::Int(1)).unwrap();
        assert_eq!(&current_layout(&jwm), destination.lt.cycle_next());
        assert_eq!(*jwm.state.monitors[left].lt, original);
    }

    #[test]
    fn layout_picker_cycle_after_a_tag_switch_only_cancels_the_old_preview() {
        use crate::core::layout::LayoutEnum;
        let (mut jwm, mut backend, monitor) = picker_with_tile_and_grid_history();
        jwm.layout_picker(&mut backend, &WMArgEnum::Int(1)).unwrap();
        jwm.view(&mut backend, &WMArgEnum::UInt(2)).unwrap();
        let destination = current_layout(&jwm);
        let previous = jwm.state.monitors[monitor].prev_lt.clone();

        jwm.cyclelayout(&mut backend, &WMArgEnum::Int(-1)).unwrap();
        assert!(!jwm.features.system_ui.is_active());
        let mon = &jwm.state.monitors[monitor];
        assert_eq!(*mon.lt, destination);
        assert_eq!(mon.prev_lt, previous);
        let pertag = mon.pertag.as_ref().unwrap();
        assert_eq!(pertag.cur_tag, 2);
        assert_eq!(*pertag.lts[1], LayoutEnum::TILE);
        assert_eq!(*pertag.prev_lts[1], LayoutEnum::GRID);
    }

    fn picker_with_tile_and_grid_history() -> (Jwm, RenderSpyBackend, crate::jwm::MonitorKey) {
        use crate::core::layout::LayoutEnum;
        use std::rc::Rc;
        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        let monitor = jwm.state.sel_mon.unwrap();
        // The minimal monitor starts at slot 0 with an empty tag mask. Enter
        // tag 1 before saving history so view(1) returns to the picker owner.
        jwm.view(&mut backend, &WMArgEnum::UInt(1)).unwrap();
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), 1);
        assert_eq!(
            jwm.state.monitors[monitor].pertag.as_ref().unwrap().cur_tag,
            1
        );
        jwm.setlayout(&mut backend, &WMArgEnum::Layout(Rc::new(LayoutEnum::GRID)))
            .unwrap();
        jwm.setlayout(&mut backend, &WMArgEnum::Layout(Rc::new(LayoutEnum::TILE)))
            .unwrap();
        jwm.layout_picker(&mut backend, &WMArgEnum::Int(0)).unwrap();
        (jwm, backend, monitor)
    }

    #[test]
    fn layout_picker_comparison_defers_to_panel_bindings_and_restores_history() {
        use crate::core::layout::LayoutEnum;
        use crate::jwm::types::WMKey;
        for (mods, key) in [(Mods::empty(), keys::KEY_c), (Mods::CONTROL, keys::KEY_Tab)] {
            let (mut jwm, mut backend, monitor) = picker_with_tile_and_grid_history();
            jwm.key_bindings = vec![WMKey::new(
                Mods::empty(),
                keys::KEY_c,
                Some(Jwm::control_center),
                WMArgEnum::Int(0),
            )];
            if key == keys::KEY_Tab {
                jwm.key_bindings.push(WMKey::new(
                    mods,
                    key,
                    Some(Jwm::control_center),
                    WMArgEnum::Int(0),
                ));
            }
            jwm.preview_layout_picker_cell(&mut backend, LayoutEnum::DECK.cycle_index());
            let overlay = backend.system_ui_updates.last().unwrap().as_ref().unwrap();
            assert_eq!(
                overlay.hint.contains("Ctrl+Tab  compare"),
                key == keys::KEY_c
            );
            assert!(!overlay.hint.contains("C  compare"));
            backend.key_ops.release_keysym = Some(key);
            let state = (mods | Mods::CAPS | Mods::NUMLOCK).bits();
            jwm.on_key_press_internal_with_repeat(&mut backend, 1, state, true)
                .unwrap();
            assert_eq!(current_layout(&jwm), LayoutEnum::DECK);
            assert!(jwm.features.system_ui.is_layout_picker());
            jwm.on_key_press_internal(&mut backend, 1, state).unwrap();
            assert!(jwm.features.system_ui.is_control_center());
            assert_eq!(current_layout(&jwm), LayoutEnum::TILE);
            assert_eq!(*jwm.state.monitors[monitor].prev_lt, LayoutEnum::GRID);
        }
    }

    #[test]
    fn layout_picker_comparison_restores_history_and_never_crosses_a_tag_change() {
        use crate::core::layout::LayoutEnum;
        let (mut jwm, mut backend, monitor) = picker_with_tile_and_grid_history();
        jwm.preview_layout_picker_cell(&mut backend, LayoutEnum::DECK.cycle_index());
        jwm.compare_layout_picker(&mut backend, None);
        assert_eq!(current_layout(&jwm), LayoutEnum::TILE);
        assert_eq!(*jwm.state.monitors[monitor].prev_lt, LayoutEnum::GRID);
        assert!(
            jwm.layout_picker_wakeup(std::time::Instant::now())
                .is_none()
        );
        jwm.compare_layout_picker(&mut backend, None);
        assert_eq!(current_layout(&jwm), LayoutEnum::DECK);
        jwm.view(&mut backend, &WMArgEnum::UInt(2)).unwrap();
        let destination = current_layout(&jwm);
        jwm.compare_layout_picker(&mut backend, None);
        assert!(!jwm.features.system_ui.is_layout_picker());
        assert_eq!(current_layout(&jwm), destination);
        jwm.view(&mut backend, &WMArgEnum::UInt(1)).unwrap();
        assert_eq!(current_layout(&jwm), LayoutEnum::TILE);
        assert_eq!(*jwm.state.monitors[monitor].prev_lt, LayoutEnum::GRID);
    }

    #[test]
    fn layout_picker_page_buttons_require_matching_release_and_preserve_history() {
        use crate::backend::compositor_common::layout_strip;
        use crate::core::layout::LayoutEnum;
        let (mut jwm, mut backend, monitor) = picker_with_tile_and_grid_history();
        jwm.state.monitors[monitor].geometry.m_w = 400;
        jwm.state.monitors[monitor].geometry.m_h = 570;
        let geo = layout_strip::picker_geometry(
            jwm.system_ui_viewport().rect(),
            LayoutEnum::all().len(),
            0,
        );
        let [prev, next] = geo
            .page_buttons()
            .unwrap()
            .map(|(_, rect)| layout_strip::center(rect));
        let (x, y) = (next[0] as f64, next[1] as f64);
        jwm.click_layout_picker(&mut backend, x, y);
        jwm.release_layout_button(&mut backend, prev[0] as f64, prev[1] as f64);
        assert_eq!(current_layout(&jwm), LayoutEnum::TILE);
        jwm.click_layout_picker(&mut backend, x, y);
        jwm.release_layout_button(&mut backend, x, y);
        assert_eq!(
            current_layout(&jwm),
            LayoutEnum::all()[geo.page_starts.unwrap()[1]]
        );
        assert!(
            jwm.layout_picker_wakeup(std::time::Instant::now())
                .is_none()
        );
        jwm.page_layout_picker(&mut backend, -1);
        assert_eq!(current_layout(&jwm), LayoutEnum::TILE);
        jwm.page_layout_picker(&mut backend, -1);
        assert_eq!(
            current_layout(&jwm),
            LayoutEnum::all()[geo.page_starts.unwrap()[0]]
        );
        jwm.cancel_layout_picker(&mut backend);
        assert_eq!(current_layout(&jwm), LayoutEnum::TILE);
        assert_eq!(*jwm.state.monitors[monitor].prev_lt, LayoutEnum::GRID);
    }

    #[test]
    fn layout_picker_comparison_requires_a_matching_release() {
        use crate::backend::compositor_common::layout_strip;
        use crate::core::layout::LayoutEnum;
        let (mut jwm, mut backend, monitor) = picker_with_tile_and_grid_history();
        jwm.state.monitors[monitor].geometry.m_w = 1280;
        jwm.state.monitors[monitor].geometry.m_h = 800;
        jwm.preview_layout_picker_cell(&mut backend, LayoutEnum::DECK.cycle_index());
        let geo =
            layout_strip::strip_geometry(jwm.system_ui_viewport().rect(), LayoutEnum::all().len());
        let [a, b] = geo.comparison_buttons().unwrap().map(layout_strip::center);
        let (x, y) = (a[0] as f64, a[1] as f64);
        jwm.click_layout_picker(&mut backend, x, y);
        let [cx, cy] = layout_strip::center(geo.cells[2].cell);
        jwm.hover_layout_picker(&mut backend, cx as f64, cy as f64);
        jwm.release_layout_button(&mut backend, b[0] as f64, b[1] as f64);
        assert_eq!(current_layout(&jwm), LayoutEnum::DECK);
        jwm.click_layout_picker(&mut backend, x, y);
        jwm.preview_layout_picker_cell(&mut backend, LayoutEnum::GRID.cycle_index());
        jwm.release_layout_button(&mut backend, x, y);
        assert_eq!(current_layout(&jwm), LayoutEnum::GRID);
        jwm.click_layout_picker(&mut backend, x, y);
        jwm.release_layout_button(&mut backend, x, y);
        assert_eq!(current_layout(&jwm), LayoutEnum::TILE);
        assert!(jwm.features.system_ui.is_layout_picker());
        jwm.confirm_layout_picker(&mut backend);
        assert_eq!(*jwm.state.monitors[monitor].prev_lt, LayoutEnum::GRID);
    }

    #[test]
    fn layout_picker_cancel_restores_previous_history_for_active_inactive_and_roundtrip() {
        use crate::core::layout::LayoutEnum;
        for inactive in [false, true] {
            for roundtrip in [false, true] {
                let (mut jwm, mut backend, monitor) = picker_with_tile_and_grid_history();
                let owner_tag = jwm.state.monitors[monitor].pertag.as_ref().unwrap().cur_tag;
                let delta =
                    LayoutEnum::DECK.cycle_index() as i32 - LayoutEnum::TILE.cycle_index() as i32;
                jwm.layout_picker(&mut backend, &WMArgEnum::Int(delta))
                    .unwrap();
                if roundtrip {
                    jwm.layout_picker(&mut backend, &WMArgEnum::Int(-delta))
                        .unwrap();
                }
                let unrelated = if inactive {
                    jwm.view(&mut backend, &WMArgEnum::UInt(2)).unwrap();
                    Some((
                        jwm.state.monitors[monitor].lt.clone(),
                        jwm.state.monitors[monitor].prev_lt.clone(),
                    ))
                } else {
                    None
                };
                jwm.cancel_layout_picker(&mut backend);
                let mon = &jwm.state.monitors[monitor];
                let pertag = mon.pertag.as_ref().unwrap();
                assert_eq!(*pertag.lts[owner_tag], LayoutEnum::TILE);
                assert_eq!(*pertag.prev_lts[owner_tag], LayoutEnum::GRID);
                if let Some(unrelated) = unrelated {
                    assert_eq!((mon.lt.clone(), mon.prev_lt.clone()), unrelated);
                    jwm.view(&mut backend, &WMArgEnum::UInt(1)).unwrap();
                }
                assert_eq!(*jwm.state.monitors[monitor].lt, LayoutEnum::TILE);
                assert_eq!(*jwm.state.monitors[monitor].prev_lt, LayoutEnum::GRID);
                jwm.lastlayout(&mut backend, &WMArgEnum::Int(0)).unwrap();
                assert_eq!(*jwm.state.monitors[monitor].lt, LayoutEnum::GRID);
            }
        }
    }

    #[test]
    fn layout_picker_cancel_without_preview_keeps_previous_and_confirm_keeps_preview_history() {
        use crate::core::layout::LayoutEnum;
        let (mut jwm, mut backend, monitor) = picker_with_tile_and_grid_history();
        jwm.cancel_layout_picker(&mut backend);
        assert_eq!(*jwm.state.monitors[monitor].prev_lt, LayoutEnum::GRID);
        let delta = LayoutEnum::DECK.cycle_index() as i32 - LayoutEnum::TILE.cycle_index() as i32;
        jwm.layout_picker(&mut backend, &WMArgEnum::Int(delta))
            .unwrap();
        jwm.confirm_layout_picker(&mut backend);
        assert_eq!(*jwm.state.monitors[monitor].lt, LayoutEnum::DECK);
        assert_eq!(*jwm.state.monitors[monitor].prev_lt, LayoutEnum::TILE);
    }

    #[test]
    fn layout_picker_cancel_preserves_newer_history_even_when_current_preview_matches() {
        use crate::core::layout::LayoutEnum;
        use std::rc::Rc;
        // Live-only and saved-only mutations are both conflicts, even if the
        // displayed layout still equals the picker selection.
        for history_slot in 0..3 {
            for via_tick in [false, true] {
                let (mut jwm, mut backend, monitor) = picker_with_tile_and_grid_history();
                let delta =
                    LayoutEnum::DECK.cycle_index() as i32 - LayoutEnum::TILE.cycle_index() as i32;
                jwm.layout_picker(&mut backend, &WMArgEnum::Int(delta))
                    .unwrap();
                let mon = &mut jwm.state.monitors[monitor];
                let tag = mon.pertag.as_ref().unwrap().cur_tag;
                if history_slot != 1 {
                    mon.prev_lt = Rc::new(LayoutEnum::TATAMI);
                }
                if history_slot != 0 {
                    mon.pertag.as_mut().unwrap().prev_lts[tag] = Rc::new(LayoutEnum::TATAMI);
                }
                let before = jwm.state.monitors[monitor].clone();
                if via_tick {
                    jwm.tick_layout_picker(&mut backend, std::time::Instant::now());
                } else {
                    jwm.cancel_layout_picker(&mut backend);
                }
                assert!(jwm.features.system_ui.layout_picker().is_none());
                assert_eq!(jwm.state.monitors[monitor], before);
            }
        }
        let (mut jwm, mut backend, monitor) = picker_with_tile_and_grid_history();
        let delta = LayoutEnum::DECK.cycle_index() as i32 - LayoutEnum::TILE.cycle_index() as i32;
        jwm.layout_picker(&mut backend, &WMArgEnum::Int(delta))
            .unwrap();
        let owner_tag = jwm.state.monitors[monitor].pertag.as_ref().unwrap().cur_tag;
        jwm.view(&mut backend, &WMArgEnum::UInt(2)).unwrap();
        jwm.state.monitors[monitor]
            .pertag
            .as_mut()
            .unwrap()
            .prev_lts[owner_tag] = Rc::new(LayoutEnum::TATAMI);
        let before = jwm.state.monitors[monitor].clone();
        jwm.cancel_layout_picker(&mut backend);
        assert_eq!(jwm.state.monitors[monitor], before);
    }

    #[test]
    fn layout_picker_cancel_preserves_a_newer_saved_current_layout() {
        use crate::core::layout::LayoutEnum;
        use std::rc::Rc;
        let (mut jwm, mut backend, monitor) = picker_with_tile_and_grid_history();
        let delta = LayoutEnum::DECK.cycle_index() as i32 - LayoutEnum::TILE.cycle_index() as i32;
        jwm.layout_picker(&mut backend, &WMArgEnum::Int(delta))
            .unwrap();
        let tag = jwm.state.monitors[monitor].pertag.as_ref().unwrap().cur_tag;
        jwm.state.monitors[monitor].pertag.as_mut().unwrap().lts[tag] = Rc::new(LayoutEnum::TATAMI);
        let before = jwm.state.monitors[monitor].clone();
        jwm.cancel_layout_picker(&mut backend);
        assert_eq!(jwm.state.monitors[monitor], before);
    }

    #[test]
    fn layout_picker_cancel_after_owner_removal_cannot_touch_replacement_monitor_history() {
        use crate::core::layout::LayoutEnum;
        use std::rc::Rc;
        let (mut jwm, mut backend, owner) = picker_with_tile_and_grid_history();
        let delta = LayoutEnum::DECK.cycle_index() as i32 - LayoutEnum::TILE.cycle_index() as i32;
        jwm.layout_picker(&mut backend, &WMArgEnum::Int(delta))
            .unwrap();
        let mut replacement = jwm.state.monitors[owner].clone();
        replacement.lt = Rc::new(LayoutEnum::BSTACK);
        replacement.prev_lt = Rc::new(LayoutEnum::MONOCLE);
        let other = jwm.state.monitors.insert(replacement.clone());
        jwm.state.monitors.remove(owner);
        jwm.state.monitor_order.retain(|&key| key != owner);
        jwm.state.monitor_order.push(other);
        jwm.state.sel_mon = Some(other);
        jwm.cancel_layout_picker(&mut backend);
        assert_eq!(jwm.state.monitors[other], replacement);
        assert!(jwm.features.system_ui.layout_picker().is_none());
    }

    #[test]
    fn cancelling_layout_picker_preserves_a_newer_explicit_layout_command() {
        use crate::core::layout::LayoutEnum;
        use std::rc::Rc;
        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        let monitor = jwm.state.sel_mon.unwrap();
        jwm.setlayout(&mut backend, &WMArgEnum::Layout(Rc::new(LayoutEnum::TILE)))
            .unwrap();
        jwm.layout_picker(&mut backend, &WMArgEnum::Int(1)).unwrap();
        let preview = jwm.state.monitors[monitor].lt.as_ref().clone();
        let explicit = LayoutEnum::all()
            .iter()
            .find(|layout| **layout != preview && **layout != LayoutEnum::TILE)
            .unwrap()
            .clone();
        jwm.setlayout(&mut backend, &WMArgEnum::Layout(Rc::new(explicit.clone())))
            .unwrap();
        jwm.cancel_layout_picker(&mut backend);
        assert_eq!(*jwm.state.monitors[monitor].lt, explicit);
    }

    #[test]
    fn cancelling_layout_picker_restores_hidden_bar_on_its_inactive_owner_tag() {
        use crate::core::layout::LayoutEnum;
        use std::rc::Rc;
        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        let monitor = jwm.state.sel_mon.unwrap();
        jwm.view(&mut backend, &WMArgEnum::UInt(1)).unwrap();
        jwm.setlayout(&mut backend, &WMArgEnum::Layout(Rc::new(LayoutEnum::TILE)))
            .unwrap();
        jwm.state.monitors[monitor]
            .pertag
            .as_mut()
            .unwrap()
            .show_bars[1] = false;
        let delta =
            LayoutEnum::FULLSCREEN.cycle_index() as i32 - LayoutEnum::TILE.cycle_index() as i32;
        jwm.layout_picker(&mut backend, &WMArgEnum::Int(delta))
            .unwrap();
        assert_eq!(*jwm.state.monitors[monitor].lt, LayoutEnum::FULLSCREEN);
        jwm.view(&mut backend, &WMArgEnum::UInt(2)).unwrap();
        let other_layout = jwm.state.monitors[monitor].lt.clone();
        let other_bar = jwm.state.monitors[monitor]
            .pertag
            .as_ref()
            .unwrap()
            .show_bars[2];
        jwm.cancel_layout_picker(&mut backend);
        let pertag = jwm.state.monitors[monitor].pertag.as_ref().unwrap();
        assert_eq!(*pertag.lts[1], LayoutEnum::TILE);
        assert!(
            !pertag.show_bars[1],
            "cancel must restore the opening bar preference, not infer it from the layout"
        );
        assert_eq!(jwm.state.monitors[monitor].lt, other_layout);
        assert_eq!(pertag.show_bars[2], other_bar);
    }

    #[test]
    fn cancelling_layout_picker_restores_hidden_bar_even_after_returning_to_origin() {
        use crate::core::layout::LayoutEnum;
        use std::rc::Rc;
        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        let monitor = jwm.state.sel_mon.unwrap();
        jwm.setlayout(&mut backend, &WMArgEnum::Layout(Rc::new(LayoutEnum::TILE)))
            .unwrap();
        let tag = jwm.state.monitors[monitor].pertag.as_ref().unwrap().cur_tag;
        jwm.state.monitors[monitor]
            .pertag
            .as_mut()
            .unwrap()
            .show_bars[tag] = false;
        let delta =
            LayoutEnum::FULLSCREEN.cycle_index() as i32 - LayoutEnum::TILE.cycle_index() as i32;
        jwm.layout_picker(&mut backend, &WMArgEnum::Int(delta))
            .unwrap();
        jwm.layout_picker(&mut backend, &WMArgEnum::Int(-delta))
            .unwrap();
        assert_eq!(*jwm.state.monitors[monitor].lt, LayoutEnum::TILE);
        assert!(
            jwm.state.monitors[monitor]
                .pertag
                .as_ref()
                .unwrap()
                .show_bars[tag]
        );
        jwm.cancel_layout_picker(&mut backend);
        assert!(
            !jwm.state.monitors[monitor]
                .pertag
                .as_ref()
                .unwrap()
                .show_bars[tag]
        );
    }

    #[test]
    fn cancelling_layout_picker_preserves_an_independent_bar_toggle() {
        use crate::core::layout::LayoutEnum;
        use std::rc::Rc;
        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        let monitor = jwm.state.sel_mon.unwrap();
        jwm.setlayout(&mut backend, &WMArgEnum::Layout(Rc::new(LayoutEnum::TILE)))
            .unwrap();
        let tag = jwm.state.monitors[monitor].pertag.as_ref().unwrap().cur_tag;
        jwm.state.monitors[monitor]
            .pertag
            .as_mut()
            .unwrap()
            .show_bars[tag] = false;
        let delta =
            LayoutEnum::FULLSCREEN.cycle_index() as i32 - LayoutEnum::TILE.cycle_index() as i32;
        jwm.layout_picker(&mut backend, &WMArgEnum::Int(delta))
            .unwrap();
        jwm.togglebar(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(
            jwm.state.monitors[monitor]
                .pertag
                .as_ref()
                .unwrap()
                .show_bars[tag]
        );
        jwm.cancel_layout_picker(&mut backend);
        assert_eq!(*jwm.state.monitors[monitor].lt, LayoutEnum::TILE);
        assert!(
            jwm.state.monitors[monitor]
                .pertag
                .as_ref()
                .unwrap()
                .show_bars[tag]
        );
    }

    #[test]
    fn cancelling_layout_picker_after_monitor_switch_restores_only_its_owner() {
        use crate::core::layout::LayoutEnum;
        use std::rc::Rc;
        let (mut jwm, left, right) = jwm_with_two_monitors();
        let mut backend = RenderSpyBackend::new();
        let left_tag = jwm.state.monitors[left].pertag.as_ref().unwrap().cur_tag;
        let right_tag = jwm.state.monitors[right].pertag.as_ref().unwrap().cur_tag;
        jwm.set_new_layout(left, &Rc::new(LayoutEnum::TILE), left_tag);
        jwm.set_new_layout(right, &Rc::new(LayoutEnum::MONOCLE), right_tag);
        jwm.cyclelayout(&mut backend, &WMArgEnum::Int(1)).unwrap();
        assert_ne!(*jwm.state.monitors[left].lt, LayoutEnum::TILE);
        jwm.focusmon(&mut backend, &WMArgEnum::Int(1)).unwrap();
        assert_eq!(jwm.state.sel_mon, Some(right));
        jwm.cancel_layout_picker(&mut backend);
        assert_eq!(
            *jwm.state.monitors[right].lt,
            LayoutEnum::MONOCLE,
            "cancelling another monitor's preview must not overwrite this monitor"
        );
        assert_eq!(
            *jwm.state.monitors[left].lt,
            LayoutEnum::TILE,
            "cancel must restore the monitor that owned the preview"
        );
    }

    #[test]
    fn cancelling_layout_picker_after_tag_switch_restores_only_its_owner_tag() {
        use crate::core::layout::LayoutEnum;
        use std::rc::Rc;
        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        let monitor = jwm.state.sel_mon.unwrap();
        jwm.view(&mut backend, &WMArgEnum::UInt(1)).unwrap();
        jwm.setlayout(&mut backend, &WMArgEnum::Layout(Rc::new(LayoutEnum::TILE)))
            .unwrap();
        jwm.view(&mut backend, &WMArgEnum::UInt(2)).unwrap();
        jwm.setlayout(
            &mut backend,
            &WMArgEnum::Layout(Rc::new(LayoutEnum::MONOCLE)),
        )
        .unwrap();
        jwm.view(&mut backend, &WMArgEnum::UInt(1)).unwrap();
        jwm.cyclelayout(&mut backend, &WMArgEnum::Int(1)).unwrap();
        jwm.view(&mut backend, &WMArgEnum::UInt(2)).unwrap();
        jwm.cancel_layout_picker(&mut backend);
        assert_eq!(
            *jwm.state.monitors[monitor].lt,
            LayoutEnum::MONOCLE,
            "cancelling tag 1's preview must not overwrite tag 2"
        );
        let pertag = jwm.state.monitors[monitor].pertag.as_ref().unwrap();
        assert_eq!(*pertag.lts[1], LayoutEnum::TILE);
    }

    #[test]
    fn cycling_layouts_opens_the_film_strip_and_keeps_stepping_it() {
        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        let start = current_layout(&jwm);

        jwm.cyclelayout(&mut backend, &WMArgEnum::Int(1)).unwrap();
        assert!(jwm.features.system_ui.is_layout_picker());
        // A tap still switches the layout, exactly as the silent cycle did.
        assert_eq!(&current_layout(&jwm), start.cycle_next());

        jwm.cyclelayout(&mut backend, &WMArgEnum::Int(1)).unwrap();
        assert!(jwm.features.system_ui.is_layout_picker());
        assert_eq!(&current_layout(&jwm), start.cycle_next().cycle_next());

        // And back the way it came.
        jwm.cyclelayout(&mut backend, &WMArgEnum::Int(-1)).unwrap();
        assert_eq!(&current_layout(&jwm), start.cycle_next());
        assert_eq!(
            jwm.features
                .system_ui
                .layout_picker()
                .unwrap()
                .selected_layout(),
            start.cycle_next()
        );
    }

    #[test]
    fn confirming_keeps_the_browsed_layout_and_closes_the_strip() {
        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        let start = current_layout(&jwm);

        jwm.cyclelayout(&mut backend, &WMArgEnum::Int(1)).unwrap();
        jwm.confirm_layout_picker(&mut backend);

        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(&current_layout(&jwm), start.cycle_next());
    }

    #[test]
    fn cancelling_puts_back_the_layout_the_picker_opened_on() {
        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        let start = current_layout(&jwm);

        jwm.cyclelayout(&mut backend, &WMArgEnum::Int(1)).unwrap();
        jwm.cyclelayout(&mut backend, &WMArgEnum::Int(1)).unwrap();
        assert_ne!(current_layout(&jwm), start);

        jwm.cancel_layout_picker(&mut backend);

        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(current_layout(&jwm), start);
    }

    #[test]
    fn right_click_cancels_the_layout_picker_like_esc() {
        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        let start = current_layout(&jwm);

        jwm.cyclelayout(&mut backend, &WMArgEnum::Int(1)).unwrap();
        jwm.cyclelayout(&mut backend, &WMArgEnum::Int(1)).unwrap();
        assert_ne!(current_layout(&jwm), start);

        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            3,
            0,
        );

        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(
            current_layout(&jwm),
            start,
            "right-click restores the origin layout"
        );
    }

    #[test]
    fn middle_click_on_the_layout_picker_confirms_like_enter() {
        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        jwm.cyclelayout(&mut backend, &WMArgEnum::Int(1)).unwrap();
        assert!(jwm.features.system_ui.is_layout_picker());
        let after_open = current_layout(&jwm);

        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            2,
            0,
        );

        assert!(
            !jwm.features.system_ui.is_layout_picker(),
            "middle-click must commit like Enter"
        );
        assert_eq!(current_layout(&jwm), after_open);
    }

    /// Tags overview middle confirms like Enter; horizontal wheel Left/Right.
    #[test]
    fn tags_overview_middle_and_horizontal_wheel_are_wired() {
        const SOURCE: &str = include_str!("event_dispatcher.rs");
        let compact: String = SOURCE.chars().filter(|c| !c.is_whitespace()).collect();
        let press = compact
            .split_once("fndispatch_pointer_press(")
            .expect("dispatch_pointer_press")
            .1;
        let arm = press
            .split_once("ifself.features.system_ui.is_tags_overview(){")
            .expect("tags overview pointer branch")
            .1
            .split_once("ifself.features.system_ui.is_active(){")
            .expect("end of tags overview branch")
            .0;
        assert!(
            arm.contains("2=>") && arm.contains("confirm_tags_overview"),
            "middle-click must confirm like Enter: {arm}"
        );
        assert!(
            arm.contains("6=>self.move_tags_overview_selection(backend,ExposeNavDirection::Left)"),
            "button 6 must browse Left"
        );
        assert!(
            arm.contains("7=>self.move_tags_overview_selection(backend,ExposeNavDirection::Right)"),
            "button 7 must browse Right"
        );
    }

    /// Layout-picker button 3 must cancel (Esc twin); button 1 still
    /// commits; the old catch-all `_ => click_layout_picker` must not
    /// swallow right-click. Needles are built at runtime.
    #[test]
    fn layout_picker_right_click_routes_through_cancel() {
        const SOURCE: &str = include_str!("event_dispatcher.rs");
        let compact: String = SOURCE.chars().filter(|c| !c.is_whitespace()).collect();

        let press = compact
            .split_once("fndispatch_pointer_press(")
            .expect("dispatch_pointer_press")
            .1;
        let arm = press
            .split_once("ifself.features.system_ui.is_layout_picker(){")
            .expect("layout picker pointer branch")
            .1
            .split_once("ifself.features.system_ui.is_tags_overview(){")
            .expect("end of layout picker branch")
            .0;
        assert!(
            arm.contains("3=>self.cancel_layout_picker(backend)")
                || arm.contains(&format!("{}(", "cancel_layout_picker")),
            "right-click must cancel"
        );
        assert!(
            arm.contains("1=>self.click_layout_picker(backend,x,y)")
                || arm.contains(&format!("{}(", "click_layout_picker")),
            "left-click must still commit"
        );
        assert!(
            !arm.contains("_=>self.click_layout_picker"),
            "the catch-all must no longer commit on every non-wheel button"
        );
    }

    #[test]
    fn layout_picker_hover_on_labels_holds_until_leave_and_keeps_cancel_available() {
        use crate::backend::compositor_common::layout_strip;
        use crate::jwm::features::layout_picker::AUTO_CONFIRM;

        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        let start = current_layout(&jwm);
        jwm.cyclelayout(&mut backend, &WMArgEnum::Int(1)).unwrap();
        let picker = jwm.features.system_ui.layout_picker().unwrap();
        let wanted = picker.layouts[4];
        let geo = layout_strip::strip_geometry([0., 0., 1920., 1080.], picker.layouts.len());
        let x = layout_strip::center(geo.cells[4].cell)[0] as f64;
        let y = layout_strip::center(geo.labels)[1] as f64;
        let now = std::time::Instant::now();
        jwm.hover_layout_picker(&mut backend, x, y);
        assert_eq!(&current_layout(&jwm), wanted);
        assert!(jwm.layout_picker_wakeup(now).is_none());
        jwm.tick_layout_picker(&mut backend, now + AUTO_CONFIRM * 2);
        assert!(jwm.features.system_ui.is_layout_picker());
        assert!(!jwm.system_ui_dirty);
        let monitor = jwm.state.sel_mon.unwrap();
        jwm.state.monitors[monitor].layout.gap += 1;
        jwm.tick_layout_picker(&mut backend, now + AUTO_CONFIRM * 3);
        assert!(jwm.system_ui_dirty);
        jwm.hover_layout_picker(&mut backend, 0., 0.);
        assert_eq!(jwm.layout_picker_wakeup(now), Some(AUTO_CONFIRM));
        jwm.cancel_layout_picker(&mut backend);
        assert_eq!(current_layout(&jwm), start);
    }

    #[test]
    fn the_strip_commits_by_itself_once_browsing_stops() {
        use crate::jwm::features::layout_picker::AUTO_CONFIRM;

        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        let start = current_layout(&jwm);

        jwm.cyclelayout(&mut backend, &WMArgEnum::Int(1)).unwrap();
        let now = std::time::Instant::now();

        // Still browsing: the panel stays up.
        jwm.tick_layout_picker(&mut backend, now);
        assert!(jwm.features.system_ui.is_layout_picker());

        jwm.features.system_ui.layout_picker_mut().unwrap().touched = now - AUTO_CONFIRM;
        jwm.tick_layout_picker(&mut backend, now);

        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(&current_layout(&jwm), start.cycle_next());
    }

    #[test]
    fn clicking_a_cell_picks_that_layout_and_commits_it() {
        use crate::backend::compositor_common::layout_strip;

        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();

        jwm.cyclelayout(&mut backend, &WMArgEnum::Int(0)).unwrap();
        let picker = jwm.features.system_ui.layout_picker().unwrap();
        let target = 4usize;
        let wanted = picker.layouts[target];
        let geometry =
            layout_strip::strip_geometry([0.0, 0.0, 1920.0, 1080.0], picker.layouts.len());
        let [x, y] = layout_strip::center(geometry.cells[target].cell);

        // The press was on the fifth cell, even though the pointer has
        // already reached the sixth by the time the event is dispatched.
        let [next_x, next_y] = layout_strip::center(geometry.cells[target + 1].cell);
        *backend.input_ops.pointer.lock().unwrap() = (next_x as f64, next_y as f64);
        jwm.handle_event(
            &mut backend,
            BackendEvent::ButtonPress {
                target: HitTarget::Background { output: None },
                state: 0,
                detail: 1,
                time: 0,
                root_x: x as f64,
                root_y: y as f64,
            },
        )
        .unwrap();

        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(&current_layout(&jwm), wanted);
    }

    #[test]
    fn layout_picker_hit_test_uses_the_selected_monitors_global_origin() {
        use crate::backend::compositor_common::layout_strip;

        let mut jwm = jwm_with_monitor();
        let monitor = jwm.state.sel_mon.unwrap();
        jwm.state.monitors[monitor].geometry.m_x = -1600;
        jwm.state.monitors[monitor].geometry.m_y = 120;
        jwm.state.monitors[monitor].geometry.m_w = 1600;
        jwm.state.monitors[monitor].geometry.m_h = 900;
        let mut backend = RenderSpyBackend::new();

        jwm.cyclelayout(&mut backend, &WMArgEnum::Int(0)).unwrap();
        let picker = jwm.features.system_ui.layout_picker().unwrap();
        let target = 5usize;
        let wanted = picker.layouts[target];
        let geometry =
            layout_strip::strip_geometry([-1600.0, 120.0, 1600.0, 900.0], picker.layouts.len());
        let [x, y] = layout_strip::center(geometry.cells[target].cell);

        jwm.click_layout_picker(&mut backend, x as f64, y as f64);

        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(&current_layout(&jwm), wanted);
    }

    #[test]
    fn without_a_compositor_cycling_switches_layouts_silently() {
        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        backend.compositor_enabled = false;
        backend.compositor_supported = false;
        let start = current_layout(&jwm);

        jwm.cyclelayout(&mut backend, &WMArgEnum::Int(1)).unwrap();

        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(&current_layout(&jwm), start.cycle_next());
    }

    #[test]
    fn tags_overview_opens_on_the_current_tag_and_toggles_back_off() {
        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();

        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        let overview = jwm.features.system_ui.tags_overview().unwrap();
        assert_eq!(overview.cells.len(), CONFIG.load().tags_length());
        assert_eq!(
            overview.selected, 0,
            "no active tag bit preselects the first cell"
        );

        // The grid follows the pointer, so its grab carries motion on top of
        // the buttons, and closing hands the pointer back.
        let mask = backend
            .input_ops
            .last_pointer_mask
            .load(AtomicOrdering::SeqCst);
        assert_ne!(mask & EventMaskBits::BUTTON_PRESS.bits(), 0);
        assert_ne!(mask & EventMaskBits::BUTTON_RELEASE.bits(), 0);
        assert_ne!(
            mask & EventMaskBits::POINTER_MOTION.bits(),
            0,
            "hover needs motion events"
        );

        // The key that opened it takes it back down.
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(
            backend
                .input_ops
                .pointer_ungrabs
                .load(AtomicOrdering::SeqCst),
            1,
            "closing must release the pointer grab"
        );
    }

    #[test]
    fn tags_overview_peek_preserves_combined_tags_after_stationary_motion() {
        use crate::backend::compositor_common::{layout_strip, tags_grid};

        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        let monitor = jwm.state.sel_mon.unwrap();
        jwm.view(&mut backend, &WMArgEnum::UInt(0b110)).unwrap();
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        let overview = jwm.features.system_ui.tags_overview().unwrap();
        assert_eq!(overview.selected, 1);
        let grid =
            tags_grid::grid_geometry([0., 0., 1920., 1080.], overview.cells.len(), overview.cols);
        let [x, y] = layout_strip::center(grid.cells[3].cell);
        let (x, y) = (f64::from(x), f64::from(y));
        jwm.last_mouse_root = (x, y);
        <Jwm as WMController>::on_motion_notify(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            x,
            y,
            0,
        );
        assert_eq!(jwm.features.system_ui.tags_overview().unwrap().selected, 1);
        jwm.refresh_tags_overview();
        jwm.confirm_tags_overview(&mut backend).unwrap();
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), 0b110);

        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        jwm.digit_tags_overview(&mut backend, 1).unwrap();
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), 0b010);
    }

    #[test]
    fn tags_overview_arrow_walk_and_digit_jump_commit_through_view() {
        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        let mon_key = jwm.state.sel_mon.unwrap();

        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        jwm.move_tags_overview_selection(
            &mut backend,
            crate::backend::api::ExposeNavDirection::Right,
        );
        jwm.move_tags_overview_selection(
            &mut backend,
            crate::backend::api::ExposeNavDirection::Right,
        );
        assert_eq!(jwm.features.system_ui.tags_overview().unwrap().selected, 2);

        jwm.confirm_tags_overview(&mut backend).unwrap();
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(jwm.state.monitors[mon_key].get_active_tags(), 1 << 2);

        // A digit jumps straight to its tag and commits in one press.
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        jwm.jump_tags_overview(&mut backend, 4).unwrap();
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(jwm.state.monitors[mon_key].get_active_tags(), 1 << 4);
    }

    #[test]
    fn tags_overview_cancel_leaves_the_current_tag_untouched() {
        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        let mon_key = jwm.state.sel_mon.unwrap();

        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        jwm.move_tags_overview_selection(
            &mut backend,
            crate::backend::api::ExposeNavDirection::Down,
        );
        jwm.cancel_tags_overview(&mut backend);

        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(
            jwm.state.monitors[mon_key].get_active_tags(),
            0,
            "cancel must not view anything"
        );
    }

    #[test]
    fn tags_overview_hover_moves_the_highlight_but_only_between_cells() {
        use crate::backend::compositor_common::{layout_strip, tags_grid};

        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();

        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        let overview = jwm.features.system_ui.tags_overview().unwrap();
        // jwm_with_monitor leaves the monitor geometry zeroed, so the panel's
        // viewport falls back to the full virtual screen.
        let geometry = tags_grid::grid_geometry(
            [0.0, 0.0, 1920.0, 1080.0],
            overview.cells.len(),
            overview.cols,
        );
        let target = 3usize;
        let [x, y] = layout_strip::center(geometry.cells[target].cell);

        <Jwm as WMController>::on_motion_notify(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            x as f64,
            y as f64,
            0,
        );
        assert_eq!(
            jwm.features.system_ui.tags_overview().unwrap().selected,
            target,
            "hover must move the shared highlight"
        );

        // Motion over the panel's dead space (the title band) leaves the
        // selection where the pointer last earned it.
        let [px, py, _, _] = geometry.panel;
        <Jwm as WMController>::on_motion_notify(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            (px + 1.0) as f64,
            (py + 1.0) as f64,
            0,
        );
        assert_eq!(
            jwm.features.system_ui.tags_overview().unwrap().selected,
            target,
            "hover between cells must not move the highlight"
        );
    }

    #[test]
    fn tags_overview_cell_click_commits_on_release_and_swallows_dead_panel_space() {
        use crate::backend::compositor_common::{layout_strip, tags_grid};

        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        let mon_key = jwm.state.sel_mon.unwrap();

        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        let overview = jwm.features.system_ui.tags_overview().unwrap();
        let geometry = tags_grid::grid_geometry(
            [0.0, 0.0, 1920.0, 1080.0],
            overview.cells.len(),
            overview.cols,
        );

        // The title band is inside the panel but on no cell: swallowed by
        // the press, and the release finds no pending press to settle.
        let [px, py, _, _] = geometry.panel;
        jwm.press_tags_overview(&mut backend, (px + 1.0) as f64, (py + 1.0) as f64);
        assert!(
            jwm.features.system_ui.is_tags_overview(),
            "dead panel space must neither commit nor cancel"
        );
        assert_eq!(
            jwm.features.system_ui.tags_overview().unwrap().pending,
            None,
            "dead panel space arms no press"
        );
        jwm.release_tags_overview(&mut backend, (px + 1.0) as f64, (py + 1.0) as f64)
            .unwrap();
        assert!(jwm.features.system_ui.is_tags_overview());
        assert_eq!(jwm.state.monitors[mon_key].get_active_tags(), 0);

        let target = 4usize;
        let [x, y] = layout_strip::center(geometry.cells[target].cell);
        // The press alone commits nothing: it arms the pending press.
        jwm.press_tags_overview(&mut backend, x as f64, y as f64);
        assert!(jwm.features.system_ui.is_tags_overview());
        assert_eq!(
            jwm.features.system_ui.tags_overview().unwrap().pending,
            Some(crate::jwm::features::tags_overview::PendingCellPress {
                cell: target,
                window: None,
                dragging: false,
            })
        );
        assert_eq!(jwm.state.monitors[mon_key].get_active_tags(), 0);

        // The release on the same cell is the click's commit.
        jwm.release_tags_overview(&mut backend, x as f64, y as f64)
            .unwrap();
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(jwm.state.monitors[mon_key].get_active_tags(), 1 << target);
    }

    #[test]
    fn tags_overview_press_on_the_scrim_cancels() {
        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        let mon_key = jwm.state.sel_mon.unwrap();

        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();

        // A corner of the output, well outside the centred panel. The scrim
        // answers on the press itself, so no release is needed.
        jwm.press_tags_overview(&mut backend, 2.0, 2.0);
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(
            jwm.state.monitors[mon_key].get_active_tags(),
            0,
            "a scrim click must not view anything"
        );
    }

    #[test]
    fn tags_overview_pointer_gesture_flows_through_the_dispatcher() {
        use crate::backend::compositor_common::{layout_strip, tags_grid};

        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        let mon_key = jwm.state.sel_mon.unwrap();

        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        let overview = jwm.features.system_ui.tags_overview().unwrap();
        let geometry = tags_grid::grid_geometry(
            [0.0, 0.0, 1920.0, 1080.0],
            overview.cells.len(),
            overview.cols,
        );
        let target = 2usize;
        let [x, y] = layout_strip::center(geometry.cells[target].cell);
        // The backend already sees the pointer on the scrim, but the queued
        // click happened inside the cell.
        *backend.input_ops.pointer.lock().unwrap() = (2.0, 2.0);

        jwm.handle_event(
            &mut backend,
            BackendEvent::ButtonPress {
                target: HitTarget::Background { output: None },
                state: 0,
                detail: 1,
                time: 0,
                root_x: x as f64,
                root_y: y as f64,
            },
        )
        .unwrap();
        assert!(
            jwm.features.system_ui.is_tags_overview(),
            "the press must not close the panel"
        );
        assert_eq!(jwm.state.monitors[mon_key].get_active_tags(), 0);

        <Jwm as WMController>::on_button_release(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            3,
            0,
        );
        assert!(jwm.features.system_ui.is_tags_overview());
        assert_eq!(jwm.state.monitors[mon_key].get_active_tags(), 0);

        jwm.handle_event(
            &mut backend,
            BackendEvent::ButtonRelease {
                target: HitTarget::Background { output: None },
                detail: 1,
                time: 0,
                root_x: x as f64,
                root_y: y as f64,
            },
        )
        .unwrap();
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(jwm.state.monitors[mon_key].get_active_tags(), 1 << target);
    }

    /// A monitor carrying one client on its first tag, ready for the grid's
    /// drag: the window, its key, and the grid geometry over the full screen.
    fn jwm_with_overview_drag_source(
        tags: u32,
        rect: [i32; 4],
    ) -> (Jwm, crate::core::models::ClientKey, WindowId) {
        use crate::core::models::WMClient;

        let mut jwm = empty_jwm();
        let mut monitor = jwm.createmon(true);
        monitor.geometry.m_w = 1920;
        monitor.geometry.m_h = 1080;
        monitor.geometry.w_w = 1920;
        monitor.geometry.w_h = 1080;
        let mon_key = jwm.insert_monitor(monitor);
        jwm.state.sel_mon = Some(mon_key);
        jwm.s_w = 1920;
        jwm.s_h = 1080;

        let win = WindowId::from_raw(0xfeed);
        let mut client = WMClient::new(win);
        client.mon = Some(mon_key);
        client.state.tags = tags;
        client.geometry.x = rect[0];
        client.geometry.y = rect[1];
        client.geometry.w = rect[2];
        client.geometry.h = rect[3];
        let client_key = jwm.insert_client(client);
        jwm.attach_to_monitor(client_key, mon_key);
        (jwm, client_key, win)
    }

    #[test]
    fn tags_overview_ctrl_wheel_survives_a_batched_key_and_isolates_partial_steps() {
        use crate::backend::scroll::{PointerScroll, ScrollSource};
        use crate::core::models::WMClient;
        let (mut jwm, older, _) = jwm_with_overview_drag_source(1, [100, 100, 800, 600]);
        let mut backend = RenderSpyBackend::new();
        backend.key_ops.release_keysym = Some(keys::KEY_Control_L);
        jwm.state.clients[older].name = "Q1".into();
        let mon = jwm.state.sel_mon.unwrap();
        let mut client = WMClient::new(WindowId::from_raw(0xbeef));
        client.mon = Some(mon);
        client.state.tags = 1;
        client.name = "Q2".into();
        let newer = jwm.insert_client(client);
        jwm.attach_to_monitor(newer, mon);
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        assert!(jwm.edit_workspace_search(&mut backend, keys::KEY_q, Mods::empty()));
        let state = (Mods::CONTROL | Mods::CAPS | Mods::NUMLOCK).bits();
        let owner_epoch = backend.scroll_epoch;
        let wheel = |state| BackendEvent::PointerScroll {
            target: HitTarget::Background { output: None },
            state,
            root_x: 300.0,
            root_y: 200.0,
            scroll: PointerScroll {
                device: "wheel".into(),
                source: ScrollSource::Wheel,
                v120: Some((0., 60.)),
                owner_epoch,
                ..Default::default()
            },
        };
        jwm.handle_event(&mut backend, wheel(0)).unwrap();
        jwm.handle_event(
            &mut backend,
            BackendEvent::KeyPress {
                keycode: 37,
                state,
                time: 1,
                repeat: false,
            },
        )
        .unwrap();
        jwm.handle_event(&mut backend, wheel(state)).unwrap();
        assert!(jwm.workspace_window_caption().is_none());
        jwm.handle_event(&mut backend, wheel(state)).unwrap();
        assert!(
            jwm.workspace_window_caption()
                .unwrap()
                .contains("Window 2 of 2")
        );
        assert!(jwm.features.system_ui.is_tags_overview());
    }

    #[test]
    fn dragging_a_wireframe_to_another_cell_moves_the_window_and_keeps_the_panel() {
        use crate::backend::compositor_common::{layout_strip, tags_grid};

        let (mut jwm, client_key, win) = jwm_with_overview_drag_source(0b001, [100, 100, 800, 600]);
        let mut backend = RenderSpyBackend::new();

        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        let overview = jwm.features.system_ui.tags_overview().unwrap();
        assert_eq!(overview.window_ids[0], vec![win.raw()]);
        let geometry = tags_grid::grid_geometry(
            [0.0, 0.0, 1920.0, 1080.0],
            overview.cells.len(),
            overview.cols,
        );

        // The press lands on the wireframe itself: the outline's drawn rect
        // inside cell 0's frame.
        let outline = jwm.features.system_ui.tags_overview().unwrap().cells[0].windows[0];
        let wire = layout_strip::window_rect(geometry.cells[0].frame, outline);
        let [press_x, press_y] = layout_strip::center(wire);
        jwm.handle_event(
            &mut backend,
            BackendEvent::ButtonPress {
                target: HitTarget::Background { output: None },
                state: 0,
                detail: 1,
                time: 0,
                root_x: press_x as f64,
                root_y: press_y as f64,
            },
        )
        .unwrap();
        assert_eq!(
            jwm.features.system_ui.tags_overview().unwrap().pending,
            Some(crate::jwm::features::tags_overview::PendingCellPress {
                cell: 0,
                window: Some(win.raw()),
                dragging: false,
            }),
            "pressing the wireframe arms the press with the window's identity"
        );

        // Drag across the grid into cell 2 (tag 3): the hover moves the
        // highlight there and the gesture becomes a drag.
        let target = 2usize;
        let [drop_x, drop_y] = layout_strip::center(geometry.cells[target].cell);
        <Jwm as WMController>::on_motion_notify(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            drop_x as f64,
            drop_y as f64,
            0,
        );
        let overview = jwm.features.system_ui.tags_overview().unwrap();
        assert_eq!(
            overview.selected, target,
            "the hover highlights the drop target"
        );
        assert!(
            overview.pending.unwrap().dragging,
            "crossing the boundary with a window in hand is a drag"
        );

        for detail in 4..=7 {
            <Jwm as WMController>::on_button_release(
                &mut jwm,
                &mut backend,
                HitTarget::Background { output: None },
                detail,
                0,
            );
            assert_eq!(jwm.state.clients[client_key].state.tags, 0b001);
            assert!(
                jwm.features
                    .system_ui
                    .tags_overview()
                    .unwrap()
                    .pending
                    .unwrap()
                    .dragging
            );
        }

        // Motion after the release must not replace the queued drop endpoint.
        *backend.input_ops.pointer.lock().unwrap() = (2.0, 2.0);
        jwm.handle_event(
            &mut backend,
            BackendEvent::ButtonRelease {
                target: HitTarget::Background { output: None },
                detail: 1,
                time: 0,
                root_x: drop_x as f64,
                root_y: drop_y as f64,
            },
        )
        .unwrap();

        assert_eq!(
            jwm.state.clients[client_key].state.tags,
            1 << target,
            "the drop moves the window onto the target tag"
        );
        let overview = jwm
            .features
            .system_ui
            .tags_overview()
            .expect("the panel survives the drop");
        assert_eq!(overview.pending, None);
        assert_eq!(
            overview.window_ids[target],
            vec![win.raw()],
            "the rebuilt snapshot draws the window in its new cell"
        );
        assert!(
            overview.window_ids[0].is_empty(),
            "and no longer in the old one"
        );
    }

    #[test]
    fn a_wireframe_press_released_on_the_scrim_only_disarms() {
        use crate::backend::compositor_common::{layout_strip, tags_grid};

        let (mut jwm, client_key, win) = jwm_with_overview_drag_source(0b001, [100, 100, 800, 600]);
        let mut backend = RenderSpyBackend::new();
        let mon_key = jwm.state.sel_mon.unwrap();

        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        let active_before = jwm.state.monitors[mon_key].get_active_tags();
        let overview = jwm.features.system_ui.tags_overview().unwrap();
        let geometry = tags_grid::grid_geometry(
            [0.0, 0.0, 1920.0, 1080.0],
            overview.cells.len(),
            overview.cols,
        );
        let outline = jwm.features.system_ui.tags_overview().unwrap().cells[0].windows[0];
        let wire = layout_strip::window_rect(geometry.cells[0].frame, outline);
        let [press_x, press_y] = layout_strip::center(wire);

        jwm.press_tags_overview(&mut backend, press_x as f64, press_y as f64);
        assert_eq!(
            jwm.features.system_ui.tags_overview().unwrap().pending,
            Some(crate::jwm::features::tags_overview::PendingCellPress {
                cell: 0,
                window: Some(win.raw()),
                dragging: false,
            }),
            "pressing the wireframe arms the press with the window's identity"
        );

        // The release lands on the scrim: the misdrag escape hatch — the
        // press disarms, the panel stays, the window keeps its tag.
        jwm.release_tags_overview(&mut backend, 2.0, 2.0).unwrap();
        let overview = jwm
            .features
            .system_ui
            .tags_overview()
            .expect("a release on the scrim must not cancel the panel");
        assert_eq!(overview.pending, None);
        assert_eq!(jwm.state.clients[client_key].state.tags, 1);
        assert_eq!(
            jwm.state.monitors[mon_key].get_active_tags(),
            active_before,
            "a disarmed press must not view anything"
        );
    }

    #[test]
    fn an_overview_rebuild_keeps_a_press_in_flight() {
        use crate::core::models::WMClient;

        let (mut jwm, _, win) = jwm_with_overview_drag_source(0b001, [100, 100, 800, 600]);
        let mon_key = jwm.state.sel_mon.unwrap();
        let mut backend = RenderSpyBackend::new();

        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        jwm.features.system_ui.tags_overview_mut().unwrap().pending =
            Some(crate::jwm::features::tags_overview::PendingCellPress {
                cell: 0,
                window: Some(win.raw()),
                dragging: false,
            });

        // An unrelated window appearing mid-gesture rebuilds the cells; the
        // pending press and the highlight survive it.
        let mut other = WMClient::new(WindowId::from_raw(0xbeef));
        other.mon = Some(mon_key);
        other.state.tags = 0b100;
        other.geometry.w = 400;
        other.geometry.h = 300;
        let other_key = jwm.insert_client(other);
        jwm.attach_to_monitor(other_key, mon_key);
        jwm.arrange(&mut backend, Some(mon_key));

        let overview = jwm.features.system_ui.tags_overview().unwrap();
        assert_eq!(
            overview.pending,
            Some(crate::jwm::features::tags_overview::PendingCellPress {
                cell: 0,
                window: Some(win.raw()),
                dragging: false,
            }),
            "a rebuild must not eat the gesture in flight"
        );
        assert_eq!(overview.window_ids[2], vec![0xbeef]);
    }

    #[test]
    fn arrange_rebuilds_the_open_overviews_cells() {
        use crate::core::models::WMClient;

        let mut jwm = empty_jwm();
        // insert_monitor (unlike a bare SlotMap insert) creates the
        // per-monitor client vectors the snapshot collects from.
        let mut monitor = jwm.createmon(true);
        monitor.geometry.m_w = 1920;
        monitor.geometry.m_h = 1080;
        monitor.geometry.w_w = 1920;
        monitor.geometry.w_h = 1080;
        let mon_key = jwm.insert_monitor(monitor);
        jwm.state.sel_mon = Some(mon_key);
        jwm.s_w = 1920;
        jwm.s_h = 1080;
        let mut backend = RenderSpyBackend::new();

        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        assert!(
            !jwm.features.system_ui.tags_overview().unwrap().cells[0].occupied,
            "an empty monitor opens an all-empty grid"
        );

        let mut client = WMClient::new(WindowId::from_raw(0xfeed));
        client.mon = Some(mon_key);
        client.state.tags = 1;
        client.geometry.w = 800;
        client.geometry.h = 600;
        let client_key = jwm.insert_client(client);
        jwm.attach_to_monitor(client_key, mon_key);

        // The arrange tail rebuilds the open panel's cells; the flush then
        // repushes the overlay. Neither touches the highlight.
        jwm.system_ui_dirty = false;
        jwm.arrange(&mut backend, Some(mon_key));

        let overview = jwm.features.system_ui.tags_overview().unwrap();
        assert!(overview.cells[0].occupied);
        assert_eq!(overview.cells[0].windows.len(), 1);
        assert!(jwm.system_ui_dirty, "the rebuild must request a repaint");

        jwm.close_system_ui(&mut backend);
        assert!(!jwm.system_ui_dirty);
    }

    #[test]
    fn a_press_on_the_lifted_cells_drawn_wireframe_arms_the_drag() {
        use crate::backend::compositor_common::{layout_strip, tags_grid};

        let (mut jwm, _client_key, win) =
            jwm_with_overview_drag_source(0b001, [100, 100, 800, 600]);
        let mut backend = RenderSpyBackend::new();

        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        let (cells, cols, selected, outline) = {
            let overview = jwm.features.system_ui.tags_overview().unwrap();
            (
                overview.cells.len(),
                overview.cols,
                overview.selected,
                overview.cells[0].windows[0],
            )
        };
        assert_eq!(selected, 0, "the on-screen tag opens highlighted");
        let geometry = tags_grid::grid_geometry([0.0, 0.0, 1920.0, 1080.0], cells, cols);

        // Both renderers lift the highlighted cell by SELECTED_SCALE about
        // its own centre, wireframes included, so that is where the window
        // is drawn — and the hover puts the highlight under the pointer, so
        // the cell being pressed is always the lifted one.
        let (_, frame) = tags_grid::presented_cell(&geometry.cells[0], true);
        let drawn = layout_strip::window_rect(frame, outline);
        let unscaled = layout_strip::window_rect(geometry.cells[0].frame, outline);
        let press_x = drawn[0] + 2.0;
        let press_y = drawn[1] + drawn[3] * 0.5;
        assert!(
            press_x < unscaled[0],
            "the press must sit in the band the lift adds, which the \
             unscaled hit-test does not cover"
        );

        jwm.press_tags_overview(&mut backend, press_x as f64, press_y as f64);
        assert_eq!(
            jwm.features.system_ui.tags_overview().unwrap().pending,
            Some(crate::jwm::features::tags_overview::PendingCellPress {
                cell: 0,
                window: Some(win.raw()),
                dragging: false,
            }),
            "the drawn edge of the wireframe is what arms the drag"
        );
    }

    #[test]
    fn urgency_moves_the_grids_attention_dot_without_an_arrange() {
        let (mut jwm, client_key, _win) =
            jwm_with_overview_drag_source(0b010, [100, 100, 800, 600]);
        let mut backend = RenderSpyBackend::new();

        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        assert!(!jwm.features.system_ui.tags_overview().unwrap().cells[1].urgent);

        // The grid is modal, so the user cannot clear the flag by focusing
        // the window; nothing on the urgency path arranges either. The dot
        // still has to follow the status bar's mask.
        jwm.system_ui_dirty = false;
        jwm.seturgent(&mut backend, client_key, true).unwrap();
        assert!(
            jwm.features.system_ui.tags_overview().unwrap().cells[1].urgent,
            "the cell of the tag that wants attention gains the dot"
        );
        assert!(jwm.system_ui_dirty, "and the panel is queued for a repaint");

        jwm.seturgent(&mut backend, client_key, false).unwrap();
        assert!(
            !jwm.features.system_ui.tags_overview().unwrap().cells[1].urgent,
            "clearing it takes the dot away again"
        );
    }

    #[test]
    fn desktop_grid_keeps_all_output_targets_when_viewport_follows_monitor_focus() {
        use crate::core::models::WMClient;

        let mut jwm = empty_jwm();
        let mut keys = Vec::new();
        for x in [0, 1920] {
            let mut monitor = jwm.createmon(true);
            monitor.geometry.m_x = x;
            monitor.geometry.m_w = 1920;
            monitor.geometry.m_h = 1080;
            monitor.geometry.w_x = x;
            monitor.geometry.w_w = 1920;
            monitor.geometry.w_h = 1080;
            keys.push(jwm.insert_monitor(monitor));
        }
        let (first, second) = (keys[0], keys[1]);
        jwm.state.sel_mon = Some(first);
        jwm.s_w = 3840;
        jwm.s_h = 1080;

        // One window per monitor, on tags that tell the two grids apart.
        let mut placed = Vec::new();
        for (index, (&mon_key, tags)) in keys.iter().zip([0b0001u32, 0b1000]).enumerate() {
            let win = WindowId::from_raw(0xa00u64 + index as u64);
            let mut client = WMClient::new(win);
            client.mon = Some(mon_key);
            client.state.tags = tags;
            client.geometry.x = if index == 0 { 100 } else { 2020 };
            client.geometry.y = 100;
            client.geometry.w = 800;
            client.geometry.h = 600;
            let client_key = jwm.insert_client(client);
            jwm.attach_to_monitor(client_key, mon_key);
            placed.push(win.raw());
        }
        let mut backend = RenderSpyBackend::new();

        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        let overview = jwm.features.system_ui.tags_overview().unwrap();
        assert_eq!(overview.monitor, Some(first));
        assert_eq!(overview.window_ids[0], vec![placed[0]]);
        assert!(overview.window_ids[3].is_empty());

        // `focusmon` (and an activation of a window on the other head) moves
        // `sel_mon` without arranging. The hit-test reads the live viewport,
        // so the cells have to move with it or a click on the drawn card
        // resolves against a grid nobody is looking at.
        jwm.state.sel_mon = Some(second);
        assert!(jwm.tags_overview_follows_another_monitor());
        jwm.flush_system_ui(&mut backend);

        let overview = jwm.features.system_ui.tags_overview().unwrap();
        assert_eq!(overview.monitor, Some(second));
        let tags = CONFIG.load().tags_length();
        assert_eq!(overview.window_ids[tags + 3], vec![placed[1]]);
        assert_eq!(overview.window_ids[0], vec![placed[0]]);
        assert_eq!(overview.targets[0], (first, 0));
        assert_eq!(overview.targets[tags + 3], (second, 3));
        assert!(!jwm.tags_overview_follows_another_monitor());
    }

    #[test]
    fn immediate_layout_samples_retire_the_spring_for_every_resized_neighbour() {
        let (mut jwm, _, a, b) = jwm_with_tab_group();
        let mut backend = RenderSpyBackend::new();
        jwm.suppress_layout_animation = true;
        for key in [a, b] {
            let r = live_rect(&jwm, key);
            jwm.resizeclient(&mut backend, key, r.x, r.y, r.w + 2, r.h)
                .unwrap();
            assert!(!jwm.animations.active.contains_key(&key));
        }
        assert_eq!(
            backend.reflow_resets,
            vec![jwm.state.clients[a].win, jwm.state.clients[b].win]
        );
    }

    #[test]
    fn precision_float_drag_escape_restores_geometry_and_retires_its_shortcuts() {
        let (mut jwm, mut backend, dragged, _) = jwm_with_drag_after_focus_moved();
        jwm.drag_ctl = None;
        jwm.state.clients[dragged].state.is_floating = true;
        let original_grabs = jwm.effective_key_grabs();
        let original_rect = live_rect(&jwm, dragged);
        jwm.start_pointer_drag(&mut backend, dragged, DragMode::MoveFloat)
            .unwrap();
        jwm.activate_pointer_drag(&mut backend).unwrap();
        for mask in [
            Mods::empty(),
            Mods::ALT,
            Mods::SHIFT,
            Mods::ALT | Mods::SHIFT,
        ] {
            assert!(jwm.layout_cancel_key(mask));
            assert!(
                jwm.effective_key_grabs()
                    .contains(&(mask, keys::KEY_Escape))
            );
            for symbol in [keys::KEY_Shift_L, keys::KEY_Shift_R] {
                assert!(jwm.effective_key_grabs().contains(&(mask, symbol)));
            }
        }
        assert!(!jwm.layout_cancel_key(Mods::CONTROL | Mods::ALT));
        jwm.state.clients[dragged].geometry.x += 40;
        jwm.cancel_pointer_drag(&mut backend);
        assert_eq!(live_rect(&jwm, dragged), original_rect);
        assert_eq!(jwm.effective_key_grabs(), original_grabs);
    }

    #[test]
    fn drag_escape_binding_is_temporary_and_preserves_unrelated_modifiers() {
        use crate::backend::common_define::{Mods, keys};
        let (mut jwm, mut backend, dragged, _) = jwm_with_drag_after_focus_moved();
        jwm.drag_ctl = None;
        let original = jwm.effective_key_grabs();
        let client = &mut jwm.state.clients[dragged];
        client.state.is_floating = false;
        let window = client.win;
        jwm.start_pointer_drag(&mut backend, dragged, DragMode::Reorder)
            .unwrap();
        assert_eq!(original, jwm.effective_key_grabs());
        jwm.activate_pointer_drag(&mut backend).unwrap();
        assert!(
            jwm.effective_key_grabs()
                .contains(&(Mods::empty(), keys::KEY_Escape))
        );
        assert!(!jwm.layout_cancel_key(Mods::ALT | Mods::CONTROL));
        jwm.cancel_pointer_drag(&mut backend);
        assert!(jwm.drag_ctl.is_none());
        assert_eq!(original, jwm.effective_key_grabs());
        assert_eq!(jwm.wintoclient(window), Some(dragged));
    }

    #[test]
    fn wm_animation_samples_reset_only_their_windows_through_the_final_frame() {
        use crate::core::animation::{AnimationKind, Easing};
        use crate::core::types::Rect;
        use std::time::{Duration, Instant};

        let (mut jwm, _, animated, stationary) = jwm_with_tab_group();
        let mut backend = RenderSpyBackend::new();
        let window = jwm.state.clients[animated].win;
        let other = jwm.state.clients[stationary].win;
        let geometry = [live_rect(&jwm, animated), live_rect(&jwm, stationary)];
        let target = geometry[0];
        let from = Rect::new(target.x - 200, target.y + 40, target.w, target.h);
        jwm.animations.start(
            animated,
            from,
            target,
            Duration::from_secs(1),
            Easing::Spring,
            AnimationKind::Layout,
        );
        jwm.tick_animations(&mut backend);
        assert_eq!(backend.reflow_resets, vec![window]);
        assert!(!backend.reflow_resets.contains(&other));
        assert!(jwm.animations.active.contains_key(&animated));
        assert_eq!(live_rect(&jwm, animated), geometry[0]);
        assert_eq!(live_rect(&jwm, stationary), geometry[1]);

        // The endpoint is still a WM sample, and must not seed a second
        // compositor interpolation when the next static scene is submitted.
        backend.reflow_resets.clear();
        jwm.animations.active.get_mut(&animated).unwrap().started_at =
            Instant::now() - Duration::from_secs(2);
        jwm.tick_animations(&mut backend);
        assert_eq!(backend.reflow_resets, vec![window]);
        assert!(!jwm.animations.active.contains_key(&animated));
        assert_eq!(live_rect(&jwm, animated), geometry[0]);
        assert_eq!(live_rect(&jwm, stationary), geometry[1]);

        backend.reflow_resets.clear();
        jwm.tick_animations(&mut backend);
        assert!(backend.reflow_resets.is_empty());
    }

    #[test]
    fn a_groups_only_change_opens_the_gate_on_the_tick() {
        let (mut jwm, _mon_key, _first, second) = jwm_with_tab_group();
        let mut backend = RenderSpyBackend::new();
        // Wayland's only delivery point is this tick: the udev loop never
        // calls render_compositor_immediate. A change that dirties nothing
        // in the compositor — an xdg_toplevel title change carries no new
        // buffer — must open the gate here, or the strip paints the old
        // title until unrelated damage happens along.
        backend.needs_render = false;

        jwm.tick_animations(&mut backend);
        assert_eq!(backend.window_groups_pushes.len(), 1);
        assert_eq!(backend.rendered_frames, 1);

        // Nothing changed: the gate stays shut.
        jwm.tick_animations(&mut backend);
        assert_eq!(backend.window_groups_pushes.len(), 1);
        assert_eq!(backend.rendered_frames, 1);

        if let Some(client) = jwm.state.clients.get_mut(second) {
            client.name = "renamed with no new buffer".to_string();
        }
        jwm.tick_animations(&mut backend);
        assert_eq!(backend.window_groups_pushes.len(), 2);
        assert_eq!(backend.rendered_frames, 2);
        assert_eq!(
            backend.window_groups_pushes[1][0].tabs[1].title,
            "renamed with no new buffer"
        );
    }

    #[test]
    fn a_tab_drag_ignores_wheel_and_secondary_buttons_until_left_release() {
        let (mut jwm, mon, first, second) = jwm_with_tab_group();
        let mut backend = RenderSpyBackend::new();
        let [x, y, w, h] = jwm.monitor_tab_bar(mon, 2).unwrap();
        let y = f64::from(y + h * 0.5);
        let destination = f64::from(x + w * 0.75);
        capture_press(&mut jwm, &mut backend, f64::from(x + w * 0.25), y);
        jwm.on_motion_notify_internal(&mut backend, None, destination as i32, y as i32, 1001)
            .unwrap();
        assert!(jwm.tab_drag.unwrap().activated);
        let target = HitTarget::Background { output: None };
        for detail in [4, 5, 6, 7, 2, 3] {
            jwm.handle_event(
                &mut backend,
                BackendEvent::ButtonPress {
                    target,
                    state: 0,
                    detail,
                    time: 1010,
                    root_x: destination,
                    root_y: y,
                },
            )
            .unwrap();
            jwm.handle_event(
                &mut backend,
                BackendEvent::ButtonRelease {
                    target,
                    detail,
                    time: 1020,
                    root_x: destination,
                    root_y: y,
                },
            )
            .unwrap();
            assert!(jwm.tab_drag.is_some());
            assert!(backend.window_ops.closed.lock().unwrap().is_empty());
            assert_eq!(jwm.tab_group_clients(mon), [first, second]);
        }
        capture_release(&mut jwm, &mut backend, destination, y);
        assert!(jwm.tab_drag.is_none());
        assert_eq!(jwm.tab_group_clients(mon), [second, first]);
    }

    #[test]
    fn tab_release_checks_the_drag_threshold_even_without_a_motion_event() {
        let (mut jwm, mon, first, second) = jwm_with_tab_group();
        let mut backend = RenderSpyBackend::new();
        let [x, y, w, h] = jwm.monitor_tab_bar(mon, 2).unwrap();
        let seam = f64::from(x + w * 0.5);
        let y = f64::from(y + h * 0.5);
        // A click that crosses the cell boundary by one pixel stays a click.
        capture_press(&mut jwm, &mut backend, seam - 1.0, y);
        capture_release(&mut jwm, &mut backend, seam, y);
        assert_eq!(jwm.tab_group_clients(mon), [first, second]);
        capture_press(&mut jwm, &mut backend, seam - 100.0, y);
        capture_release(&mut jwm, &mut backend, seam + 100.0, y);
        assert_eq!(jwm.tab_group_clients(mon), [second, first]);
        assert!(jwm.tab_drag.is_none());
    }

    #[test]
    fn a_modal_that_swallows_the_release_disarms_the_tab_drag() {
        use crate::jwm::window_tabs::TabDragCtl;

        let (mut jwm, mon_key, first, _second) = jwm_with_tab_group();
        let mut backend = RenderSpyBackend::new();
        let order_before = jwm.state.monitor_clients[mon_key].clone();

        // The strip drag holds no grab, so the keyboard is free and a
        // capture can take the screen mid-drag. Its early return swallows
        // the release that should have ended the gesture; a drag left armed
        // past that would commit on the next release anywhere at all.
        jwm.tab_drag = Some(TabDragCtl {
            client: first,
            mon: mon_key,
            start_root: (100.0, 10.0),
            activated: true,
        });
        jwm.features.screenshot.active = true;
        <Jwm as WMController>::on_button_release(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            1,
            0,
        );
        assert!(
            jwm.tab_drag.is_none(),
            "the modal release must take the drag with it"
        );
        assert_eq!(jwm.state.monitor_clients[mon_key], order_before);

        // The later, unrelated release finds nothing parked and reorders
        // nothing.
        jwm.features.screenshot.active = false;
        jwm.last_mouse_root = (400.0, 10.0);
        <Jwm as WMController>::on_button_release(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            1,
            0,
        );
        assert_eq!(jwm.state.monitor_clients[mon_key], order_before);
    }

    #[test]
    fn a_flick_inside_the_post_focus_window_still_activates_the_tab_drag() {
        use crate::jwm::window_tabs::TabDragCtl;

        let (mut jwm, mon_key, first, _second) = jwm_with_tab_group();
        let mut backend = RenderSpyBackend::new();
        // Alt+j, an explicit activation and every new map suppress
        // pointer-driven focus for 200-300 ms. A reorder drag is not a focus
        // change, so its threshold has to be crossed inside that window too
        // — behind the guard a quick flick silently stayed a click.
        jwm.suppress_mouse_focus_until =
            Some(std::time::Instant::now() + std::time::Duration::from_secs(5));
        jwm.tab_drag = Some(TabDragCtl {
            client: first,
            mon: mon_key,
            start_root: (100.0, 10.0),
            activated: false,
        });

        jwm.on_motion_notify_internal(&mut backend, None, 400, 10, 0)
            .unwrap();

        assert!(
            jwm.tab_drag
                .expect("the drag survives the motion")
                .activated,
            "the threshold must be read before the focus guard"
        );
    }

    #[test]
    fn wide_desktop_motion_does_not_wrap_through_i16() {
        use crate::jwm::window_tabs::TabDragCtl;

        let (mut jwm, mon_key, first, _second) = jwm_with_tab_group();
        let mut backend = RenderSpyBackend::new();
        // Four 8K outputs sit past 32767; truncating to i16 would wrap
        // 32770 to -25536 and fire a reorder drag from a 10px nudge.
        jwm.tab_drag = Some(TabDragCtl {
            client: first,
            mon: mon_key,
            start_root: (32760.0, 10.0),
            activated: false,
        });

        jwm.on_motion_notify_internal(&mut backend, None, 32770, 10, 0)
            .unwrap();

        assert!(
            !jwm.tab_drag
                .expect("the drag survives the motion")
                .activated,
            "root coords past i16::MAX must keep the true pixel delta"
        );
    }

    #[test]
    fn the_switcher_refuses_while_another_modal_owns_the_session() {
        let (mut jwm, ..) = jwm_with_tab_group();
        let mut backend = RenderSpyBackend::new();
        // Over IPC a silent `Ok` tells the caller the switcher opened when
        // nothing happened at all; the other unsatisfiable openers all
        // report the refusal.
        jwm.features.expose_active = true;

        let error = jwm
            .window_switcher(&mut backend, &WMArgEnum::Int(1))
            .expect_err("a modal session must be reported, not swallowed");

        assert!(error.to_string().contains("window switcher"));
        assert!(!jwm.features.system_ui.is_window_switcher());
    }

    #[test]
    fn switcher_release_prefers_the_event_mask_or_queries_live_state_on_x11() {
        use crate::backend::common_define::keys;
        use crate::jwm::features::system_ui::{ListRow, RowData, SystemUiState};

        for event_has_mask in [true, false] {
            let mut jwm = empty_jwm();
            let mut backend = RenderSpyBackend::new();
            backend.key_ops.release_keysym = Some(keys::KEY_Alt_L);
            backend
                .input_ops
                .solar_query_enabled
                .store(true, AtomicOrdering::Relaxed);
            jwm.features.window_switcher_mods = Mods::ALT;
            jwm.features.system_ui = SystemUiState::window_switcher(
                vec![ListRow {
                    key: "only-row".into(),
                    text: "Window".into(),
                    data: RowData::WindowSwitcher {
                        window: 0x900,
                        client_key: ClientKey::default(),
                    },
                }],
                0,
            );
            // Wayland's live mask is deliberately different from the mask
            // captured with the release. For X11 only the live mask exists.
            for (post, stays_open) in [(Mods::ALT, true), (Mods::empty(), false)] {
                let live = if event_has_mask {
                    Mods::ALT ^ post
                } else {
                    post
                };
                backend
                    .input_ops
                    .solar_button_mask
                    .store(u32::from(live.bits()), AtomicOrdering::Relaxed);
                jwm.handle_event(
                    &mut backend,
                    BackendEvent::KeyRelease {
                        keycode: 64,
                        state_after: event_has_mask.then_some(post.bits()),
                        time: 1,
                    },
                )
                .unwrap();
                assert_eq!(jwm.features.system_ui.is_window_switcher(), stays_open);
            }
        }
    }

    #[test]
    fn the_wheel_steps_the_switcher_while_a_click_still_ends_it() {
        use crate::jwm::features::system_ui::{ListRow, RowData, SystemUiState};

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let rows = (0..3u64)
            .map(|n| ListRow {
                key: n.to_string(),
                text: format!("window {n}"),
                data: RowData::WindowSwitcher {
                    window: 0x900 + n,
                    client_key: ClientKey::default(),
                },
            })
            .collect();
        jwm.features.system_ui = SystemUiState::window_switcher(rows, 0);

        // The panel took a button grab so a click on a row can commit it, and
        // on X11 that same grab delivers the wheel as buttons 4-7. A scroll
        // asks for the next row; folding it into "anything but button 1
        // cancels" threw away a gesture whose modifier was still held.
        backend.system_ui_hit = SystemUiHitTarget::Panel;
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            5,
            0,
        );
        assert!(
            jwm.features.system_ui.is_window_switcher(),
            "a scroll must not end the gesture"
        );
        assert_eq!(
            jwm.features.system_ui.selected_switcher_window(),
            Some(0x901)
        );
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            4,
            0,
        );
        assert_eq!(
            jwm.features.system_ui.selected_switcher_window(),
            Some(0x900)
        );

        // The horizontal wheel is the Left/Right twin used by the other
        // shell panels. Button 6 steps backward and wraps onto the tail.
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            6,
            0,
        );
        assert!(jwm.features.system_ui.is_window_switcher());
        assert_eq!(
            jwm.features.system_ui.selected_switcher_window(),
            Some(0x902)
        );

        // A scroll away from the card moves nothing, the way it does not on
        // any other panel.
        backend.system_ui_hit = SystemUiHitTarget::Outside;
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            5,
            0,
        );
        assert_eq!(
            jwm.features.system_ui.selected_switcher_window(),
            Some(0x902)
        );

        // A real click that is not the picking one still cancels.
        <Jwm as WMController>::on_button_press(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            0,
            3,
            0,
        );
        assert!(!jwm.features.system_ui.is_active());
    }

    #[test]
    fn native_layout_picker_leases_and_restores_the_compositor() {
        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        backend.compositor_enabled = false;
        let start = current_layout(&jwm);

        jwm.cyclelayout(&mut backend, &WMArgEnum::Int(1)).unwrap();

        assert!(jwm.features.system_ui.is_layout_picker());
        assert!(jwm.features.system_ui_temporary_compositor);
        assert_eq!(backend.compositor_transitions, [true]);
        assert_eq!(&current_layout(&jwm), start.cycle_next());

        jwm.confirm_layout_picker(&mut backend);
        assert!(!backend.compositor_enabled);
        assert!(!jwm.features.system_ui_temporary_compositor);
        assert_eq!(backend.compositor_transitions, [true, false]);
    }

    #[test]
    fn hidden_state_requests_are_idempotent_and_toggle_current_state() {
        assert!(requested_hidden_state(NetWmAction::Add, false));
        assert!(requested_hidden_state(NetWmAction::Add, true));
        assert!(!requested_hidden_state(NetWmAction::Remove, true));
        assert!(!requested_hidden_state(NetWmAction::Remove, false));
        assert!(requested_hidden_state(NetWmAction::Toggle, false));
        assert!(!requested_hidden_state(NetWmAction::Toggle, true));
    }

    fn jwm_with_stacking_target() -> (Jwm, ClientKey, WindowId, WindowId) {
        use crate::core::models::WMClient;

        let mut jwm = jwm_with_monitor();
        let monitor = jwm.state.monitor_order[0];
        let target = WindowId::from_raw(0x5151);
        let selected = WindowId::from_raw(0x5252);
        let mut keys = Vec::new();
        for window in [target, selected] {
            let mut client = WMClient::new(window);
            client.mon = Some(monitor);
            client.state.tags = 1;
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, monitor);
            jwm.state
                .monitor_stack
                .entry(monitor)
                .expect("monitor stack entry")
                .or_default()
                .push(key);
            keys.push(key);
        }
        jwm.state.monitors[monitor].tag_set[0] = 1;
        jwm.state.monitors[monitor].set_selected_client_for_current_tag(Some(keys[1]));
        (jwm, keys[0], target, selected)
    }

    #[test]
    fn stacking_requests_restack_immediately_and_keep_above_below_exclusive() {
        let (mut jwm, key, target, selected) = jwm_with_stacking_target();
        let mut backend = RenderSpyBackend::new();
        backend.x11_client_list = true;
        let monitor = jwm.state.clients[key].mon.unwrap();
        jwm.restack(&mut backend, Some(monitor)).unwrap();
        assert_eq!(jwm.last_stacking[monitor], [target, selected]);

        for (action, flag, expected, order) in [
            (
                NetWmAction::Add,
                NetWmState::Above,
                (true, false),
                [selected, target],
            ),
            (
                NetWmAction::Add,
                NetWmState::Below,
                (false, true),
                [target, selected],
            ),
            (
                NetWmAction::Toggle,
                NetWmState::Below,
                (false, false),
                [target, selected],
            ),
        ] {
            jwm.handle_event(
                &mut backend,
                BackendEvent::WindowStateRequest {
                    window: target,
                    action,
                    state: flag,
                },
            )
            .unwrap();
            let client = &jwm.state.clients[key];
            assert_eq!((client.state.is_above, client.state.is_below), expected);
            assert_eq!(
                backend.property_ops.stacking_flags.lock().unwrap()[&target],
                expected
            );
            assert_eq!(jwm.last_stacking[monitor], order);
            assert_eq!(backend.pager_stacks.last().unwrap(), &order);
            assert_eq!(
                backend.window_ops.restacks.lock().unwrap().last().unwrap(),
                &order
            );
        }
        let calls = backend.window_ops.restacks.lock().unwrap().len();
        jwm.on_window_state_request(&mut backend, target, NetWmAction::Remove, NetWmState::Below);
        assert_eq!(backend.window_ops.restacks.lock().unwrap().len(), calls);
        assert_eq!(
            backend.pager_stacks,
            [[selected, target], [target, selected]]
        );
        assert_eq!(
            jwm.client_stack_windows(&jwm.state.client_order),
            [target, selected]
        );
    }

    #[test]
    fn failed_stacking_property_write_restores_the_previous_atoms_and_state() {
        let (mut jwm, key, target, _) = jwm_with_stacking_target();
        let mut backend = RenderSpyBackend::new();
        jwm.state.clients[key].state.is_below = true;
        backend
            .property_ops
            .stacking_flags
            .lock()
            .unwrap()
            .insert(target, (false, true));
        backend
            .property_ops
            .fail_next_above_write
            .store(true, AtomicOrdering::Relaxed);

        assert!(
            apply_external_stacking_request(
                &mut jwm,
                &mut backend,
                key,
                NetWmAction::Add,
                NetWmState::Above,
            )
            .is_err()
        );
        let client = &jwm.state.clients[key];
        assert_eq!(
            (client.state.is_above, client.state.is_below),
            (false, true)
        );
        assert_eq!(
            backend.property_ops.stacking_flags.lock().unwrap()[&target],
            (false, true)
        );
        assert!(backend.window_ops.restacks.lock().unwrap().is_empty());
    }

    #[test]
    fn failed_stacking_order_restores_properties_state_and_physical_order() {
        let (mut jwm, key, target, selected) = jwm_with_stacking_target();
        let mut backend = RenderSpyBackend::new();
        backend.x11_client_list = true;
        let monitor = jwm.state.clients[key].mon.unwrap();
        jwm.restack(&mut backend, Some(monitor)).unwrap();
        backend.window_ops.restacks.lock().unwrap().clear();
        backend
            .window_ops
            .fail_next_restack
            .store(true, AtomicOrdering::Relaxed);

        assert!(
            apply_external_stacking_request(
                &mut jwm,
                &mut backend,
                key,
                NetWmAction::Add,
                NetWmState::Above,
            )
            .is_err()
        );
        let client = &jwm.state.clients[key];
        assert_eq!(
            (client.state.is_above, client.state.is_below),
            (false, false)
        );
        assert_eq!(
            backend.property_ops.stacking_flags.lock().unwrap()[&target],
            (false, false)
        );
        assert_eq!(jwm.last_stacking[monitor], [target, selected]);
        assert!(backend.pager_stacks.is_empty());
        assert_eq!(
            *backend.window_ops.restacks.lock().unwrap(),
            vec![vec![selected, target], vec![target, selected]],
            "a failed partial restack must not suppress the repair using the old cache"
        );
    }

    #[test]
    fn fullscreen_output_moves_focus_tags_and_restore_geometry_together() {
        use crate::core::types::Rect;
        use crate::jwm::monitor::test_support::DisplaySpyBackend;

        let (mut jwm, left, right) = jwm_with_two_monitors();
        jwm.state.output_map.insert(left, OutputId(20));
        jwm.state.output_map.insert(right, OutputId(10));
        jwm.state.monitors[right].tag_set = [4, 4];
        let mut backend = DisplaySpyBackend::new(vec![output_info(10, 1920), output_info(20, 0)]);
        let window = WindowId::from_raw(0x4647);
        let key =
            add_maximize_test_client(&mut jwm, left, window, Rect::new(50, 90, 640, 480), true);
        let request = |name: &str| BackendEvent::FullscreenOnOutput {
            window,
            output_name: name.into(),
        };
        for (name, monitor, x, tags) in [
            ("test-10", right, 1920, 4),
            ("test-10", right, 1920, 4),
            ("test-20", left, 0, 1),
            ("test-10", right, 1920, 4),
        ] {
            jwm.handle_event(&mut backend, request(name)).unwrap();
            let client = &jwm.state.clients[key];
            assert!(client.state.is_fullscreen);
            assert_eq!(client.mon, Some(monitor));
            assert_eq!(client.state.tags, tags);
            assert_eq!(jwm.state.sel_mon, Some(monitor));
            assert_eq!(jwm.get_selected_client_key(), Some(key));
            let g = &client.geometry;
            assert_eq!((g.x, g.y, g.w, g.h), (x, 0, 1920, 1080));
            assert_eq!((g.old_x, g.old_y, g.old_w, g.old_h), (x + 50, 90, 640, 480));
        }
        jwm.handle_event(
            &mut backend,
            BackendEvent::ForeignToplevelSetFullscreen(window, false),
        )
        .unwrap();
        let client = &jwm.state.clients[key];
        assert!(!client.state.is_fullscreen);
        let g = &client.geometry;
        assert_eq!((g.x, g.y, g.w, g.h), (1970, 90, 640, 480));
    }

    #[test]
    fn fullscreen_hint_skips_locked_missing_ambiguous_and_background_moves() {
        use crate::core::types::Rect;
        use crate::jwm::monitor::test_support::DisplaySpyBackend;

        let (mut jwm, left, right) = jwm_with_two_monitors();
        jwm.state.output_map.insert(left, OutputId(10));
        jwm.state.output_map.insert(right, OutputId(20));
        let mut backend = DisplaySpyBackend::new(vec![output_info(10, 0), output_info(20, 1920)]);
        let window = WindowId::from_raw(0x4648);
        let key =
            add_maximize_test_client(&mut jwm, left, window, Rect::new(50, 90, 640, 480), true);
        let request = |name: &str| BackendEvent::FullscreenOnOutput {
            window,
            output_name: name.into(),
        };
        jwm.handle_event(&mut backend, request("removed")).unwrap();
        assert!(jwm.state.clients[key].state.is_fullscreen);
        assert_eq!(jwm.state.clients[key].mon, Some(left));
        backend.output_ops.outputs.push(output_info(20, 3840));
        jwm.handle_event(&mut backend, request("test-20")).unwrap();
        assert_eq!(jwm.state.clients[key].mon, Some(left));
        backend.output_ops.outputs.pop();
        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(1)).unwrap();
        assert!(jwm.monitor_key_is_locked(right));
        jwm.handle_event(&mut backend, request("test-20")).unwrap();
        assert_eq!(jwm.state.clients[key].mon, Some(left));
        assert!(jwm.lift_monitor_lock(&mut backend, 1));
        let other = add_maximize_test_client(
            &mut jwm,
            left,
            WindowId::from_raw(0x4649),
            Rect::new(180, 120, 320, 240),
            true,
        );
        jwm.handle_event(&mut backend, request("test-20")).unwrap();
        assert_eq!(jwm.state.clients[key].mon, Some(left));
        assert_eq!(jwm.get_selected_client_key(), Some(other));
    }

    #[test]
    fn fullscreen_policy_events_resize_and_restore_a_floating_client_once() {
        use crate::core::models::WMClient;

        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        let monitor = jwm.state.monitor_order[0];
        // This scenario restores a visible client; an off-view fullscreen
        // exit deliberately stages its return rectangle off-screen.
        jwm.state.monitors[monitor].tag_set = [1, 1];
        let monitor_geometry = &mut jwm.state.monitors[monitor].geometry;
        monitor_geometry.m_w = 1920;
        monitor_geometry.m_h = 1080;
        monitor_geometry.w_w = 1920;
        monitor_geometry.w_h = 1080;

        let window = WindowId::from_raw(0x4646);
        let mut client = WMClient::new(window);
        client.mon = Some(monitor);
        client.state.tags = 1;
        client.state.is_floating = true;
        client.geometry.x = 80;
        client.geometry.y = 60;
        client.geometry.w = 640;
        client.geometry.h = 480;
        client.geometry.border_w = 3;
        let key = jwm.insert_client(client);
        jwm.attach_to_monitor(key, monitor);
        jwm.state.monitors[monitor].set_selected_client_for_current_tag(Some(key));

        // Duplicate client requests must not overwrite the return geometry
        // with the monitor-sized rectangle that the first request applied.
        for action in [NetWmAction::Add, NetWmAction::Add] {
            jwm.handle_event(
                &mut backend,
                BackendEvent::WindowStateRequest {
                    window,
                    action,
                    state: NetWmState::Fullscreen,
                },
            )
            .unwrap();
            let client = &jwm.state.clients[key];
            assert!(client.state.is_fullscreen);
            assert!(backend.property_ops.is_fullscreen(window));
            assert_eq!(
                (
                    client.geometry.x,
                    client.geometry.y,
                    client.geometry.w,
                    client.geometry.h
                ),
                (0, 0, 1920, 1080)
            );
            assert_eq!(client.geometry.border_w, 0);
        }

        jwm.handle_event(
            &mut backend,
            BackendEvent::WindowStateRequest {
                window,
                action: NetWmAction::Remove,
                state: NetWmState::Fullscreen,
            },
        )
        .unwrap();
        let client = &jwm.state.clients[key];
        assert!(!client.state.is_fullscreen);
        assert!(client.state.is_floating);
        assert!(!backend.property_ops.is_fullscreen(window));
        assert_eq!(
            (
                client.geometry.x,
                client.geometry.y,
                client.geometry.w,
                client.geometry.h
            ),
            (80, 60, 640, 480)
        );
        assert_eq!(client.geometry.border_w, 3);
    }

    /// One monitor on a 1920x1080 output whose top 30 pixels are reserved:
    /// `m_*` is the output and `w_*` the 1920x1050 area below the strip.
    /// JWM's own bar is hidden on the current tag, so `w_*` is the whole
    /// work area and the maximized rectangles below are exact numbers.
    fn jwm_with_maximize_monitor() -> (Jwm, crate::jwm::MonitorKey) {
        let mut jwm = jwm_with_monitor();
        let monitor = jwm.state.monitor_order[0];
        // Clients attached here really join the monitor's layout lists.
        jwm.state.monitor_clients.insert(monitor, Vec::new());
        jwm.state.monitor_stack.insert(monitor, Vec::new());
        let monitor_ref = &mut jwm.state.monitors[monitor];
        monitor_ref.lt = std::rc::Rc::new(crate::core::layout::LayoutEnum::TILE);
        monitor_ref.tag_set[0] = 1;
        let pertag = monitor_ref.pertag.as_mut().expect("pertag");
        let current = pertag.cur_tag;
        pertag.show_bars[current] = false;
        let geometry = &mut monitor_ref.geometry;
        (geometry.m_x, geometry.m_y, geometry.m_w, geometry.m_h) = (0, 0, 1920, 1080);
        (geometry.w_x, geometry.w_y, geometry.w_w, geometry.w_h) = (0, 30, 1920, 1050);
        assert_eq!(
            jwm.maximize_work_area(monitor),
            Some(crate::core::types::Rect::new(0, 30, 1920, 1050))
        );
        (jwm, monitor)
    }

    /// A selected client at `rect` with a 2-pixel border. A floating one
    /// also rests there (`floating_*`).
    fn add_maximize_test_client(
        jwm: &mut Jwm,
        monitor: crate::jwm::MonitorKey,
        window: WindowId,
        rect: crate::core::types::Rect,
        floating: bool,
    ) -> ClientKey {
        use crate::core::models::WMClient;

        let mut client = WMClient::new(window);
        client.mon = Some(monitor);
        client.state.tags = 1;
        client.state.is_floating = floating;
        client.geometry.x = rect.x;
        client.geometry.y = rect.y;
        client.geometry.w = rect.w;
        client.geometry.h = rect.h;
        client.geometry.border_w = 2;
        if floating {
            client.geometry.floating_x = rect.x;
            client.geometry.floating_y = rect.y;
            client.geometry.floating_w = rect.w;
            client.geometry.floating_h = rect.h;
        }
        let key = jwm.insert_client(client);
        jwm.attach_to_monitor(key, monitor);
        jwm.state.monitors[monitor].set_selected_client_for_current_tag(Some(key));
        key
    }

    fn live_rect(jwm: &Jwm, key: ClientKey) -> crate::core::types::Rect {
        let geometry = &jwm.state.clients[key].geometry;
        crate::core::types::Rect::new(geometry.x, geometry.y, geometry.w, geometry.h)
    }

    fn floating_slot(jwm: &Jwm, key: ClientKey) -> crate::core::types::Rect {
        let geometry = &jwm.state.clients[key].geometry;
        crate::core::types::Rect::new(
            geometry.floating_x,
            geometry.floating_y,
            geometry.floating_w,
            geometry.floating_h,
        )
    }

    fn server_rect(backend: &RenderSpyBackend) -> crate::core::types::Rect {
        let geometry = *backend.window_ops.geometry.lock().unwrap();
        crate::core::types::Rect::new(geometry.x, geometry.y, geometry.w as i32, geometry.h as i32)
    }

    fn send_maximize_request(
        jwm: &mut Jwm,
        backend: &mut RenderSpyBackend,
        window: WindowId,
        action: NetWmAction,
        axes: MaximizeAxes,
    ) {
        jwm.handle_event(
            backend,
            BackendEvent::WindowMaximizeRequest {
                window,
                action,
                axes,
                source: crate::backend::api::EwmhSourceIndication::Unspecified,
            },
        )
        .unwrap();
    }

    fn send_axis_state_request(
        jwm: &mut Jwm,
        backend: &mut RenderSpyBackend,
        window: WindowId,
        action: NetWmAction,
        state: NetWmState,
    ) {
        jwm.handle_event(
            backend,
            BackendEvent::WindowStateRequest {
                window,
                action,
                state,
            },
        )
        .unwrap();
    }

    #[test]
    fn window_maximize_request_runs_one_transaction_and_restores_exactly() {
        use crate::core::types::Rect;

        let (mut jwm, monitor) = jwm_with_maximize_monitor();
        let mut backend = RenderSpyBackend::new();
        let window = WindowId::from_raw(0x6d01);
        let original = Rect::new(300, 200, 640, 480);
        let key = add_maximize_test_client(&mut jwm, monitor, window, original, true);
        // The work area minus the 2-pixel border on each side; no gaps.
        let maximized = Rect::new(0, 30, 1916, 1046);

        send_maximize_request(
            &mut jwm,
            &mut backend,
            window,
            NetWmAction::Add,
            MaximizeAxes::BOTH,
        );
        let client = &jwm.state.clients[key];
        assert_eq!(client.state.maximized_axes(), MaximizeAxes::BOTH);
        assert_eq!(live_rect(&jwm, key), maximized);
        assert_eq!(client.geometry.maximize_restore_rect, Some(original));
        assert_eq!(floating_slot(&jwm, key), original);
        assert_eq!(
            *backend.property_ops.maximized_writes.lock().unwrap(),
            vec![(window, MaximizeAxes::BOTH)],
            "one request is one published state change"
        );
        assert_eq!(server_rect(&backend), maximized);

        send_maximize_request(
            &mut jwm,
            &mut backend,
            window,
            NetWmAction::Remove,
            MaximizeAxes::BOTH,
        );
        let client = &jwm.state.clients[key];
        assert_eq!(client.state.maximized_axes(), MaximizeAxes::NONE);
        assert_eq!(live_rect(&jwm, key), original);
        assert_eq!(client.geometry.maximize_restore_rect, None);
        assert_eq!(floating_slot(&jwm, key), original);
        assert_eq!(
            backend.property_ops.published_maximize(window),
            MaximizeAxes::NONE
        );
        assert_eq!(server_rect(&backend), original);
    }

    #[test]
    fn legacy_per_axis_state_requests_route_through_the_same_transaction() {
        use crate::core::types::Rect;

        let (mut jwm, monitor) = jwm_with_maximize_monitor();
        let mut backend = RenderSpyBackend::new();
        let window = WindowId::from_raw(0x6d02);
        let original = Rect::new(300, 200, 640, 480);
        let key = add_maximize_test_client(&mut jwm, monitor, window, original, true);

        send_axis_state_request(
            &mut jwm,
            &mut backend,
            window,
            NetWmAction::Add,
            NetWmState::MaximizedVert,
        );
        assert_eq!(
            jwm.state.clients[key].state.maximized_axes(),
            MaximizeAxes::VERT
        );
        assert_eq!(live_rect(&jwm, key), Rect::new(300, 30, 640, 1046));

        send_axis_state_request(
            &mut jwm,
            &mut backend,
            window,
            NetWmAction::Add,
            NetWmState::MaximizedHorz,
        );
        let client = &jwm.state.clients[key];
        assert_eq!(client.state.maximized_axes(), MaximizeAxes::BOTH);
        assert_eq!(live_rect(&jwm, key), Rect::new(0, 30, 1916, 1046));
        assert_eq!(
            client.geometry.maximize_restore_rect,
            Some(original),
            "adding the second axis must keep the first axis' restore rect"
        );

        send_axis_state_request(
            &mut jwm,
            &mut backend,
            window,
            NetWmAction::Toggle,
            NetWmState::MaximizedVert,
        );
        assert_eq!(
            jwm.state.clients[key].state.maximized_axes(),
            MaximizeAxes::HORZ
        );
        assert_eq!(live_rect(&jwm, key), Rect::new(0, 200, 1916, 480));

        send_axis_state_request(
            &mut jwm,
            &mut backend,
            window,
            NetWmAction::Toggle,
            NetWmState::MaximizedHorz,
        );
        let client = &jwm.state.clients[key];
        assert_eq!(client.state.maximized_axes(), MaximizeAxes::NONE);
        assert_eq!(live_rect(&jwm, key), original);
        assert_eq!(client.geometry.maximize_restore_rect, None);
        assert_eq!(
            backend.property_ops.published_maximize(window),
            MaximizeAxes::NONE
        );
    }

    #[test]
    fn paired_toggle_from_a_half_maximized_window_maximizes_both_axes() {
        use crate::core::types::Rect;

        let (mut jwm, monitor) = jwm_with_maximize_monitor();
        let mut backend = RenderSpyBackend::new();
        let window = WindowId::from_raw(0x6d03);
        let original = Rect::new(300, 200, 640, 480);
        let key = add_maximize_test_client(&mut jwm, monitor, window, original, true);

        send_axis_state_request(
            &mut jwm,
            &mut backend,
            window,
            NetWmAction::Add,
            NetWmState::MaximizedVert,
        );
        assert_eq!(
            jwm.state.clients[key].state.maximized_axes(),
            MaximizeAxes::VERT
        );

        // One `_NET_WM_STATE` toggle naming both atoms: a half-maximized
        // window becomes fully maximized instead of swapping its axes.
        send_maximize_request(
            &mut jwm,
            &mut backend,
            window,
            NetWmAction::Toggle,
            MaximizeAxes::BOTH,
        );
        assert_eq!(
            jwm.state.clients[key].state.maximized_axes(),
            MaximizeAxes::BOTH
        );
        assert_eq!(live_rect(&jwm, key), Rect::new(0, 30, 1916, 1046));
        assert_eq!(
            backend.property_ops.published_maximize(window),
            MaximizeAxes::BOTH
        );

        send_maximize_request(
            &mut jwm,
            &mut backend,
            window,
            NetWmAction::Toggle,
            MaximizeAxes::BOTH,
        );
        let client = &jwm.state.clients[key];
        assert_eq!(client.state.maximized_axes(), MaximizeAxes::NONE);
        assert_eq!(live_rect(&jwm, key), original);
        assert_eq!(client.geometry.maximize_restore_rect, None);
    }

    #[test]
    fn tiled_client_maximize_request_is_refused_with_authoritative_reply() {
        use crate::core::types::Rect;

        let (mut jwm, monitor) = jwm_with_maximize_monitor();
        let mut backend = RenderSpyBackend::new();
        let window = WindowId::from_raw(0x6d04);
        let tile = Rect::new(0, 30, 956, 1046);
        let key = add_maximize_test_client(&mut jwm, monitor, window, tile, false);

        send_maximize_request(
            &mut jwm,
            &mut backend,
            window,
            NetWmAction::Add,
            MaximizeAxes::BOTH,
        );

        let client = &jwm.state.clients[key];
        assert_eq!(client.state.maximized_axes(), MaximizeAxes::NONE);
        assert!(!client.state.is_floating);
        assert!(!client.state.maximize_restore_tiled);
        assert_eq!(client.geometry.maximize_restore_rect, None);
        assert_eq!(live_rect(&jwm, key), tile);
        assert_eq!(
            *backend.property_ops.maximized_writes.lock().unwrap(),
            vec![(window, MaximizeAxes::NONE)],
            "a refusal republishes the current state"
        );
        assert_eq!(
            server_rect(&backend),
            tile,
            "a refusal replies with the authoritative geometry"
        );
    }

    #[test]
    fn float_layout_maximize_promotes_and_unmaximize_retiles() {
        use crate::core::types::Rect;

        let (mut jwm, monitor) = jwm_with_maximize_monitor();
        jwm.state.monitors[monitor].lt = std::rc::Rc::new(crate::core::layout::LayoutEnum::FLOAT);
        let mut backend = RenderSpyBackend::new();
        let window = WindowId::from_raw(0x6d05);
        let original = Rect::new(100, 120, 800, 600);
        let key = add_maximize_test_client(&mut jwm, monitor, window, original, false);
        // A floating neighbour makes the tiled/floating group split of
        // monitor_clients observable.
        let anchor = add_maximize_test_client(
            &mut jwm,
            monitor,
            WindowId::from_raw(0x6d06),
            Rect::new(1200, 600, 300, 200),
            true,
        );
        jwm.state.monitors[monitor].set_selected_client_for_current_tag(Some(key));
        assert_eq!(jwm.state.monitor_clients[monitor], vec![key, anchor]);
        let floating_before = floating_slot(&jwm, key);

        send_maximize_request(
            &mut jwm,
            &mut backend,
            window,
            NetWmAction::Add,
            MaximizeAxes::BOTH,
        );
        let client = &jwm.state.clients[key];
        assert!(client.state.is_floating);
        assert!(client.state.maximize_restore_tiled);
        assert_eq!(client.state.maximized_axes(), MaximizeAxes::BOTH);
        assert_eq!(live_rect(&jwm, key), Rect::new(0, 30, 1916, 1046));
        assert_eq!(
            floating_slot(&jwm, key),
            floating_before,
            "promotion keeps the pre-promotion floating rect"
        );
        assert_eq!(jwm.state.monitor_clients[monitor], vec![anchor, key]);

        send_maximize_request(
            &mut jwm,
            &mut backend,
            window,
            NetWmAction::Remove,
            MaximizeAxes::BOTH,
        );
        let client = &jwm.state.clients[key];
        assert!(!client.state.is_floating);
        assert!(!client.state.maximize_restore_tiled);
        assert_eq!(client.state.maximized_axes(), MaximizeAxes::NONE);
        assert_eq!(client.geometry.maximize_restore_rect, None);
        assert_eq!(live_rect(&jwm, key), original);
        assert_eq!(
            jwm.state.monitor_clients[monitor],
            vec![key, anchor],
            "the re-tiled client is back in the tiled group"
        );
    }

    #[test]
    fn failed_maximize_property_write_restores_client_and_atoms() {
        use crate::core::types::Rect;

        let (mut jwm, monitor) = jwm_with_maximize_monitor();
        let mut backend = RenderSpyBackend::new();
        let window = WindowId::from_raw(0x6d07);
        let key = add_maximize_test_client(
            &mut jwm,
            monitor,
            window,
            Rect::new(300, 200, 640, 480),
            true,
        );
        let before = jwm.state.clients[key].clone();
        let order_before = jwm.state.monitor_clients[monitor].clone();
        backend
            .property_ops
            .fail_next_maximized_write
            .store(true, AtomicOrdering::Relaxed);

        // The transaction error is logged; the event itself is handled.
        send_maximize_request(
            &mut jwm,
            &mut backend,
            window,
            NetWmAction::Add,
            MaximizeAxes::BOTH,
        );

        assert_eq!(jwm.state.clients[key], before);
        assert_eq!(jwm.state.monitor_clients[monitor], order_before);
        let writes = backend.property_ops.maximized_writes.lock().unwrap();
        assert_eq!(
            writes
                .iter()
                .rev()
                .find(|(written, _)| *written == window)
                .map(|&(_, axes)| axes),
            Some(MaximizeAxes::NONE),
            "the rollback republishes the previous atoms"
        );
    }

    /// Floating client at `rect`, realized maximized on `axes` with `restore`
    /// as its restore rect and resting slot (M4).
    fn add_realized_maximize_client(
        jwm: &mut Jwm,
        monitor: crate::jwm::MonitorKey,
        window: WindowId,
        rect: crate::core::types::Rect,
        axes: MaximizeAxes,
        restore: crate::core::types::Rect,
    ) -> ClientKey {
        let key = add_maximize_test_client(jwm, monitor, window, rect, true);
        let client = &mut jwm.state.clients[key];
        client.state.set_maximized_axes(axes);
        client.geometry.maximize_restore_rect = Some(restore);
        client.geometry.floating_x = restore.x;
        client.geometry.floating_y = restore.y;
        client.geometry.floating_w = restore.w;
        client.geometry.floating_h = restore.h;
        assert!(client.state.is_maximize_realized());
        key
    }

    #[test]
    fn wayland_configured_sync_leaves_a_maximized_window_alone() {
        use crate::core::types::Rect;

        let (mut jwm, monitor) = jwm_with_maximize_monitor();
        let mut backend = RenderSpyBackend::new();
        let maximized_window = WindowId::from_raw(0x6d08);
        let maximized = Rect::new(0, 30, 1916, 1046);
        let restore = Rect::new(300, 200, 640, 480);
        let maximized_key = add_realized_maximize_client(
            &mut jwm,
            monitor,
            maximized_window,
            maximized,
            MaximizeAxes::BOTH,
            restore,
        );

        sync_configured_client_geometry(&mut jwm, &mut backend, maximized_window, 5, 5, 300, 200);
        assert_eq!(live_rect(&jwm, maximized_key), maximized);
        assert_eq!(floating_slot(&jwm, maximized_key), restore);
        assert_eq!(
            jwm.state.clients[maximized_key]
                .geometry
                .maximize_restore_rect,
            Some(restore)
        );

        // Regression guard: an ordinary floating window still follows its
        // committed size, in both the live and the floating slot.
        let floating_window = WindowId::from_raw(0x6d09);
        let floating_key =
            add_maximize_test_client(&mut jwm, monitor, floating_window, restore, true);
        sync_configured_client_geometry(&mut jwm, &mut backend, floating_window, 5, 5, 300, 200);
        assert_eq!(live_rect(&jwm, floating_key), Rect::new(5, 5, 300, 200));
        assert_eq!(floating_slot(&jwm, floating_key), Rect::new(5, 5, 300, 200));
    }

    #[test]
    fn wayland_configured_sync_refuses_client_geometry_for_policy_owned_windows() {
        use crate::core::types::Rect;

        let (mut jwm, monitor) = jwm_with_maximize_monitor();
        let mut backend = RenderSpyBackend::new();
        let restore = Rect::new(100, 100, 800, 600);
        let client_chosen = Rect::new(1500, 800, 480, 270);

        // PiP: the corner rectangle is live, floating_* is the way back.
        let pip_window = WindowId::from_raw(0x6d0b);
        let pip = add_maximize_test_client(&mut jwm, monitor, pip_window, restore, true);
        assert!(jwm.set_client_pip(&mut backend, pip, true).unwrap());
        let pip_rect = live_rect(&jwm, pip);
        assert_ne!(pip_rect, restore);
        assert_eq!(floating_slot(&jwm, pip), restore);

        // Fullscreen: the output rectangle.
        let fullscreen_window = WindowId::from_raw(0x6d0c);
        let output = Rect::new(0, 0, 1920, 1080);
        let fullscreen =
            add_maximize_test_client(&mut jwm, monitor, fullscreen_window, output, true);
        jwm.state.clients[fullscreen].state.is_fullscreen = true;

        // Parked on a hidden tag: off screen, visible rectangle in its slot.
        let parked_window = WindowId::from_raw(0x6d0d);
        let parked_rect = Rect::new(-1000, 100, 640, 480);
        let parked = add_maximize_test_client(&mut jwm, monitor, parked_window, parked_rect, true);
        {
            let geometry = &mut jwm.state.clients[parked].geometry;
            geometry.hidden_x = Some(parked_rect.x);
            geometry.hidden_restore_rect = Some(restore);
        }

        for (window, key, owned, floating) in [
            (pip_window, pip, pip_rect, restore),
            (fullscreen_window, fullscreen, output, output),
            (parked_window, parked, parked_rect, parked_rect),
        ] {
            sync_configured_client_geometry(
                &mut jwm,
                &mut backend,
                window,
                client_chosen.x,
                client_chosen.y,
                client_chosen.w as u32,
                client_chosen.h as u32,
            );
            assert_eq!(live_rect(&jwm, key), owned, "{window:?} keeps its rect");
            assert_eq!(
                floating_slot(&jwm, key),
                floating,
                "{window:?} keeps its floating slot"
            );
            // The backend already granted the client's rect; policy pushes
            // its own back.
            assert_eq!(server_rect(&backend), owned, "{window:?} is reasserted");
        }
        assert_eq!(
            jwm.state.clients[parked].geometry.hidden_restore_rect,
            Some(restore)
        );

        // Leaving PiP after the refused resize returns to the real rect.
        jwm.set_client_pip(&mut backend, pip, false).unwrap();
        assert_eq!(live_rect(&jwm, pip), restore);
    }

    #[test]
    fn physical_snap_uses_outer_origin_and_keeps_the_destination_during_animation() {
        use crate::core::animation::{AnimationKind, Easing};
        use crate::core::types::Rect;

        let (mut jwm, monitor) = jwm_with_maximize_monitor();
        let mut backend = RenderSpyBackend::new();
        backend.compositor_enabled = false;
        let win = WindowId::from_raw(0x6dc0);
        let original = Rect::new(80, 100, 300, 300);
        let key = add_maximize_test_client(&mut jwm, monitor, win, original, true);
        jwm.snap_window(
            &mut backend,
            &WMArgEnum::StringVec(vec!["center-third".into()]),
        )
        .unwrap();
        let destination = Rect::new(640, 30, 636, 1046);
        assert_eq!(live_rect(&jwm, key), destination);
        // Emulate a host presenting the initial frame of the animation.
        *backend.window_ops.geometry.lock().unwrap() = crate::backend::api::Geometry {
            x: original.x,
            y: original.y,
            w: original.w as u32,
            h: original.h as u32,
            border: 2,
        };
        jwm.animations.start(
            key,
            original,
            destination,
            std::time::Duration::from_secs(1),
            Easing::Linear,
            AnimationKind::Layout,
        );
        jwm.sync_focused_floating_geometry(&mut backend);
        assert_eq!(live_rect(&jwm, key), destination);
        assert_eq!(floating_slot(&jwm, key), destination);
        // An ordinary user move after the animation must still read the host.
        jwm.animations.remove(key);
        jwm.sync_focused_floating_geometry(&mut backend);
        assert_eq!(live_rect(&jwm, key), original);
    }

    #[test]
    fn sync_focused_floating_geometry_leaves_a_maximized_window_alone() {
        use crate::core::types::Rect;

        let (mut jwm, monitor) = jwm_with_maximize_monitor();
        let mut backend = RenderSpyBackend::new();
        let window = WindowId::from_raw(0x6d0a);
        let maximized = Rect::new(0, 30, 1916, 1046);
        let restore = Rect::new(300, 200, 640, 480);
        let key = add_realized_maximize_client(
            &mut jwm,
            monitor,
            window,
            maximized,
            MaximizeAxes::BOTH,
            restore,
        );
        assert_eq!(jwm.get_selected_client_key(), Some(key));
        assert_ne!(
            server_rect(&backend),
            maximized,
            "the server must report a different rect for this test to mean anything"
        );

        jwm.sync_focused_floating_geometry(&mut backend);

        assert_eq!(live_rect(&jwm, key), maximized);
        assert_eq!(floating_slot(&jwm, key), restore);
    }

    #[test]
    fn attention_state_requests_are_idempotent_and_toggle_current_state() {
        assert!(requested_attention_state(NetWmAction::Add, false));
        assert!(requested_attention_state(NetWmAction::Add, true));
        assert!(!requested_attention_state(NetWmAction::Remove, true));
        assert!(!requested_attention_state(NetWmAction::Remove, false));
        assert!(requested_attention_state(NetWmAction::Toggle, false));
        assert!(!requested_attention_state(NetWmAction::Toggle, true));
    }

    #[test]
    fn removing_skip_taskbar_statically_adopts_hidden_window_once() {
        use crate::core::models::WMClient;

        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        let monitor = jwm.state.monitor_order[0];
        let monitor_num = jwm.state.monitors[monitor].num;
        let shelf = CompositorRect::new(30.0, 700.0, 48.0, 48.0);
        jwm.minimized_dock_shelves.insert(monitor_num, shelf);

        let window = WindowId::from_raw(0x4242);
        let mut client = WMClient::new(window);
        client.mon = Some(monitor);
        client.state.tags = 1;
        client.state.is_hidden = true;
        client.state.skip_taskbar = true;
        let client_key = jwm.insert_client(client);
        jwm.attach_to_monitor(client_key, monitor);

        jwm.on_window_state_request(
            &mut backend,
            window,
            NetWmAction::Remove,
            NetWmState::SkipTaskbar,
        );
        assert_eq!(backend.dock_geometry_updates, vec![(window, Some(shelf))]);
        assert_eq!(backend.compositor_static_ensures, vec![window]);

        jwm.on_window_state_request(
            &mut backend,
            window,
            NetWmAction::Remove,
            NetWmState::SkipTaskbar,
        );
        assert_eq!(backend.dock_geometry_updates.len(), 1);
        assert_eq!(backend.compositor_static_ensures.len(), 1);
    }

    #[test]
    fn adding_skip_taskbar_forgets_hidden_visual_without_restoring_the_client() {
        use crate::core::models::WMClient;

        let mut jwm = jwm_with_monitor();
        let mut backend = RenderSpyBackend::new();
        let monitor = jwm.state.monitor_order[0];
        let monitor_num = jwm.state.monitors[monitor].num;
        let shelf = CompositorRect::new(30.0, 700.0, 48.0, 48.0);
        jwm.minimized_dock_shelves.insert(monitor_num, shelf);

        let window = WindowId::from_raw(0x4343);
        let mut client = WMClient::new(window);
        client.mon = Some(monitor);
        client.state.tags = 1;
        client.state.is_hidden = true;
        let client_key = jwm.insert_client(client);
        jwm.attach_to_monitor(client_key, monitor);

        jwm.on_window_state_request(
            &mut backend,
            window,
            NetWmAction::Add,
            NetWmState::SkipTaskbar,
        );
        assert!(jwm.state.clients[client_key].state.is_hidden);
        assert!(jwm.state.clients[client_key].state.skip_taskbar);
        assert_eq!(backend.compositor_forgotten_visuals, vec![window]);
        assert!(backend.compositor_minimized_updates.is_empty());
        assert_eq!(backend.dock_geometry_updates, vec![(window, None)]);

        // The ineligible retirement path is intentionally repeatable: an
        // earlier checked map/attribute confirmation may have failed after
        // the property bit committed. Repeating Add safely retries target
        // withdrawal and visual retirement; removing the bit then follows the
        // static geometry-before-ensure adoption path.
        jwm.on_window_state_request(
            &mut backend,
            window,
            NetWmAction::Add,
            NetWmState::SkipTaskbar,
        );
        assert_eq!(backend.compositor_forgotten_visuals, vec![window, window]);

        jwm.on_window_state_request(
            &mut backend,
            window,
            NetWmAction::Remove,
            NetWmState::SkipTaskbar,
        );
        assert!(jwm.state.clients[client_key].state.is_hidden);
        assert!(!jwm.state.clients[client_key].state.skip_taskbar);
        assert_eq!(
            backend.dock_geometry_updates,
            vec![(window, None), (window, None), (window, Some(shelf))]
        );
        assert_eq!(backend.compositor_static_ensures, vec![window]);
        assert!(backend.compositor_minimized_updates.is_empty());
    }

    #[test]
    fn attention_state_requests_sync_the_client_and_compositor() {
        use crate::core::models::WMClient;

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let window = WindowId::from_raw(42);
        let client = jwm.insert_client(WMClient::new(window));

        for (action, expected) in [
            (NetWmAction::Add, true),
            (NetWmAction::Add, true),
            (NetWmAction::Remove, false),
            (NetWmAction::Toggle, true),
            (NetWmAction::Toggle, false),
        ] {
            jwm.on_window_state_request(&mut backend, window, action, NetWmState::DemandsAttention);

            let state = &jwm.state.clients[client].state;
            assert_eq!(state.demands_attention, expected);
            assert_eq!(state.is_urgent, expected);
            assert_eq!(backend.compositor_urgency.last(), Some(&(window, expected)));
        }
        assert_eq!(backend.compositor_urgency.len(), 5);
    }

    #[test]
    fn icccm_seturgent_is_the_client_and_compositor_sync_point() {
        use crate::core::models::WMClient;

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let window = WindowId::from_raw(43);
        let client = jwm.insert_client(WMClient::new(window));

        jwm.seturgent(&mut backend, client, true).unwrap();
        assert!(jwm.state.clients[client].state.is_urgent);
        assert_eq!(backend.compositor_urgency, vec![(window, true)]);

        jwm.seturgent(&mut backend, client, false).unwrap();
        assert!(!jwm.state.clients[client].state.is_urgent);
        assert_eq!(
            backend.compositor_urgency,
            vec![(window, true), (window, false)]
        );
    }

    #[test]
    fn attention_request_outcome_mirrors_the_urgency_hint_suppression() {
        // Unfocused, outside Do Not Disturb: the request stands.
        assert!(attention_request_outcome(
            NetWmAction::Add,
            false,
            false,
            false
        ));
        assert!(attention_request_outcome(
            NetWmAction::Toggle,
            false,
            false,
            false
        ));
        // The focused window already has the user's attention.
        assert!(!attention_request_outcome(
            NetWmAction::Add,
            false,
            true,
            false
        ));
        // Do Not Disturb silences it.
        assert!(!attention_request_outcome(
            NetWmAction::Add,
            false,
            false,
            true
        ));
        assert!(!attention_request_outcome(
            NetWmAction::Toggle,
            false,
            false,
            true
        ));
        assert!(!attention_request_outcome(
            NetWmAction::Remove,
            true,
            false,
            false
        ));
    }

    #[test]
    fn attention_requests_honor_dnd_focus_and_a_standing_urgency_hint() {
        use crate::core::types::Rect;

        let (mut jwm, monitor) = jwm_with_maximize_monitor();
        let mut backend = RenderSpyBackend::new();
        let window = WindowId::from_raw(0x6e11);
        let key = add_maximize_test_client(
            &mut jwm,
            monitor,
            window,
            Rect::new(100, 100, 400, 300),
            true,
        );
        let focused_window = WindowId::from_raw(0x6e12);
        let focused = add_maximize_test_client(
            &mut jwm,
            monitor,
            focused_window,
            Rect::new(600, 100, 400, 300),
            true,
        );
        assert_eq!(jwm.get_selected_client_key(), Some(focused));
        let request = |jwm: &mut Jwm, backend: &mut RenderSpyBackend, win, action| {
            jwm.on_window_state_request(backend, win, action, NetWmState::DemandsAttention);
        };
        let last_attention_write = |backend: &RenderSpyBackend| {
            backend
                .property_ops
                .attention_writes
                .lock()
                .unwrap()
                .last()
                .copied()
        };

        // Do Not Disturb refuses the request and clears the published atom.
        jwm.do_not_disturb = true;
        request(&mut jwm, &mut backend, window, NetWmAction::Add);
        assert!(!jwm.state.clients[key].state.demands_attention);
        assert!(!jwm.state.clients[key].state.is_urgent);
        assert_eq!(last_attention_write(&backend), Some((window, false)));
        assert_eq!(backend.compositor_urgency.last(), Some(&(window, false)));
        jwm.do_not_disturb = false;

        // The focused window already has the user's attention.
        request(&mut jwm, &mut backend, focused_window, NetWmAction::Add);
        assert!(!jwm.state.clients[focused].state.demands_attention);
        assert!(!jwm.state.clients[focused].state.is_urgent);
        assert_eq!(
            last_attention_write(&backend),
            Some((focused_window, false))
        );

        // An unfocused window outside Do Not Disturb gets it.
        request(&mut jwm, &mut backend, window, NetWmAction::Add);
        assert!(jwm.state.clients[key].state.demands_attention);
        assert!(jwm.state.clients[key].state.is_urgent);
        assert_eq!(last_attention_write(&backend), Some((window, true)));

        // Dropping the EWMH flag keeps a standing ICCCM urgency hint.
        backend
            .property_ops
            .wm_hints_urgent
            .store(true, AtomicOrdering::Relaxed);
        request(&mut jwm, &mut backend, window, NetWmAction::Remove);
        assert!(!jwm.state.clients[key].state.demands_attention);
        assert!(jwm.state.clients[key].state.is_urgent);
        assert_eq!(last_attention_write(&backend), Some((window, false)));
        assert_eq!(backend.compositor_urgency.last(), Some(&(window, true)));
    }

    /// EWMH: the WM clears DEMANDS_ATTENTION once the window has the
    /// user's attention. Focusing it drops the flag, the published atom and
    /// the urgency they implied, so the tag highlight and the Dock's urgent
    /// badge go away and a later Toggle starts from the real state. The
    /// client also raised its ICCCM hint: focus clears that first, so the
    /// attention helper's WM_HINTS read-back cannot keep the window urgent.
    #[test]
    fn focusing_a_window_clears_its_attention_request() {
        use crate::core::types::Rect;

        let (mut jwm, monitor) = jwm_with_maximize_monitor();
        let mut backend = RenderSpyBackend::new();
        let window = WindowId::from_raw(0x6e31);
        let key = add_maximize_test_client(
            &mut jwm,
            monitor,
            window,
            Rect::new(100, 100, 400, 300),
            true,
        );
        let focused = add_maximize_test_client(
            &mut jwm,
            monitor,
            WindowId::from_raw(0x6e32),
            Rect::new(600, 100, 400, 300),
            true,
        );
        assert_eq!(jwm.get_selected_client_key(), Some(focused));

        jwm.on_window_state_request(
            &mut backend,
            window,
            NetWmAction::Add,
            NetWmState::DemandsAttention,
        );
        backend
            .property_ops
            .wm_hints_urgent
            .store(true, AtomicOrdering::Relaxed);
        assert!(jwm.state.clients[key].state.demands_attention);
        assert!(jwm.state.clients[key].state.is_urgent);

        jwm.focus(&mut backend, Some(key)).unwrap();

        assert_eq!(jwm.get_selected_client_key(), Some(key));
        let state = &jwm.state.clients[key].state;
        assert!(!state.demands_attention);
        assert!(!state.is_urgent);
        assert!(
            !backend
                .property_ops
                .wm_hints_urgent
                .load(AtomicOrdering::Relaxed)
        );
        assert_eq!(
            backend.property_ops.attention_writes.lock().unwrap().last(),
            Some(&(window, false))
        );
        assert_eq!(backend.compositor_urgency.last(), Some(&(window, false)));
        // Minimized, it would no longer carry the Dock's urgent badge.
        let mut minimized = jwm.state.clients[key].clone();
        minimized.state.is_hidden = true;
        let mut clients = slotmap::SlotMap::with_key();
        let minimized_key: ClientKey = clients.insert(minimized);
        let dock = StatusBarBuilder::get_minimized_windows(&clients, &[minimized_key], 0);
        assert_eq!(dock.len(), 1);
        assert_eq!(
            dock[0].flags & xbar_core::shared_structures::MINIMIZED_WINDOW_FLAG_URGENT,
            0
        );

        // Refocusing a window that asked for nothing writes no atom.
        let writes = backend.property_ops.attention_writes.lock().unwrap().len();
        jwm.focus(&mut backend, Some(focused)).unwrap();
        jwm.focus(&mut backend, Some(key)).unwrap();
        assert_eq!(
            backend.property_ops.attention_writes.lock().unwrap().len(),
            writes
        );
    }

    #[test]
    fn deleting_wm_hints_restores_input_and_urgency_only_for_interactive_clients() {
        use crate::core::types::Rect;
        let (mut jwm, monitor) = jwm_with_maximize_monitor();
        let mut backend = RenderSpyBackend::new();
        let key = add_maximize_test_client(
            &mut jwm,
            monitor,
            WindowId::from_raw(0x6e71),
            Rect::new(100, 100, 400, 300),
            true,
        );
        add_maximize_test_client(
            &mut jwm,
            monitor,
            WindowId::from_raw(0x6e72),
            Rect::new(600, 100, 400, 300),
            true,
        );
        for desktop in [false, true] {
            backend
                .property_ops
                .desktop_role
                .store(desktop, AtomicOrdering::Relaxed);
            backend
                .property_ops
                .wm_hints_no_input
                .store(true, AtomicOrdering::Relaxed);
            backend
                .property_ops
                .wm_hints_urgent
                .store(true, AtomicOrdering::Relaxed);
            jwm.updatewmhints(&mut backend, key);
            assert!(jwm.state.clients[key].state.never_focus);
            assert!(jwm.state.clients[key].state.is_urgent);
            backend
                .property_ops
                .wm_hints_urgent
                .store(false, AtomicOrdering::Relaxed);
            assert!(
                backend
                    .property_ops
                    .get_wm_hints(jwm.state.clients[key].win)
                    .is_none()
            );
            jwm.updatewmhints(&mut backend, key);
            assert_eq!(jwm.state.clients[key].state.never_focus, desktop);
            assert!(!jwm.state.clients[key].state.is_urgent);
        }
    }

    /// The mirror of an EWMH Remove that keeps a standing ICCCM hint: a
    /// client that drops its urgency hint while its DEMANDS_ATTENTION
    /// request still stands stays urgent until that request goes too.
    #[test]
    fn dropping_the_urgency_hint_keeps_a_standing_attention_request_urgent() {
        use crate::core::types::Rect;

        let (mut jwm, monitor) = jwm_with_maximize_monitor();
        let mut backend = RenderSpyBackend::new();
        let window = WindowId::from_raw(0x6e61);
        let key = add_maximize_test_client(
            &mut jwm,
            monitor,
            window,
            Rect::new(100, 100, 400, 300),
            true,
        );
        let focused = add_maximize_test_client(
            &mut jwm,
            monitor,
            WindowId::from_raw(0x6e62),
            Rect::new(600, 100, 400, 300),
            true,
        );
        assert_eq!(jwm.get_selected_client_key(), Some(focused));

        backend
            .property_ops
            .wm_hints_present
            .store(true, AtomicOrdering::Relaxed);
        backend
            .property_ops
            .wm_hints_urgent
            .store(true, AtomicOrdering::Relaxed);
        jwm.updatewmhints(&mut backend, key);
        assert!(jwm.state.clients[key].state.is_urgent);
        jwm.on_window_state_request(
            &mut backend,
            window,
            NetWmAction::Add,
            NetWmState::DemandsAttention,
        );
        assert!(jwm.state.clients[key].state.demands_attention);

        // The client clears its ICCCM hint; the EWMH request still stands.
        backend
            .property_ops
            .wm_hints_urgent
            .store(false, AtomicOrdering::Relaxed);
        jwm.updatewmhints(&mut backend, key);
        assert!(jwm.state.clients[key].state.demands_attention);
        assert!(jwm.state.clients[key].state.is_urgent);
        assert_eq!(backend.compositor_urgency.last(), Some(&(window, true)));

        // Deleting WM_HINTS entirely also leaves the EWMH request intact.
        backend
            .property_ops
            .wm_hints_present
            .store(false, AtomicOrdering::Relaxed);
        jwm.updatewmhints(&mut backend, key);
        assert!(jwm.state.clients[key].state.demands_attention);
        assert!(jwm.state.clients[key].state.is_urgent);

        // Withdrawn as well, nothing keeps it urgent.
        jwm.on_window_state_request(
            &mut backend,
            window,
            NetWmAction::Remove,
            NetWmState::DemandsAttention,
        );
        jwm.updatewmhints(&mut backend, key);
        assert!(!jwm.state.clients[key].state.is_urgent);
        assert_eq!(backend.compositor_urgency.last(), Some(&(window, false)));
    }

    /// A workspace activation whose mask names no configured tag is a
    /// producer bug; policy drops it instead of refocusing, re-arranging and
    /// broadcasting a `tag/view` for tag 0. A real one still switches.
    #[test]
    fn workspace_activation_without_a_configured_tag_is_ignored() {
        use crate::core::types::Rect;

        let (mut jwm, monitor) = jwm_with_maximize_monitor();
        let mut backend = RenderSpyBackend::new();
        let first = add_maximize_test_client(
            &mut jwm,
            monitor,
            WindowId::from_raw(0x6e71),
            Rect::new(100, 100, 400, 300),
            true,
        );
        add_maximize_test_client(
            &mut jwm,
            monitor,
            WindowId::from_raw(0x6e72),
            Rect::new(600, 100, 400, 300),
            true,
        );
        // Select the client that is not at the top of the stack, so any
        // refocus would show up as a restack.
        jwm.state.monitors[monitor].set_selected_client_for_current_tag(Some(first));
        let stack_before = jwm.state.monitor_stack[monitor].clone();
        assert_ne!(stack_before.first(), Some(&first));
        let tags_before = jwm.state.monitors[monitor].tag_set;

        // Bit 31 is past the default nine tags.
        assert!(CONFIG.load().tagmask() & (1 << 31) == 0);
        jwm.handle_event(
            &mut backend,
            BackendEvent::WorkspaceActivate {
                monitor: None,
                tag_mask: 1 << 31,
            },
        )
        .unwrap();
        assert_eq!(jwm.state.monitors[monitor].tag_set, tags_before);
        assert_eq!(jwm.state.monitor_stack[monitor], stack_before);

        jwm.handle_event(
            &mut backend,
            BackendEvent::WorkspaceActivate {
                monitor: None,
                tag_mask: 0b10,
            },
        )
        .unwrap();
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), 0b10);
    }

    /// An ext-workspace activation names its group's monitor: that monitor
    /// is selected and switches, not the focused one. One naming no monitor
    /// (the X11 root request) switches the selected monitor; one naming a
    /// monitor that is gone, or one behind a lock shade, changes nothing.
    #[test]
    fn workspace_activation_switches_the_monitor_it_names() {
        let (mut jwm, left, right) = jwm_with_two_monitors();
        let mut backend = RenderSpyBackend::new();
        assert_eq!(jwm.state.monitor_order, vec![left, right]);
        let tags = |jwm: &Jwm| {
            (
                jwm.state.monitors[left].get_active_tags(),
                jwm.state.monitors[right].get_active_tags(),
            )
        };
        assert_eq!(tags(&jwm), (0b1, 0b1));

        jwm.activate_workspace(&mut backend, Some(1), 0b100);
        assert_eq!(jwm.state.sel_mon, Some(right));
        assert_eq!(tags(&jwm), (0b1, 0b100));

        // No monitor named: the selected one.
        jwm.activate_workspace(&mut backend, None, 0b10);
        assert_eq!(jwm.state.sel_mon, Some(right));
        assert_eq!(tags(&jwm), (0b1, 0b10));

        // A vanished monitor index is not redirected elsewhere.
        jwm.activate_workspace(&mut backend, Some(2), 0b1000);
        assert_eq!(jwm.state.sel_mon, Some(right));
        assert_eq!(tags(&jwm), (0b1, 0b10));

        // Nor is a shaded one switched behind its shade.
        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(jwm.monitor_is_locked(0));
        jwm.activate_workspace(&mut backend, Some(0), 0b1000);
        assert_eq!(jwm.state.sel_mon, Some(right));
        assert_eq!(tags(&jwm), (0b1, 0b10));

        // A root pager request follows selection, including its lock state.
        jwm.state.sel_mon = Some(left);
        jwm.activate_workspace(&mut backend, None, 0b1000);
        assert_eq!(tags(&jwm), (0b1, 0b10));
    }

    /// The event carries the monitor the request named, whatever the
    /// backend family. Regression: the dispatcher trusted `monitor` only on
    /// the Wayland family and read it as the X11 root request's placeholder
    /// 0 otherwise, so on any other family (tests run with the default X11
    /// family) a named monitor was silently replaced by the selected one.
    #[test]
    fn workspace_activate_event_passes_the_named_monitor_through() {
        let (mut jwm, left, right) = jwm_with_two_monitors();
        let mut backend = RenderSpyBackend::new();
        let tags = |jwm: &Jwm| {
            (
                jwm.state.monitors[left].get_active_tags(),
                jwm.state.monitors[right].get_active_tags(),
            )
        };
        assert_eq!(jwm.state.sel_mon, Some(left));

        jwm.handle_event(
            &mut backend,
            BackendEvent::WorkspaceActivate {
                monitor: Some(1),
                tag_mask: 0b100,
            },
        )
        .unwrap();
        assert_eq!(jwm.state.sel_mon, Some(right));
        assert_eq!(tags(&jwm), (0b1, 0b100));

        // Naming no monitor switches only the selected one.
        jwm.handle_event(
            &mut backend,
            BackendEvent::WorkspaceActivate {
                monitor: None,
                tag_mask: 0b10,
            },
        )
        .unwrap();
        assert_eq!(jwm.state.sel_mon, Some(right));
        assert_eq!(tags(&jwm), (0b1, 0b10));
    }

    #[test]
    fn close_requests_reach_only_managed_clients() {
        use crate::core::models::WMClient;

        let mut jwm = empty_jwm();
        let mut backend = RenderSpyBackend::new();
        let managed = WindowId::from_raw(0x6e21);
        jwm.insert_client(WMClient::new(managed));
        // Not a client: JWM's own _NET_SUPPORTING_WM_CHECK window, a popup,
        // or a stale ID. X11 close_window would XKillClient its owner.
        let unmanaged = WindowId::from_raw(0x6e22);

        for window in [unmanaged, managed] {
            jwm.handle_event(&mut backend, BackendEvent::CloseWindowRequest { window })
                .unwrap();
            jwm.handle_event(&mut backend, BackendEvent::ForeignToplevelClose(window))
                .unwrap();
        }

        assert_eq!(
            *backend.window_ops.closed.lock().unwrap(),
            vec![managed, managed]
        );
    }

    #[test]
    fn foreign_toplevel_fullscreen_runs_the_shared_state_request() {
        use crate::core::types::Rect;

        let (mut jwm, monitor) = jwm_with_maximize_monitor();
        let mut backend = RenderSpyBackend::new();
        let window = WindowId::from_raw(0x6e31);
        let key = add_maximize_test_client(
            &mut jwm,
            monitor,
            window,
            Rect::new(100, 100, 400, 300),
            true,
        );

        jwm.handle_event(
            &mut backend,
            BackendEvent::ForeignToplevelSetFullscreen(window, true),
        )
        .unwrap();
        assert!(jwm.state.clients[key].state.is_fullscreen);
        assert!(
            backend
                .property_ops
                .fullscreen
                .load(AtomicOrdering::Relaxed)
        );

        jwm.handle_event(
            &mut backend,
            BackendEvent::ForeignToplevelSetFullscreen(window, false),
        )
        .unwrap();
        assert!(!jwm.state.clients[key].state.is_fullscreen);
        assert!(
            !backend
                .property_ops
                .fullscreen
                .load(AtomicOrdering::Relaxed)
        );
    }

    /// Two floating windows on the maximize fixture's monitor: `dragged`
    /// carries an activated MoveFloat drag, and the selection has moved on
    /// to `other` mid-drag, as Mod+j does with the keyboard left free.
    fn jwm_with_drag_after_focus_moved() -> (Jwm, RenderSpyBackend, ClientKey, ClientKey) {
        use crate::core::types::Rect;
        use crate::jwm::mouse_handler::DragCtl;

        let (mut jwm, monitor) = jwm_with_maximize_monitor();
        let mut backend = RenderSpyBackend::new();
        backend.track_drags = true;
        let dragged_window = WindowId::from_raw(0x6e41);
        let dragged_rect = Rect::new(300, 200, 640, 480);
        let dragged =
            add_maximize_test_client(&mut jwm, monitor, dragged_window, dragged_rect, true);
        let other = add_maximize_test_client(
            &mut jwm,
            monitor,
            WindowId::from_raw(0x6e42),
            Rect::new(900, 300, 500, 400),
            true,
        );
        assert_eq!(jwm.get_selected_client_key(), Some(other));
        jwm.drag_ctl = Some(DragCtl {
            client: dragged,
            win: dragged_window,
            mode: DragMode::MoveFloat,
            start_root: (320.0, 220.0),
            activated: true,
            was_floating: true,
            orig_geom: (
                dragged_rect.x,
                dragged_rect.y,
                dragged_rect.w,
                dragged_rect.h,
            ),
            orig_index: None,
            mon: Some(monitor),
            orig_maximize: jwm.maximize_snapshot(dragged),
        });
        (jwm, backend, dragged, other)
    }

    fn install_test_header(jwm: &mut Jwm, monitor: crate::jwm::MonitorKey) -> ClientKey {
        use crate::core::models::WMClient;
        use crate::jwm::types::{BarLaunchConfig, SecondaryBarInstance};
        let m = &mut jwm.state.monitors[monitor];
        let pertag = m.pertag.as_mut().unwrap();
        pertag.show_bars[pertag.cur_tag] = true;
        let id = m.num;
        let win = WindowId::from_raw(0x6e50);
        let mut panel = WMClient::new(win);
        panel.mon = Some(monitor);
        panel.state.is_dock = true;
        panel.geometry.x = m.geometry.m_x + 5;
        panel.geometry.y = 5;
        panel.geometry.w = 1910;
        panel.geometry.h = 42;
        let key = jwm.insert_client(panel);
        let path = format!(
            "/tmp/jwm-tag-drop-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let ring = xbar_core::shared_structures::SharedRingBufferOptions::new()
            .create(&path)
            .unwrap();
        let mut child = std::process::Command::new("/bin/true").spawn().unwrap();
        child.wait().unwrap();
        let now = std::time::Instant::now();
        jwm.secondary_bars.insert(
            id,
            SecondaryBarInstance {
                monitor_id: id,
                launch_config: BarLaunchConfig::for_monitor(&CONFIG.load(), id),
                last_strut: None,
                tag_targets: Default::default(),
                shmem: std::sync::Arc::new(ring),
                command_notifier: None,
                pid: child.id(),
                child,
                client_key: Some(key),
                window: Some(win),
                has_focus: false,
                last_spawn: now,
                next_health_check: now + std::time::Duration::from_secs(1),
            },
        );
        key
    }

    fn header_slot(monitor: i32, index: u32) -> xbar_core::shared_structures::SharedCommand {
        use xbar_core::shared_structures::{CommandType, SharedCommand};
        SharedCommand {
            wm_session_id: crate::jwm::wm_session_id(),
            flags: 1910,
            anchor_x: 52 + index as i32 * 40,
            anchor_y: 7,
            anchor_w: 32,
            anchor_h: 28,
            ..SharedCommand::new(CommandType::SetTagGeometry, 1 << index, monitor)
        }
    }

    #[test]
    fn header_tag_drop_tracks_the_grab_and_uses_the_release_slot_over_snap() {
        let (mut jwm, mut backend, dragged, other) = jwm_with_drag_after_focus_moved();
        let mon = jwm.state.clients[dragged].mon.unwrap();
        let id = jwm.state.monitors[mon].num;
        let before = floating_slot(&jwm, dragged);
        install_test_header(&mut jwm, mon);
        jwm.process_bar_commands(
            &mut backend,
            vec![(id, header_slot(id, 2)), (id, header_slot(id, 8))],
        );
        // Wayland need not expose a live interaction geometry.
        assert!(backend.interaction_geometry.is_none());
        recording_motion(&mut jwm, &mut backend, 153.0, 26.0);
        assert_eq!(
            backend.snap_previews.last(),
            Some(&Some((137.0, 12.0, 32.0, 28.0)))
        );
        assert_eq!(jwm.state.clients[dragged].state.tags, 1);
        assert!(jwm.header_tag_drop(169.0, 26.0).is_none(), "gap");
        assert!(jwm.header_tag_drop(153.0, 40.0).is_none(), "padding");
        capture_release(&mut jwm, &mut backend, 393.0, 26.0);
        assert_eq!(jwm.state.clients[dragged].state.tags, 256);
        assert_eq!(jwm.state.clients[other].state.tags, 1);
        assert_eq!(jwm.state.monitors[mon].get_active_tags(), 1);
        assert!(jwm.state.clients[dragged].state.is_floating);
        assert_eq!(floating_slot(&jwm, dragged), before);
        assert!(jwm.drag_ctl.is_none());
        assert_eq!(backend.track_releases, 1);
        assert_eq!(backend.snap_previews.last(), Some(&None));
    }

    #[test]
    fn header_tag_drop_rejects_stale_reports_hidden_bars_and_non_move_gestures() {
        let (mut jwm, mut backend, dragged, _) = jwm_with_drag_after_focus_moved();
        let mon = jwm.state.clients[dragged].mon.unwrap();
        let id = jwm.state.monitors[mon].num;
        let panel = install_test_header(&mut jwm, mon);
        let cmd = header_slot(id, 2);
        let mut stale = cmd;
        stale.wm_session_id = 0;
        jwm.process_bar_commands(&mut backend, vec![(id, stale), (id + 1, cmd)]);
        let hit = |jwm: &Jwm| jwm.header_tag_drop(153.0, 26.0).is_some();
        assert!(!hit(&jwm));
        jwm.process_bar_commands(&mut backend, vec![(id, cmd)]);
        assert!(hit(&jwm));
        jwm.state.clients[panel].geometry.w = 1000;
        assert!(!hit(&jwm));
        jwm.state.clients[panel].geometry.w = 1910;
        jwm.state.clients[dragged].state.is_sticky = true;
        assert!(!hit(&jwm));
        jwm.state.clients[dragged].state.is_sticky = false;
        for mode in [
            DragMode::Reorder,
            DragMode::ClientMove,
            DragMode::Resize(ResizeEdge::Top),
        ] {
            jwm.drag_ctl.as_mut().unwrap().mode = mode;
            assert!(!hit(&jwm));
        }
        let ctl = jwm.drag_ctl.as_mut().unwrap();
        ctl.mode = DragMode::MoveFloat;
        ctl.activated = false;
        ctl.start_root = (152.0, 26.0);
        assert!(!hit(&jwm));
        jwm.drag_ctl.as_mut().unwrap().activated = true;
        let pertag = jwm.state.monitors[mon].pertag.as_mut().unwrap();
        pertag.show_bars[pertag.cur_tag] = false;
        assert!(!hit(&jwm));
    }

    #[test]
    fn header_tag_drop_flick_moves_a_tile_directly_to_an_unlocked_second_output() {
        let (mut jwm, left, right) = jwm_with_two_monitors();
        let mut backend = RenderSpyBackend::new();
        backend.track_drags = true;
        let client = add_maximize_test_client(
            &mut jwm,
            left,
            WindowId::from_raw(0x6e60),
            crate::core::types::Rect::new(100, 100, 600, 400),
            false,
        );
        install_test_header(&mut jwm, right);
        jwm.process_bar_commands(&mut backend, vec![(1, header_slot(1, 8))]);
        jwm.last_mouse_root = (200.0, 180.0);
        jwm.movemouse(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(!jwm.drag_ctl.unwrap().activated);
        jwm.features.monitor_lock.lock(1, (1920, 0, 1920, 1080));
        assert!(jwm.header_tag_drop(2313.0, 26.0).is_none());
        jwm.features.monitor_lock.unlock(1);
        capture_release(&mut jwm, &mut backend, 2313.0, 26.0);
        assert_eq!(jwm.state.clients[client].mon, Some(right));
        assert_eq!(jwm.state.clients[client].state.tags, 256);
        assert!(!jwm.state.clients[client].state.is_floating);
        assert_eq!(jwm.state.sel_mon, Some(left));
        assert_eq!(jwm.state.monitors[left].get_active_tags(), 1);
        assert_eq!(jwm.state.monitors[right].get_active_tags(), 1);
    }

    /// The snap is planned for the window the user holds, not the
    /// selection: focus moving mid-drag neither snaps the newly selected
    /// window nor costs the held one its snap. Preview and drop agree.
    #[test]
    fn move_float_drop_snaps_the_dragged_window_after_focus_moved() {
        use crate::core::types::Rect;

        let (mut jwm, mut backend, dragged, other) = jwm_with_drag_after_focus_moved();
        let other_rect = live_rect(&jwm, other);
        let dragged_window = jwm.state.clients[dragged].win;
        let monitor = jwm.state.clients[dragged].mon.expect("dragged monitor");
        // Float snap halves fill the work area (bar strip excluded), not m_*.
        let work = jwm.maximize_work_area(monitor).expect("work area");
        let left_half = Rect::new(work.x, work.y, work.w / 2, work.h);
        // Where the backend moved the dragged window: at the left edge, in
        // the snap zone of the monitor.
        let dropped = Rect::new(2, 400, 640, 480);
        *backend.window_ops.geometry.lock().unwrap() = Geometry {
            x: dropped.x,
            y: dropped.y,
            w: dropped.w as u32,
            h: dropped.h as u32,
            border: 0,
        };
        backend.interaction_geometry = Some((
            dragged_window,
            dropped.x,
            dropped.y,
            dropped.w as u32,
            dropped.h as u32,
        ));

        jwm.handle_event(
            &mut backend,
            BackendEvent::MotionNotify {
                target: HitTarget::Background { output: None },
                root_x: 5.0,
                root_y: 500.0,
                time: 1,
            },
        )
        .unwrap();
        // The wobbly delta follows the window under the pointer.
        assert_eq!(backend.move_deltas, vec![dragged_window]);
        // The preview shows the held window's left-half snap, not a plan for
        // the selected window (which would be no snap at all: it sits far
        // from every edge).
        assert_eq!(
            backend.snap_previews.last().copied().flatten(),
            Some((
                left_half.x as f32,
                left_half.y as f32,
                left_half.w as f32,
                left_half.h as f32
            ))
        );

        jwm.handle_event(
            &mut backend,
            BackendEvent::ButtonRelease {
                target: HitTarget::Background { output: None },
                detail: 1,
                time: 2,
                root_x: 5.0,
                root_y: 500.0,
            },
        )
        .unwrap();

        assert!(jwm.drag_ctl.is_none());
        // The newly selected window is neither snapped nor resynced.
        assert_eq!(jwm.get_selected_client_key(), Some(other));
        assert_eq!(live_rect(&jwm, other), other_rect);
        assert_eq!(floating_slot(&jwm, other), other_rect);
        // The dragged window still floats, snapped into the left half (outer
        // rect, border included), and its floating slot follows it.
        let border = jwm.state.clients[dragged].geometry.border_w;
        let snapped = Rect::new(
            left_half.x + border,
            left_half.y + border,
            left_half.w - 2 * border,
            left_half.h - 2 * border,
        );
        assert!(jwm.state.clients[dragged].state.is_floating);
        assert_ne!(snapped, dropped);
        assert_eq!(live_rect(&jwm, dragged), snapped);
        assert_eq!(floating_slot(&jwm, dragged), snapped);

        // The return position belongs to the held window, including after a
        // focus change. It comes from the press, not the last drag sample.
        assert!(!jwm.features.snap_returns.contains_key(&other));
        assert!(jwm.features.snap_returns.contains_key(&dragged));
        if jwm.features.snap_assist.is_some() {
            // Dismiss the partner chooser as an Escape press would.
            jwm.close_system_ui(&mut backend);
        }
        jwm.focus(&mut backend, Some(dragged)).unwrap();
        jwm.restore_snap(&mut backend, &crate::jwm::WMArgEnum::Int(0))
            .unwrap();
        assert_eq!(live_rect(&jwm, dragged), Rect::new(300, 200, 640, 480));
        assert_eq!(live_rect(&jwm, other), other_rect);
    }

    #[test]
    fn moveresize_request_is_not_armed_for_a_window_focus_cannot_select() {
        use crate::core::types::Rect;
        const MOVERESIZE_MOVE: u32 = 8;

        let (mut jwm, monitor) = jwm_with_maximize_monitor();
        let mut backend = RenderSpyBackend::new();
        backend.track_drags = true;
        let hidden_window = WindowId::from_raw(0x6e51);
        let hidden = add_maximize_test_client(
            &mut jwm,
            monitor,
            hidden_window,
            Rect::new(100, 100, 400, 300),
            true,
        );
        // On tag 2 while the monitor shows tag 1.
        jwm.state.clients[hidden].state.tags = 0b10;
        let other_window = WindowId::from_raw(0x6e52);
        let other = add_maximize_test_client(
            &mut jwm,
            monitor,
            other_window,
            Rect::new(600, 100, 400, 300),
            true,
        );
        let selected = add_maximize_test_client(
            &mut jwm,
            monitor,
            WindowId::from_raw(0x6e53),
            Rect::new(900, 500, 400, 300),
            true,
        );

        jwm.on_moveresize_request(&mut backend, hidden_window, MOVERESIZE_MOVE);
        assert!(jwm.drag_ctl.is_none(), "no drag for a window nobody sees");
        assert_ne!(jwm.get_selected_client_key(), Some(hidden));

        // Regression guard: a visible, unselected window is selected and
        // armed as before.
        assert_eq!(jwm.get_selected_client_key(), Some(selected));
        jwm.on_moveresize_request(&mut backend, other_window, MOVERESIZE_MOVE);
        assert_eq!(jwm.get_selected_client_key(), Some(other));
        assert_eq!(jwm.drag_ctl.map(|ctl| ctl.client), Some(other));
    }
    fn master_resize_scene(
        layout: crate::core::layout::LayoutEnum,
        count: u32,
    ) -> (
        Jwm,
        RenderSpyBackend,
        crate::jwm::MonitorKey,
        Vec<ClientKey>,
    ) {
        use crate::core::types::Rect;
        let (mut jwm, mon) = jwm_with_maximize_monitor();
        jwm.state.monitors[mon].lt = std::rc::Rc::new(layout);
        jwm.state.monitors[mon].layout.n_master = 2;
        jwm.state.monitors[mon].layout.gap = 10;
        let mut keys = Vec::new();
        for i in 0..count {
            let key = add_maximize_test_client(
                &mut jwm,
                mon,
                WindowId::from_raw(0x7100 + u64::from(i)),
                Rect::new(50, 50, 640, 480),
                false,
            );
            jwm.state.clients[key].state.client_fact = 1.0;
            jwm.state.clients[key].size_hints.hints_valid = true;
            keys.push(key);
        }
        jwm.state.monitor_clients.insert(mon, keys.clone());
        jwm.state.monitors[mon].set_selected_client_for_current_tag(keys.first().copied());
        let mut backend = RenderSpyBackend::new();
        backend.track_drags = true;
        jwm.arrange(&mut backend, Some(mon));
        (jwm, backend, mon, keys)
    }

    #[test]
    fn master_resize_runtime_seeded_mixed_sequences_preserve_state() {
        use crate::core::layout::LayoutEnum;
        // Fixed seeds make every failure replayable. Exercise real arrange,
        // focus, retag and resize paths rather than a second layout model.
        for layout in LayoutEnum::all()
            .iter()
            .filter(|l| **l != LayoutEnum::FLOAT)
        {
            for seed in [0x51a7_u64, 0xc0ffee, 0xdeadbeef] {
                let (mut jwm, mut backend, mon, keys) = master_resize_scene(layout.clone(), 4);
                for &key in &keys {
                    let hints = &mut jwm.state.clients[key].size_hints;
                    hints.min_w = 80;
                    hints.min_h = 60;
                }
                let original = jwm.state.monitors[mon].clone();
                let mut rng = seed;
                let mut tags = [1_u32; 4];
                for step in 0..96 {
                    rng ^= rng << 13;
                    rng ^= rng >> 7;
                    rng ^= rng << 17;
                    // Repeatedly cross singleton, master-only and stack
                    // topologies, including removal of the previous anchor.
                    if step % 8 == 0 {
                        let count = [1, 4, 2, 3][(step / 8) % 4];
                        for (index, &key) in keys.iter().enumerate() {
                            tags[index] = if index < count { 1 } else { 2 };
                            jwm.move_client_to_tag(&mut backend, key, tags[index])
                                .unwrap();
                        }
                    }
                    let visible: Vec<_> = jwm.tileable_clients(mon).map(|tile| tile.key).collect();
                    let selected = visible[(rng as usize) % visible.len()];
                    jwm.focus(&mut backend, Some(selected)).unwrap();
                    jwm.arrange(&mut backend, Some(mon));
                    let delta = [-0.2, -0.05, 0.05, 0.2][((rng >> 8) as usize) % 4];
                    match step % 8 {
                        0 => {
                            jwm.reset_layout_size(&mut backend, &WMArgEnum::Int(0))
                                .unwrap();
                            if visible.len() == 1 {
                                let before = live_rect(&jwm, selected);
                                jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.1))
                                    .unwrap();
                                let horizontal = live_rect(&jwm, selected);
                                jwm.resize_vertical(&mut backend, &WMArgEnum::Float(-0.1))
                                    .unwrap();
                                assert!(
                                    horizontal.w < before.w,
                                    "{} seed {seed} step {step}",
                                    layout.0
                                );
                                assert!(
                                    live_rect(&jwm, selected).h < horizontal.h,
                                    "{} seed {seed} step {step}",
                                    layout.0
                                );
                            }
                        }
                        1 | 3 | 5 => jwm
                            .resize_horizontal(&mut backend, &WMArgEnum::Float(delta))
                            .unwrap(),
                        2 | 4 | 6 => jwm
                            .resize_vertical(&mut backend, &WMArgEnum::Float(delta))
                            .unwrap(),
                        _ => jwm
                            .reset_layout_size(&mut backend, &WMArgEnum::Int(0))
                            .unwrap(),
                    }
                    let context = format!(
                        "{} seed {seed:#x} step {step} op {} delta {delta} selected {selected:?} count {}",
                        layout.0,
                        step % 8,
                        visible.len()
                    );
                    assert_eq!(jwm.get_selected_client_key(), Some(selected), "{context}");
                    let monitor = &jwm.state.monitors[mon];
                    assert_eq!(monitor.tag_set, original.tag_set, "{context}");
                    assert_eq!(monitor.sel_tags, original.sel_tags, "{context}");
                    assert_eq!(monitor.lt, original.lt, "{context}");
                    assert_eq!(monitor.prev_lt, original.prev_lt, "{context}");
                    assert_eq!(
                        monitor.layout.n_master, original.layout.n_master,
                        "{context}"
                    );
                    assert_eq!(monitor.layout.m_fact, original.layout.m_fact, "{context}");
                    assert_eq!(monitor.layout.gap, original.layout.gap, "{context}");
                    for (index, &key) in keys.iter().enumerate() {
                        let client = &jwm.state.clients[key];
                        assert_eq!(client.mon, Some(mon), "{context}");
                        assert_eq!(client.state.tags, tags[index], "{context}");
                        assert_eq!(client.state.client_fact, 1.0, "{context}");
                        assert!(!client.state.is_floating, "{context}");
                    }
                    let geometry: Vec<_> =
                        visible.iter().map(|&key| live_rect(&jwm, key)).collect();
                    for rect in &geometry {
                        assert!(
                            rect.w >= 80 && rect.h >= 60,
                            "{} seed {seed} step {step}: {rect:?}",
                            layout.0
                        );
                    }
                    // Intentional overlap (deck/monocle/vstack) and scrolling
                    // offscreen columns are legal; idempotence is universal.
                    jwm.arrange(&mut backend, Some(mon));
                    assert_eq!(
                        geometry,
                        visible
                            .iter()
                            .map(|&key| live_rect(&jwm, key))
                            .collect::<Vec<_>>(),
                        "{} seed {seed} step {step}",
                        layout.0
                    );
                }
            }
        }
    }

    #[test]
    fn master_resize_runtime_last_tile_tag_round_trip_retires_empty_topology() {
        use crate::core::layout::LayoutEnum;
        for layout in LayoutEnum::all()
            .iter()
            .filter(|layout| **layout != LayoutEnum::FLOAT)
        {
            let (mut jwm, mut backend, mon, keys) = master_resize_scene(layout.clone(), 1);
            let key = keys[0];
            let native = live_rect(&jwm, key);
            jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.2))
                .unwrap();
            jwm.resize_vertical(&mut backend, &WMArgEnum::Float(-0.1))
                .unwrap();
            let resized = live_rect(&jwm, key);
            assert!(resized.w < native.w && resized.h < native.h, "{}", layout.0);
            let scope = jwm.layout_resize_scope(mon).unwrap();
            jwm.move_client_to_tag(&mut backend, key, 2).unwrap();
            assert!(jwm.collect_tileable_clients(mon).is_empty());
            assert!(
                !jwm.state.monitors[mon].layout_resizes.contains_key(&scope),
                "{} kept empty context",
                layout.0
            );
            jwm.move_client_to_tag(&mut backend, key, 1).unwrap();
            assert_eq!(
                live_rect(&jwm, key),
                native,
                "{} restored obsolete geometry",
                layout.0
            );
        }
    }

    #[test]
    fn master_resize_runtime_empty_scope_uses_the_actual_tileable_filter() {
        use crate::core::layout::LayoutEnum;
        for excluded in 0..6 {
            let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 1);
            let key = keys[0];
            jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.2))
                .unwrap();
            let scope = jwm.layout_resize_scope(mon).unwrap();
            let intent = jwm.state.monitors[mon].layout_resizes[&scope].intent;
            match excluded {
                0 => jwm.state.clients[key].state.is_floating = true,
                1 => jwm.state.clients[key].state.is_hidden = true,
                2 => jwm.state.clients[key].state.is_swallowed = true,
                3 => jwm.state.clients[key].state.tags = 2,
                4 => {
                    jwm.state.clients[key].state.tags = 2;
                    jwm.state.clients[key].state.is_sticky = true;
                }
                _ => {
                    jwm.scratchpads.insert("audit-hidden".into(), key);
                    jwm.state.clients[key].state.tags = 0;
                    jwm.state.clients[key].state.is_floating = true;
                }
            }
            assert_eq!(jwm.collect_tileable_clients(mon).is_empty(), excluded != 4);
            jwm.arrange(&mut backend, Some(mon));
            if excluded == 4 {
                assert_eq!(
                    jwm.state.monitors[mon].layout_resizes[&scope].intent,
                    intent
                );
            } else {
                assert!(
                    !jwm.state.monitors[mon].layout_resizes.contains_key(&scope),
                    "filter case {excluded}"
                );
            }
        }
    }

    #[test]
    fn master_resize_runtime_empty_scope_preserves_other_workspaces_and_monitors() {
        use crate::core::layout::LayoutEnum;
        let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 1);
        let key = keys[0];
        jwm.state.clients[key].state.tags = 3;
        jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.2))
            .unwrap();
        let current_scope = jwm.layout_resize_scope(mon).unwrap();
        let selected_tags = jwm.state.monitors[mon].sel_tags;
        jwm.state.monitors[mon].tag_set[selected_tags] = 2;
        jwm.arrange(&mut backend, Some(mon));
        jwm.resize_vertical(&mut backend, &WMArgEnum::Float(-0.15))
            .unwrap();
        let other_scope = jwm.layout_resize_scope(mon).unwrap();
        let other_context = jwm.state.monitors[mon].layout_resizes[&other_scope].clone();
        jwm.state.monitors[mon].tag_set[selected_tags] = 1;
        jwm.arrange(&mut backend, Some(mon));
        jwm.state.monitors[mon].lt = std::rc::Rc::new(LayoutEnum::GRID);
        jwm.arrange(&mut backend, Some(mon));
        jwm.resize_vertical(&mut backend, &WMArgEnum::Float(-0.1))
            .unwrap();
        let other_layout_scope = jwm.layout_resize_scope(mon).unwrap();
        let other_layout_context =
            jwm.state.monitors[mon].layout_resizes[&other_layout_scope].clone();
        jwm.state.monitors[mon].lt = std::rc::Rc::new(LayoutEnum::TILE);
        jwm.arrange(&mut backend, Some(mon));
        let mut other_monitor = jwm.state.monitors[mon].clone();
        other_monitor.num = 1;
        other_monitor.layout_resizes.clear();
        other_monitor.clear_selection_of(key);
        other_monitor.geometry.m_x = 1920;
        other_monitor.geometry.w_x = 1920;
        let other = jwm.state.monitors.insert(other_monitor);
        jwm.state.monitor_order.push(other);
        jwm.state.monitor_clients.insert(other, Vec::new());
        jwm.state.monitor_stack.insert(other, Vec::new());
        let other_key = add_maximize_test_client(
            &mut jwm,
            other,
            WindowId::from_raw(0x7201),
            crate::core::types::Rect::new(1920, 40, 640, 480),
            false,
        );
        jwm.state.clients[other_key].size_hints.hints_valid = true;
        jwm.state.monitors[other].set_selected_client_for_current_tag(Some(other_key));
        jwm.state.sel_mon = Some(other);
        jwm.arrange(&mut backend, Some(other));
        jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.1))
            .unwrap();
        let other_monitor_contexts = jwm.state.monitors[other].layout_resizes.clone();
        assert!(!other_monitor_contexts.is_empty());
        jwm.state.sel_mon = Some(mon);
        jwm.move_client_to_tag(&mut backend, key, 2).unwrap();
        assert!(
            !jwm.state.monitors[mon]
                .layout_resizes
                .contains_key(&current_scope)
        );
        assert_eq!(
            jwm.state.monitors[mon].layout_resizes[&other_scope],
            other_context
        );
        assert_eq!(
            jwm.state.monitors[mon].layout_resizes[&other_layout_scope],
            other_layout_context
        );
        assert_eq!(
            jwm.state.monitors[other].layout_resizes,
            other_monitor_contexts
        );
        jwm.state.monitors[mon].tag_set[selected_tags] = 2;
        jwm.arrange(&mut backend, Some(mon));
        assert_eq!(
            jwm.state.monitors[mon].layout_resizes[&other_scope].intent,
            other_context.intent
        );
    }

    #[test]
    fn master_resize_runtime_last_tile_monitor_round_trip_cannot_revive_old_scope() {
        use crate::core::layout::LayoutEnum;
        let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 1);
        let key = keys[0];
        let native = live_rect(&jwm, key);
        jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.2))
            .unwrap();
        let scope = jwm.layout_resize_scope(mon).unwrap();
        let mut monitor = jwm.state.monitors[mon].clone();
        monitor.num = 1;
        monitor.layout_resizes.clear();
        monitor.clear_selection_of(key);
        monitor.geometry.m_x = 1920;
        monitor.geometry.w_x = 1920;
        let other = jwm.state.monitors.insert(monitor);
        jwm.state.monitor_order.push(other);
        jwm.state.monitor_clients.insert(other, Vec::new());
        jwm.state.monitor_stack.insert(other, Vec::new());
        jwm.sendmon(&mut backend, Some(key), Some(other));
        assert_eq!(jwm.state.clients[key].mon, Some(other));
        assert!(jwm.collect_tileable_clients(mon).is_empty());
        assert!(!jwm.state.monitors[mon].layout_resizes.contains_key(&scope));
        jwm.sendmon(&mut backend, Some(key), Some(mon));
        assert_eq!(jwm.state.clients[key].mon, Some(mon));
        assert_eq!(live_rect(&jwm, key), native);
    }

    #[test]
    fn master_resize_runtime_empty_scope_retires_drag_snapshot_before_cancel_or_release() {
        use crate::backend::api::ResizeEdge;
        use crate::core::layout::LayoutEnum;
        for cancel in [false, true] {
            let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 1);
            let key = keys[0];
            let native = live_rect(&jwm, key);
            jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.2))
                .unwrap();
            let scope = jwm.layout_resize_scope(mon).unwrap();
            let mode = jwm.resize_drag_mode(key, ResizeEdge::Right);
            jwm.start_pointer_drag(&mut backend, key, mode).unwrap();
            let start = jwm.drag_ctl.unwrap().start_root;
            master_resize_send_motion(&mut jwm, &mut backend, start.0 - 80.0, start.1);
            assert!(
                jwm.state.monitors[mon].layout_resizes[&scope]
                    .drag_snapshot
                    .is_some()
            );
            jwm.move_client_to_tag(&mut backend, key, 2).unwrap();
            jwm.move_client_to_tag(&mut backend, key, 1).unwrap();
            if cancel {
                jwm.cancel_pointer_drag(&mut backend);
            } else {
                master_resize_send_release(&mut jwm, &mut backend);
            }
            assert!(jwm.drag_ctl.is_none());
            assert!(!jwm.state.monitors[mon].layout_resizes.contains_key(&scope));
            assert_eq!(live_rect(&jwm, key), native);
            assert!(!jwm.state.clients[key].state.is_floating);
        }
    }

    #[test]
    fn master_resize_runtime_destroy_last_tile_retires_scope_and_float_dispatch_is_unchanged() {
        use crate::core::layout::LayoutEnum;
        let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 1);
        let key = keys[0];
        jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.2))
            .unwrap();
        let scope = jwm.layout_resize_scope(mon).unwrap();
        let window = jwm.state.clients[key].win;
        jwm.handle_event(&mut backend, BackendEvent::WindowDestroyed(window))
            .unwrap();
        assert!(!jwm.state.clients.contains_key(key));
        assert!(!jwm.state.monitors[mon].layout_resizes.contains_key(&scope));
        let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 1);
        jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.2))
            .unwrap();
        let tile_scope = jwm.layout_resize_scope(mon).unwrap();
        let context = jwm.state.monitors[mon].layout_resizes[&tile_scope].clone();
        jwm.state.monitors[mon].lt = std::rc::Rc::new(LayoutEnum::FLOAT);
        let float_scope = jwm.layout_resize_scope(mon).unwrap();
        jwm.state.monitors[mon]
            .layout_resizes
            .insert(float_scope, context);
        jwm.state.clients[keys[0]].state.is_floating = true;
        let before = jwm.state.monitors[mon].layout_resizes.clone();
        jwm.arrange(&mut backend, Some(mon));
        assert_eq!(jwm.state.monitors[mon].layout_resizes, before);
    }

    #[test]
    fn master_resize_runtime_every_layout_singleton_both_axes_and_reset() {
        use crate::core::layout::LayoutEnum;
        for layout in LayoutEnum::all() {
            let (mut jwm, mut backend, mon, keys) = master_resize_scene(layout.clone(), 1);
            let key = keys[0];
            let before = live_rect(&jwm, key);
            jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.1))
                .unwrap();
            let horizontal = live_rect(&jwm, key);
            assert!(horizontal.w < before.w, "{} horizontal resize", layout.0);
            jwm.resize_vertical(&mut backend, &WMArgEnum::Float(-0.1))
                .unwrap();
            let smaller = live_rect(&jwm, key);
            assert!(smaller.h < horizontal.h, "{} vertical resize", layout.0);
            assert!(
                !jwm.state.clients[key].state.is_floating,
                "{} silently floated",
                layout.0
            );
            for _ in 0..10 {
                jwm.arrange(&mut backend, Some(mon));
                assert_eq!(live_rect(&jwm, key), smaller);
            }
            if *layout != LayoutEnum::FLOAT {
                jwm.reset_layout_size(&mut backend, &WMArgEnum::Int(0))
                    .unwrap();
                assert_eq!(live_rect(&jwm, key), before, "{} reset", layout.0);
            }
        }
    }

    #[test]
    fn master_resize_runtime_selected_second_master_and_legacy_factor_reset() {
        use crate::core::layout::LayoutEnum;
        let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 4);
        jwm.state.monitors[mon].set_selected_client_for_current_tag(Some(keys[1]));
        let before = live_rect(&jwm, keys[1]);
        jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(0.1))
            .unwrap();
        assert!(live_rect(&jwm, keys[1]).w > before.w);
        let scope = jwm.layout_resize_scope(mon).unwrap();
        assert_eq!(
            jwm.state.monitors[mon].layout_resizes[&scope]
                .intent
                .unwrap()
                .client,
            keys[1]
        );
        jwm.state.monitors[mon].set_selected_client_for_current_tag(Some(keys[0]));
        jwm.arrange(&mut backend, Some(mon));
        assert_eq!(
            jwm.state.monitors[mon].layout_resizes[&scope]
                .intent
                .unwrap()
                .client,
            keys[1]
        );
        jwm.setmfact(&mut backend, &WMArgEnum::Float(-0.1)).unwrap();
        assert!(!jwm.state.monitors[mon].layout_resizes.contains_key(&scope));
        jwm.resize_vertical(&mut backend, &WMArgEnum::Float(-0.1))
            .unwrap();
        jwm.setcfact(&mut backend, &WMArgEnum::Float(0.2)).unwrap();
        assert!(!jwm.state.monitors[mon].layout_resizes.contains_key(&scope));
    }

    #[test]
    fn master_resize_runtime_vstack_focus_does_not_reset_or_retarget_intent() {
        use crate::core::layout::LayoutEnum;
        let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::VSTACK, 3);
        jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(0.1))
            .unwrap();
        let scope = jwm.layout_resize_scope(mon).unwrap();
        let intent = jwm.state.monitors[mon].layout_resizes[&scope].intent;
        let before = live_rect(&jwm, keys[0]);
        jwm.state.monitors[mon].set_selected_client_for_current_tag(Some(keys[1]));
        jwm.arrange(&mut backend, Some(mon));
        assert_eq!(
            jwm.state.monitors[mon].layout_resizes[&scope].intent,
            intent
        );
        jwm.state.monitors[mon].set_selected_client_for_current_tag(Some(keys[0]));
        jwm.arrange(&mut backend, Some(mon));
        assert_eq!(live_rect(&jwm, keys[0]), before);
    }

    fn master_resize_send_motion(jwm: &mut Jwm, backend: &mut RenderSpyBackend, x: f64, y: f64) {
        jwm.handle_event(
            backend,
            BackendEvent::MotionNotify {
                target: HitTarget::Background { output: None },
                root_x: x,
                root_y: y,
                time: 1,
            },
        )
        .unwrap();
    }
    fn master_resize_send_release(jwm: &mut Jwm, backend: &mut RenderSpyBackend) {
        let (x, y) = jwm.last_mouse_root;
        jwm.handle_event(
            backend,
            BackendEvent::ButtonRelease {
                target: HitTarget::Background { output: None },
                detail: 1,
                root_x: x,
                root_y: y,
                time: 2,
            },
        )
        .unwrap();
    }

    #[test]
    fn master_resize_runtime_mouse_keeps_stable_client_and_skips_backend_geometry() {
        use crate::backend::api::ResizeEdge;
        use crate::core::layout::LayoutEnum;
        let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 4);
        let key = keys[1];
        let original = live_rect(&jwm, key);
        let mode = jwm.resize_drag_mode(key, ResizeEdge::Right);
        assert!(matches!(
            mode,
            crate::jwm::mouse_handler::DragMode::ResizeTiled(_, _)
        ));
        jwm.start_pointer_drag(&mut backend, key, mode).unwrap();
        let start = jwm.drag_ctl.unwrap().start_root;
        jwm.state.monitors[mon].set_selected_client_for_current_tag(Some(keys[0]));
        backend.interaction_geometry = Some((jwm.state.clients[key].win, 123, 456, 17, 19));
        master_resize_send_motion(&mut jwm, &mut backend, start.0 + 100.0, start.1);
        let resized = live_rect(&jwm, key);
        assert!(resized.w > original.w);
        assert_ne!(resized.w, 17);
        assert!(!jwm.state.clients[key].state.is_floating);
        let scope = jwm.layout_resize_scope(mon).unwrap();
        assert_eq!(
            jwm.state.monitors[mon].layout_resizes[&scope]
                .intent
                .unwrap()
                .client,
            key
        );
        master_resize_send_release(&mut jwm, &mut backend);
        assert!(jwm.drag_ctl.is_none());
        assert!(!jwm.state.clients[key].state.is_floating);
        jwm.arrange(&mut backend, Some(mon));
        assert_eq!(live_rect(&jwm, key), resized);
    }

    #[test]
    fn master_resize_runtime_cancel_and_release_after_layout_switch_restore_snapshot() {
        use crate::backend::api::ResizeEdge;
        use crate::core::layout::LayoutEnum;
        for cancel_by_switch in [false, true] {
            let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 3);
            let key = keys[0];
            let original = live_rect(&jwm, key);
            let scope = jwm.layout_resize_scope(mon).unwrap();
            let mode = jwm.resize_drag_mode(key, ResizeEdge::Right);
            jwm.start_pointer_drag(&mut backend, key, mode).unwrap();
            let start = jwm.drag_ctl.unwrap().start_root;
            master_resize_send_motion(&mut jwm, &mut backend, start.0 + 100.0, start.1);
            assert!(
                jwm.state.monitors[mon].layout_resizes[&scope]
                    .intent
                    .is_some()
            );
            if cancel_by_switch {
                jwm.state.monitors[mon].lt = std::rc::Rc::new(LayoutEnum::GRID);
                // No intervening motion: release itself must reject old scope.
                master_resize_send_release(&mut jwm, &mut backend);
                assert!(!jwm.state.monitors[mon].layout_resizes.contains_key(&scope));
                jwm.state.monitors[mon].lt = std::rc::Rc::new(LayoutEnum::TILE);
                jwm.arrange(&mut backend, Some(mon));
            } else {
                jwm.cancel_pointer_drag(&mut backend);
            }
            assert_eq!(live_rect(&jwm, key), original);
            assert!(!jwm.state.clients[key].state.is_floating);
        }
    }

    #[test]
    fn master_resize_runtime_threshold_fullscreen_fixed_and_nonmaster_compatibility() {
        use crate::backend::api::ResizeEdge;
        use crate::core::layout::LayoutEnum;
        use crate::jwm::mouse_handler::DragMode;
        let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 4);
        let key = keys[0];
        let before = live_rect(&jwm, key);
        assert!(matches!(
            jwm.resize_drag_mode(keys[3], ResizeEdge::Right),
            DragMode::Resize(_)
        ));
        let mode = jwm.resize_drag_mode(key, ResizeEdge::Right);
        jwm.start_pointer_drag(&mut backend, key, mode).unwrap();
        master_resize_send_release(&mut jwm, &mut backend);
        assert_eq!(live_rect(&jwm, key), before);
        let scope = jwm.layout_resize_scope(mon).unwrap();
        assert!(
            jwm.state.monitors[mon]
                .layout_resizes
                .get(&scope)
                .is_none_or(|c| c.drag_snapshot.is_none())
        );
        for fixed in [false, true] {
            jwm.state.clients[key].state.is_fullscreen = !fixed;
            jwm.state.clients[key].state.is_fixed = fixed;
            jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.1))
                .unwrap();
            assert_eq!(live_rect(&jwm, key), before);
        }
    }

    #[test]
    fn master_resize_runtime_hint_minimum_is_atomic_and_not_applied_twice() {
        use crate::core::layout::LayoutEnum;
        let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 3);
        jwm.state.monitors[mon].layout.n_master = 1;
        for key in &keys {
            let h = &mut jwm.state.clients[*key].size_hints;
            h.min_w = 300;
            h.min_h = 120;
            h.inc_w = 7;
            h.inc_h = 11;
            h.min_aspect = 1.1;
            h.max_aspect = 2.0;
            h.hints_valid = true;
        }
        jwm.arrange(&mut backend, Some(mon));
        jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(0.4))
            .unwrap();
        let first: Vec<_> = keys.iter().map(|k| live_rect(&jwm, *k)).collect();
        for _ in 0..10 {
            jwm.arrange(&mut backend, Some(mon));
            assert_eq!(
                first,
                keys.iter().map(|k| live_rect(&jwm, *k)).collect::<Vec<_>>()
            );
        }
        for key in keys {
            let r = live_rect(&jwm, key);
            assert!(r.w >= 300 && r.h >= 120);
        }
    }
    #[test]
    fn master_resize_runtime_scrolling_centers_final_focus_and_retains_column_regroup() {
        use crate::core::layout::LayoutEnum;
        let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::SCROLLING, 3);
        jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(0.4))
            .unwrap();
        let area = jwm.monitor_work_area(mon).unwrap();
        let check = |jwm: &Jwm, key: ClientKey| {
            let c = &jwm.state.clients[key];
            assert!(c.geometry.x >= area.x);
            assert!(
                i64::from(c.geometry.x)
                    + i64::from(c.geometry.w)
                    + 2 * i64::from(c.geometry.border_w)
                    <= i64::from(area.x) + i64::from(area.w)
            );
        };
        check(&jwm, keys[0]);
        jwm.state.monitors[mon].set_selected_client_for_current_tag(Some(keys[2]));
        jwm.arrange(&mut backend, Some(mon));
        check(&jwm, keys[2]);
        let scope = jwm.layout_resize_scope(mon).unwrap();
        assert!(
            jwm.state.monitors[mon].layout_resizes[&scope]
                .intent
                .is_some()
        );
        let intent = jwm.state.monitors[mon].layout_resizes[&scope].intent;
        let state = jwm.scrolling_state_for_monitor_mut(mon).unwrap();
        state.columns = vec![vec![keys[0], keys[1]], vec![keys[2]]];
        state.ensure_column_metadata();
        jwm.arrange(&mut backend, Some(mon));
        assert_eq!(
            jwm.state.monitors[mon].layout_resizes[&scope].intent,
            intent
        );
        check(&jwm, keys[2]);
        let stable: Vec<_> = keys.iter().map(|&key| live_rect(&jwm, key)).collect();
        jwm.arrange(&mut backend, Some(mon));
        assert_eq!(
            stable,
            keys.iter()
                .map(|&key| live_rect(&jwm, key))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn master_resize_runtime_workspace_and_output_contexts_are_independent() {
        use crate::core::layout::LayoutEnum;
        let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 1);
        let key = keys[0];
        jwm.state.clients[key].state.tags = 3;
        jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.2))
            .unwrap();
        let first = live_rect(&jwm, key);
        let selected_tags = jwm.state.monitors[mon].sel_tags;
        jwm.state.monitors[mon].tag_set[selected_tags] = 2;
        jwm.arrange(&mut backend, Some(mon));
        jwm.resize_vertical(&mut backend, &WMArgEnum::Float(-0.15))
            .unwrap();
        let second = live_rect(&jwm, key);
        assert_ne!(first, second);
        jwm.state.monitors[mon].tag_set[selected_tags] = 1;
        jwm.arrange(&mut backend, Some(mon));
        assert_eq!(live_rect(&jwm, key), first);
        let original = jwm.state.monitors[mon].geometry.clone();
        {
            let g = &mut jwm.state.monitors[mon].geometry;
            g.m_x = -1600;
            g.w_x = -1600;
            g.m_w = 1600;
            g.w_w = 1600;
        }
        jwm.arrange(&mut backend, Some(mon));
        let moved = live_rect(&jwm, key);
        assert!(moved.x < 0);
        assert!(moved.w < first.w);
        jwm.state.monitors[mon].geometry = original;
        jwm.arrange(&mut backend, Some(mon));
        assert_eq!(live_rect(&jwm, key), first);
    }

    #[test]
    fn master_resize_runtime_migration_before_release_cannot_commit_old_target() {
        use crate::backend::api::ResizeEdge;
        use crate::core::layout::LayoutEnum;
        use crate::core::types::Rect;
        let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 3);
        let key = keys[0];
        let scope = jwm.layout_resize_scope(mon).unwrap();
        let mut other = jwm.state.monitors[mon].clone();
        other.num = 1;
        other.layout_resizes.clear();
        other.sel = None;
        other.geometry.m_x = 1920;
        other.geometry.w_x = 1920;
        let other = jwm.state.monitors.insert(other);
        jwm.state.monitor_order.push(other);
        jwm.state.monitor_clients.insert(other, Vec::new());
        jwm.state.monitor_stack.insert(other, Vec::new());
        let other_key = add_maximize_test_client(
            &mut jwm,
            other,
            WindowId::from_raw(0x71ff),
            Rect::new(1920, 30, 640, 480),
            false,
        );
        jwm.state.clients[other_key].size_hints.hints_valid = true;
        let mode = jwm.resize_drag_mode(key, ResizeEdge::Right);
        jwm.start_pointer_drag(&mut backend, key, mode).unwrap();
        let start = jwm.drag_ctl.unwrap().start_root;
        master_resize_send_motion(&mut jwm, &mut backend, start.0 + 80.0, start.1);
        jwm.state.clients[key].mon = Some(other);
        jwm.state
            .monitor_clients
            .get_mut(mon)
            .unwrap()
            .retain(|k| *k != key);
        jwm.state.monitor_clients.get_mut(other).unwrap().push(key);
        // No intervening motion or arrange: release must validate membership.
        master_resize_send_release(&mut jwm, &mut backend);
        assert!(jwm.drag_ctl.is_none());
        assert!(!jwm.state.clients[key].state.is_floating);
        assert!(!jwm.state.monitors[mon].layout_resizes.contains_key(&scope));
        jwm.arrange(&mut backend, Some(other));
        let new_scope = jwm.layout_resize_scope(other).unwrap();
        assert!(
            !jwm.state.monitors[other]
                .layout_resizes
                .contains_key(&new_scope)
        );
    }

    #[test]
    fn master_resize_runtime_all_pointer_edges_and_zero_delta_guard() {
        use crate::backend::api::ResizeEdge;
        use crate::core::layout::LayoutEnum;
        for (edge, dx, dy, horizontal, vertical) in [
            (ResizeEdge::Left, 80.0, 0.0, true, false),
            (ResizeEdge::Right, -80.0, 0.0, true, false),
            (ResizeEdge::Top, 0.0, 80.0, false, true),
            (ResizeEdge::Bottom, 0.0, -80.0, false, true),
            (ResizeEdge::TopLeft, 80.0, 80.0, true, true),
            (ResizeEdge::TopRight, -80.0, 80.0, true, true),
            (ResizeEdge::BottomLeft, 80.0, -80.0, true, true),
            (ResizeEdge::BottomRight, -80.0, -80.0, true, true),
        ] {
            let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 1);
            let key = keys[0];
            let before = live_rect(&jwm, key);
            jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(0.0))
                .unwrap();
            assert_eq!(live_rect(&jwm, key), before);
            let mode = jwm.resize_drag_mode(key, edge);
            jwm.start_pointer_drag(&mut backend, key, mode).unwrap();
            let start = jwm.drag_ctl.unwrap().start_root;
            master_resize_send_motion(&mut jwm, &mut backend, start.0 + dx, start.1 + dy);
            let after = live_rect(&jwm, key);
            assert_eq!(after.w < before.w, horizontal);
            assert_eq!(after.h < before.h, vertical);
            master_resize_send_release(&mut jwm, &mut backend);
            jwm.arrange(&mut backend, Some(mon));
            assert_eq!(live_rect(&jwm, key), after);
        }
    }
    #[test]
    fn master_resize_runtime_release_uses_latest_endpoint_and_modal_cancels_grab() {
        use crate::backend::api::ResizeEdge;
        use crate::core::layout::LayoutEnum;
        for modal in [false, true] {
            let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 4);
            let key = keys[0];
            let original = live_rect(&jwm, key);
            let mode = jwm.resize_drag_mode(key, ResizeEdge::Right);
            jwm.start_pointer_drag(&mut backend, key, mode).unwrap();
            let start = jwm.drag_ctl.unwrap().start_root;
            master_resize_send_motion(&mut jwm, &mut backend, start.0 + 60.0, start.1);
            if modal {
                jwm.features.screenshot.active = true;
            }
            jwm.handle_event(
                &mut backend,
                BackendEvent::ButtonRelease {
                    target: HitTarget::Background { output: None },
                    detail: 1,
                    root_x: start.0 + 100.0,
                    root_y: start.1,
                    time: 3,
                },
            )
            .unwrap();
            assert!(jwm.drag_ctl.is_none());
            if modal {
                assert_eq!(live_rect(&jwm, key), original);
            } else {
                assert_eq!(live_rect(&jwm, key).w, original.w + 100);
            }
            let scope = jwm.layout_resize_scope(mon).unwrap();
            assert!(
                jwm.state.monitors[mon]
                    .layout_resizes
                    .get(&scope)
                    .is_none_or(|c| c.drag_snapshot.is_none())
            );
        }
    }
    #[test]
    fn master_resize_runtime_context_is_lazy_and_reset_stays_absent() {
        use crate::core::layout::LayoutEnum;
        let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 3);
        let scope = jwm.layout_resize_scope(mon).unwrap();
        for _ in 0..4 {
            jwm.arrange(&mut backend, Some(mon));
            assert!(jwm.state.monitors[mon].layout_resizes.is_empty());
        }
        let native = live_rect(&jwm, keys[0]);
        jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.1))
            .unwrap();
        assert!(live_rect(&jwm, keys[0]).w < native.w);
        let context = &jwm.state.monitors[mon].layout_resizes[&scope];
        assert!(context.intent.is_some());
        assert!(!context.preparing);
        jwm.reset_layout_size(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        for _ in 0..4 {
            jwm.arrange(&mut backend, Some(mon));
            assert!(jwm.state.monitors[mon].layout_resizes.is_empty());
            assert_eq!(live_rect(&jwm, keys[0]), native);
        }
        jwm.resize_vertical(&mut backend, &WMArgEnum::Float(-0.1))
            .unwrap();
        assert!(jwm.state.monitors[mon].layout_resizes.contains_key(&scope));
        let intent = jwm.state.monitors[mon].layout_resizes[&scope].intent;
        jwm.state.monitor_clients.get_mut(mon).unwrap().reverse();
        for _ in 0..4 {
            jwm.arrange(&mut backend, Some(mon));
            assert_eq!(
                jwm.state.monitors[mon].layout_resizes[&scope].intent,
                intent
            );
        }
        jwm.reset_layout_size(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        assert!(jwm.state.monitors[mon].layout_resizes.is_empty());
        jwm.state.monitors[mon].lt = std::rc::Rc::new(LayoutEnum::GRID);
        jwm.arrange(&mut backend, Some(mon));
        assert!(jwm.state.monitors[mon].layout_resizes.is_empty());
    }

    #[test]
    fn master_resize_runtime_two_tiles_to_one_restores_native_singleton_size() {
        use crate::core::layout::LayoutEnum;
        for layout in LayoutEnum::all()
            .iter()
            .filter(|l| **l != LayoutEnum::FLOAT)
        {
            let (mut single, mut single_backend, single_mon, single_keys) =
                master_resize_scene(layout.clone(), 1);
            single.state.monitors[single_mon].layout.n_master = 1;
            single.arrange(&mut single_backend, Some(single_mon));
            let native = live_rect(&single, single_keys[0]);
            for survivor_index in 0..2 {
                for removal in 0..3 {
                    let (mut jwm, mut backend, mon, keys) = master_resize_scene(layout.clone(), 2);
                    jwm.state.monitors[mon].layout.n_master = 1;
                    let survivor = keys[survivor_index];
                    let departing = keys[1 - survivor_index];
                    jwm.state.monitors[mon].set_selected_client_for_current_tag(Some(survivor));
                    jwm.arrange(&mut backend, Some(mon));
                    jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.1))
                        .unwrap();
                    let scope = jwm.layout_resize_scope(mon).unwrap();
                    assert!(jwm.state.monitors[mon].layout_resizes.contains_key(&scope));
                    match removal {
                        0 => jwm.move_client_to_tag(&mut backend, departing, 2).unwrap(),
                        1 => {
                            let win = jwm.state.clients[departing].win;
                            jwm.handle_event(&mut backend, BackendEvent::WindowDestroyed(win))
                                .unwrap();
                        }
                        _ => {
                            jwm.set_client_minimized(&mut backend, departing, true)
                                .unwrap();
                        }
                    }
                    let context =
                        format!("{} survivor={survivor_index} removal={removal}", layout.0);
                    assert_eq!(jwm.collect_tileable_clients(mon).len(), 1, "{context}");
                    assert_eq!(live_rect(&jwm, survivor), native, "{context}");
                    assert!(
                        !jwm.state.monitors[mon].layout_resizes.contains_key(&scope),
                        "{context}"
                    );
                    jwm.arrange(&mut backend, Some(mon));
                    assert_eq!(live_rect(&jwm, survivor), native, "{context}");

                    // Resizing after the transition is an explicit new choice
                    // for the singleton and must still survive arrange.
                    jwm.state.monitors[mon].set_selected_client_for_current_tag(Some(survivor));
                    jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.05))
                        .unwrap();
                    let resized = live_rect(&jwm, survivor);
                    assert!(resized.w < native.w, "{context}");
                    jwm.arrange(&mut backend, Some(mon));
                    assert_eq!(live_rect(&jwm, survivor), resized, "{context}");
                }
            }
        }
    }

    #[test]
    fn master_resize_runtime_membership_retains_anchor_until_anchor_is_destroyed() {
        use crate::core::layout::LayoutEnum;
        use crate::core::types::Rect;
        for layout in LayoutEnum::all()
            .iter()
            .filter(|l| **l != LayoutEnum::FLOAT)
        {
            let (mut jwm, mut backend, mon, keys) = master_resize_scene(layout.clone(), 4);
            let anchor = keys[0];
            jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.1))
                .unwrap();
            jwm.resize_vertical(&mut backend, &WMArgEnum::Float(-0.1))
                .unwrap();
            let scope = jwm.layout_resize_scope(mon).unwrap();
            let intent = jwm.state.monitors[mon].layout_resizes[&scope].intent;
            let added = add_maximize_test_client(
                &mut jwm,
                mon,
                WindowId::from_raw(0x7200),
                Rect::new(50, 50, 640, 480),
                false,
            );
            jwm.state.clients[added].size_hints.hints_valid = true;
            jwm.state.monitors[mon].set_selected_client_for_current_tag(Some(anchor));
            jwm.arrange(&mut backend, Some(mon));
            assert_eq!(
                jwm.state.monitors[mon].layout_resizes[&scope].intent,
                intent
            );
            let removed = jwm.state.clients[keys[2]].win;
            jwm.handle_event(&mut backend, BackendEvent::WindowDestroyed(removed))
                .unwrap();
            assert!(!jwm.state.clients.contains_key(keys[2]));
            assert_eq!(
                jwm.state.monitors[mon].layout_resizes[&scope].intent,
                intent
            );
            jwm.state.monitor_clients.get_mut(mon).unwrap().reverse();
            jwm.arrange(&mut backend, Some(mon));
            assert_eq!(
                jwm.state.monitors[mon].layout_resizes[&scope].intent,
                intent
            );
            let remaining = [anchor, keys[1], keys[3], added];
            let stable: Vec<_> = remaining.iter().map(|&key| live_rect(&jwm, key)).collect();
            for _ in 0..4 {
                jwm.arrange(&mut backend, Some(mon));
                assert_eq!(
                    stable,
                    remaining
                        .iter()
                        .map(|&key| live_rect(&jwm, key))
                        .collect::<Vec<_>>()
                );
            }
            let removed = jwm.state.clients[anchor].win;
            jwm.handle_event(&mut backend, BackendEvent::WindowDestroyed(removed))
                .unwrap();
            assert!(!jwm.state.clients.contains_key(anchor));
            assert!(!jwm.state.monitors[mon].layout_resizes.contains_key(&scope));
        }
    }

    #[test]
    fn master_resize_runtime_membership_change_cancels_provisional_drag() {
        use crate::backend::api::ResizeEdge;
        use crate::core::layout::LayoutEnum;
        for has_prior in [false, true] {
            let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 3);
            let key = keys[0];
            if has_prior {
                jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.1))
                    .unwrap();
            }
            let scope = jwm.layout_resize_scope(mon).unwrap();
            let prior = jwm.state.monitors[mon]
                .layout_resizes
                .get(&scope)
                .and_then(|c| c.intent);
            let mode = jwm.resize_drag_mode(key, ResizeEdge::Right);
            jwm.start_pointer_drag(&mut backend, key, mode).unwrap();
            let start = jwm.drag_ctl.unwrap().start_root;
            master_resize_send_motion(&mut jwm, &mut backend, start.0 - 80.0, start.1);
            assert_ne!(jwm.state.monitors[mon].layout_resizes[&scope].intent, prior);
            jwm.state.monitor_clients.get_mut(mon).unwrap().reverse();
            jwm.arrange(&mut backend, Some(mon));
            master_resize_send_motion(&mut jwm, &mut backend, start.0 - 90.0, start.1);
            assert!(jwm.drag_ctl.is_none());
            assert_eq!(
                jwm.state.monitors[mon]
                    .layout_resizes
                    .get(&scope)
                    .and_then(|c| c.intent),
                prior
            );
            assert!(!jwm.state.clients[key].state.is_floating);
        }
    }

    #[test]
    fn master_resize_runtime_destroyed_drag_owner_preserves_only_live_saved_anchor() {
        use crate::backend::api::ResizeEdge;
        use crate::core::layout::LayoutEnum;
        for destroy_saved in [false, true] {
            for activated in [false, true] {
                for endpoint in 0..3 {
                    let (mut jwm, mut backend, mon, keys) =
                        master_resize_scene(LayoutEnum::TILE, 3);
                    let saved = keys[0];
                    let dragged = keys[1];
                    jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.1))
                        .unwrap();
                    let scope = jwm.layout_resize_scope(mon).unwrap();
                    let original = jwm.state.monitors[mon].layout_resizes[&scope].intent;
                    let mode = jwm.resize_drag_mode(dragged, ResizeEdge::Right);
                    jwm.start_pointer_drag(&mut backend, dragged, mode).unwrap();
                    let start = jwm.drag_ctl.unwrap().start_root;
                    if activated {
                        master_resize_send_motion(&mut jwm, &mut backend, start.0 - 80.0, start.1);
                    }
                    if destroy_saved {
                        let window = jwm.state.clients[saved].win;
                        jwm.handle_event(&mut backend, BackendEvent::WindowDestroyed(window))
                            .unwrap();
                    }
                    let window = jwm.state.clients[dragged].win;
                    jwm.handle_event(&mut backend, BackendEvent::WindowDestroyed(window))
                        .unwrap();
                    match endpoint {
                        0 => master_resize_send_motion(
                            &mut jwm,
                            &mut backend,
                            start.0 - 90.0,
                            start.1,
                        ),
                        1 => jwm.cancel_pointer_drag(&mut backend),
                        _ => master_resize_send_release(&mut jwm, &mut backend),
                    }
                    assert!(jwm.drag_ctl.is_none());
                    assert!(!jwm.state.clients.contains_key(dragged));
                    let retained = jwm.state.monitors[mon]
                        .layout_resizes
                        .get(&scope)
                        .and_then(|c| c.intent);
                    assert_eq!(retained, if destroy_saved { None } else { original });
                    assert!(
                        jwm.state.monitors[mon]
                            .layout_resizes
                            .get(&scope)
                            .is_none_or(|c| c.drag_snapshot.is_none())
                    );
                }
            }
        }
    }

    #[test]
    fn master_resize_runtime_dead_drag_finish_validates_inactive_scope_anchor() {
        use crate::backend::api::ResizeEdge;
        use crate::core::layout::LayoutEnum;
        for stale in 0..4 {
            for release in [false, true] {
                let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 3);
                jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.1))
                    .unwrap();
                let scope = jwm.layout_resize_scope(mon).unwrap();
                let original = jwm.state.monitors[mon].layout_resizes[&scope].intent;
                let mode = jwm.resize_drag_mode(keys[1], ResizeEdge::Right);
                jwm.start_pointer_drag(&mut backend, keys[1], mode).unwrap();
                jwm.state.monitors[mon].lt = std::rc::Rc::new(LayoutEnum::GRID);
                match stale {
                    1 => {
                        let window = jwm.state.clients[keys[0]].win;
                        jwm.handle_event(&mut backend, BackendEvent::WindowDestroyed(window))
                            .unwrap();
                    }
                    2 => jwm.state.clients[keys[0]].state.tags = 2,
                    3 => jwm.state.clients[keys[0]].mon = None,
                    _ => {}
                }
                let window = jwm.state.clients[keys[1]].win;
                jwm.handle_event(&mut backend, BackendEvent::WindowDestroyed(window))
                    .unwrap();
                if release {
                    master_resize_send_release(&mut jwm, &mut backend);
                } else {
                    jwm.cancel_pointer_drag(&mut backend);
                }
                assert!(jwm.drag_ctl.is_none());
                let retained = jwm.state.monitors[mon]
                    .layout_resizes
                    .get(&scope)
                    .and_then(|c| c.intent);
                assert_eq!(retained, if stale == 0 { original } else { None });
            }
        }
    }

    #[test]
    fn master_resize_runtime_first_drag_cancel_and_threshold_release_restore_absence() {
        use crate::backend::api::ResizeEdge;
        use crate::core::layout::LayoutEnum;
        for cancel in [false, true] {
            let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 1);
            let native = live_rect(&jwm, keys[0]);
            let scope = jwm.layout_resize_scope(mon).unwrap();
            let mode = jwm.resize_drag_mode(keys[0], ResizeEdge::Right);
            jwm.start_pointer_drag(&mut backend, keys[0], mode).unwrap();
            let context = &jwm.state.monitors[mon].layout_resizes[&scope];
            assert_eq!(context.drag_snapshot, Some(None));
            assert!(!context.frames.is_empty());
            assert!(!context.preparing);
            if cancel {
                let start = jwm.drag_ctl.unwrap().start_root;
                master_resize_send_motion(&mut jwm, &mut backend, start.0 - 100.0, start.1);
                assert!(live_rect(&jwm, keys[0]).w < native.w);
                jwm.cancel_pointer_drag(&mut backend);
            } else {
                master_resize_send_release(&mut jwm, &mut backend);
            }
            for _ in 0..4 {
                jwm.arrange(&mut backend, Some(mon));
                assert!(jwm.state.monitors[mon].layout_resizes.is_empty());
                assert_eq!(live_rect(&jwm, keys[0]), native);
            }
        }
        let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 1);
        jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.2))
            .unwrap();
        let scope = jwm.layout_resize_scope(mon).unwrap();
        let before = live_rect(&jwm, keys[0]);
        let saved = jwm.state.monitors[mon].layout_resizes.clone();
        let mode = jwm.resize_drag_mode(keys[0], ResizeEdge::Right);
        jwm.start_pointer_drag(&mut backend, keys[0], mode).unwrap();
        let start = jwm.drag_ctl.unwrap().start_root;
        master_resize_send_motion(&mut jwm, &mut backend, start.0 - 100.0, start.1);
        assert!(live_rect(&jwm, keys[0]).w < before.w);
        jwm.cancel_pointer_drag(&mut backend);
        assert_eq!(jwm.state.monitors[mon].layout_resizes, saved);
        assert_eq!(live_rect(&jwm, keys[0]), before);
        assert!(
            jwm.state.monitors[mon].layout_resizes[&scope]
                .intent
                .is_some()
        );
    }
    // Compare outer frames, including borders. Intentional native overlaps
    // (deck, monocle, fullscreen, vstack) are not new layout collisions.
    fn master_resize_outer_overlap(
        jwm: &Jwm,
        keys: &[ClientKey],
        rects: &[crate::core::types::Rect],
        i: usize,
        j: usize,
    ) -> bool {
        let a = rects[i];
        let b = rects[j];
        let ab = i64::from(jwm.state.clients[keys[i]].geometry.border_w.max(0)) * 2;
        let bb = i64::from(jwm.state.clients[keys[j]].geometry.border_w.max(0)) * 2;
        i64::from(a.x) < i64::from(b.x) + i64::from(b.w) + bb
            && i64::from(b.x) < i64::from(a.x) + i64::from(a.w) + ab
            && i64::from(a.y) < i64::from(b.y) + i64::from(b.h) + bb
            && i64::from(b.y) < i64::from(a.y) + i64::from(a.h) + ab
    }

    fn master_resize_assert_no_new_overlaps(
        jwm: &Jwm,
        keys: &[ClientKey],
        before: &[crate::core::types::Rect],
    ) {
        let after: Vec<_> = keys.iter().map(|&key| live_rect(jwm, key)).collect();
        for i in 0..keys.len() {
            for j in i + 1..keys.len() {
                if !master_resize_outer_overlap(jwm, keys, before, i, j) {
                    assert!(
                        !master_resize_outer_overlap(jwm, keys, &after, i, j),
                        "new overlap between {i} and {j}: {after:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn master_resize_runtime_every_focused_tile_changes_both_axes_without_new_overlap() {
        use crate::core::layout::LayoutEnum;
        for layout in LayoutEnum::all()
            .iter()
            .filter(|l| **l != LayoutEnum::FLOAT)
        {
            for n_master in [0, 1, 2] {
                for selected in 0..4 {
                    for horizontal in [false, true] {
                        let (mut jwm, mut backend, mon, clients) =
                            master_resize_scene(layout.clone(), 4);
                        let key = clients[selected];
                        jwm.state.monitors[mon].layout.n_master = n_master;
                        jwm.state.monitors[mon].set_selected_client_for_current_tag(Some(key));
                        jwm.arrange(&mut backend, Some(mon));
                        let native: Vec<_> = clients.iter().map(|&k| live_rect(&jwm, k)).collect();
                        let scope = jwm.layout_resize_scope(mon).unwrap();
                        // Shrink first, so the growth assertion is away from a
                        // native full-axis limit. A returned plan alone is not success.
                        for delta in [-0.025, 0.025] {
                            let before = live_rect(&jwm, key);
                            if horizontal {
                                jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(delta))
                                    .unwrap();
                            } else {
                                jwm.resize_vertical(&mut backend, &WMArgEnum::Float(delta))
                                    .unwrap();
                            }
                            let after = live_rect(&jwm, key);
                            let (old, new) = if horizontal {
                                (before.w, after.w)
                            } else {
                                (before.h, after.h)
                            };
                            assert!(
                                if delta < 0.0 { new < old } else { new > old },
                                "{} masters {n_master} selected {selected} horizontal {horizontal} delta {delta}: {before:?} -> {after:?}",
                                layout.0
                            );
                            assert_eq!(
                                jwm.state.monitors[mon].layout_resizes[&scope]
                                    .intent
                                    .unwrap()
                                    .client,
                                key
                            );
                            assert_eq!(jwm.get_selected_client_key(), Some(key));
                            assert!(
                                clients
                                    .iter()
                                    .all(|&k| !jwm.state.clients[k].state.is_floating)
                            );
                            master_resize_assert_no_new_overlaps(&jwm, &clients, &native);
                            let stable: Vec<_> =
                                clients.iter().map(|&k| live_rect(&jwm, k)).collect();
                            jwm.arrange(&mut backend, Some(mon));
                            assert_eq!(
                                stable,
                                clients
                                    .iter()
                                    .map(|&k| live_rect(&jwm, k))
                                    .collect::<Vec<_>>()
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn master_resize_runtime_focused_stack_hints_limit_both_axes_atomically() {
        use crate::core::layout::LayoutEnum;
        for horizontal in [false, true] {
            let (mut jwm, mut backend, mon, clients) = master_resize_scene(LayoutEnum::TILE, 3);
            let key = clients[2];
            jwm.state.monitors[mon].layout.n_master = 1;
            jwm.state.monitors[mon].set_selected_client_for_current_tag(Some(key));
            for &client in &clients {
                let hints = &mut jwm.state.clients[client].size_hints;
                hints.min_w = 300;
                hints.min_h = 120;
                hints.inc_w = 7;
                hints.inc_h = 11;
                hints.min_aspect = 1.1;
                hints.max_aspect = 2.0;
                hints.hints_valid = true;
            }
            jwm.arrange(&mut backend, Some(mon));
            let native: Vec<_> = clients.iter().map(|&k| live_rect(&jwm, k)).collect();
            for delta in [-0.4, 0.4] {
                if horizontal {
                    jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(delta))
                        .unwrap();
                } else {
                    jwm.resize_vertical(&mut backend, &WMArgEnum::Float(delta))
                        .unwrap();
                }
                let scope = jwm.layout_resize_scope(mon).unwrap();
                assert_eq!(
                    jwm.state.monitors[mon].layout_resizes[&scope]
                        .intent
                        .unwrap()
                        .client,
                    key
                );
                let stable: Vec<_> = clients.iter().map(|&k| live_rect(&jwm, k)).collect();
                for rect in &stable {
                    assert!(rect.w >= 300 && rect.h >= 120);
                }
                master_resize_assert_no_new_overlaps(&jwm, &clients, &native);
                for _ in 0..3 {
                    jwm.arrange(&mut backend, Some(mon));
                    assert_eq!(
                        stable,
                        clients
                            .iter()
                            .map(|&k| live_rect(&jwm, k))
                            .collect::<Vec<_>>()
                    );
                }
            }
        }
    }

    #[test]
    fn master_resize_alt_h_l_adjust_tile_split_independently_of_focus() {
        use crate::backend::common_define::keys;
        use crate::core::layout::LayoutEnum;

        let (mut jwm, mut backend, mon, clients) = master_resize_scene(LayoutEnum::TILE, 5);
        jwm.key_bindings = crate::config::Config::default().get_keys();
        let floating = clients[4];
        jwm.state.clients[floating].state.is_floating = true;
        jwm.arrange(&mut backend, Some(mon));

        for &selected in &clients {
            jwm.state.monitors[mon].set_selected_client_for_current_tag(Some(selected));
            for (keysym, delta) in [(keys::KEY_h, -0.025), (keys::KEY_l, 0.025)] {
                let before: Vec<_> = clients.iter().map(|&k| live_rect(&jwm, k)).collect();
                let mfact = jwm.state.monitors[mon].layout.m_fact;
                jwm.handle_event(
                    &mut backend,
                    BackendEvent::WmKeyboardShortcut {
                        keysym,
                        mods: Mods::ALT,
                    },
                )
                .unwrap();

                let monitor = &jwm.state.monitors[mon];
                assert_eq!(monitor.layout.m_fact, mfact + delta);
                assert!(monitor.layout_resizes.is_empty());
                assert_eq!(jwm.get_selected_client_key(), Some(selected));
                assert_eq!(live_rect(&jwm, floating), before[4]);
                for (i, &key) in clients[..4].iter().enumerate() {
                    let after = live_rect(&jwm, key);
                    let master = i < monitor.layout.n_master as usize;
                    let grows = master == (delta > 0.0);
                    assert!(if grows {
                        after.w > before[i].w
                    } else {
                        after.w < before[i].w
                    });
                    assert_eq!((after.y, after.h), (before[i].y, before[i].h));
                }
            }
        }
    }

    #[test]
    fn master_resize_arrow_width_works_from_master_and_stack_focus() {
        use crate::backend::common_define::keys;
        use crate::core::layout::LayoutEnum;
        for layout in [
            LayoutEnum::TILE,
            LayoutEnum::FIBONACCI,
            LayoutEnum::CENTERED_MASTER,
            LayoutEnum::BSTACK,
            LayoutEnum::DECK,
            LayoutEnum::THREE_COL,
        ] {
            for selected in 0..4 {
                for (sym, delta) in [(keys::KEY_Left, -0.025), (keys::KEY_Right, 0.025)] {
                    let (mut jwm, mut backend, mon, clients) =
                        master_resize_scene(layout.clone(), 4);
                    jwm.key_bindings = crate::config::Config::default().get_keys();
                    let target = clients[selected];
                    // Start away from native full-width bounds (notably bstack).
                    jwm.state.monitors[mon].set_selected_client_for_current_tag(Some(target));
                    jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.1))
                        .unwrap();
                    let baseline = jwm.state.monitors[mon].layout_resizes.clone();
                    let before = live_rect(&jwm, target);
                    jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(delta))
                        .unwrap();
                    let expected: Vec<_> = clients.iter().map(|&k| live_rect(&jwm, k)).collect();
                    assert_ne!(
                        expected[selected].w, before.w,
                        "{} must resize target",
                        layout.0
                    );
                    jwm.state.monitors[mon].layout_resizes = baseline;
                    jwm.arrange(&mut backend, Some(mon));
                    jwm.state.monitors[mon]
                        .set_selected_client_for_current_tag(Some(clients[selected]));
                    jwm.handle_event(
                        &mut backend,
                        BackendEvent::WmKeyboardShortcut {
                            keysym: sym,
                            mods: Mods::ALT | Mods::CONTROL,
                        },
                    )
                    .unwrap();
                    assert_eq!(
                        clients
                            .iter()
                            .map(|&k| live_rect(&jwm, k))
                            .collect::<Vec<_>>(),
                        expected,
                        "{} selected index {selected}",
                        layout.0
                    );
                    assert_eq!(jwm.get_selected_client_key(), Some(clients[selected]));
                    assert!(
                        clients
                            .iter()
                            .all(|&k| !jwm.state.clients[k].state.is_floating)
                    );
                }
            }
        }
    }

    #[test]
    fn master_resize_arrow_width_preserves_singleton_equal_rank_and_floating_behavior() {
        use crate::backend::common_define::keys;
        use crate::core::layout::LayoutEnum;
        for layout in LayoutEnum::all() {
            for count in [1, 4] {
                for floating in [false, true] {
                    let (mut jwm, mut backend, mon, clients) =
                        master_resize_scene(layout.clone(), count);
                    let key = *clients.last().unwrap();
                    jwm.state.clients[key].state.is_floating = floating;
                    jwm.state.monitors[mon].set_selected_client_for_current_tag(Some(key));
                    jwm.arrange(&mut backend, Some(mon));
                    jwm.key_bindings = crate::config::Config::default().get_keys();
                    let before = live_rect(&jwm, key);
                    jwm.handle_event(
                        &mut backend,
                        BackendEvent::WmKeyboardShortcut {
                            keysym: keys::KEY_Left,
                            mods: Mods::ALT | Mods::CONTROL,
                        },
                    )
                    .unwrap();
                    assert!(
                        live_rect(&jwm, key).w < before.w,
                        "{} count {count} floating {floating}",
                        layout.0
                    );
                    assert_eq!(jwm.get_selected_client_key(), Some(key));
                    assert_eq!(jwm.state.clients[key].state.is_floating, floating);
                    if !floating && *layout != LayoutEnum::FLOAT {
                        let scope = jwm.layout_resize_scope(mon).unwrap();
                        assert_eq!(
                            jwm.state.monitors[mon].layout_resizes[&scope]
                                .intent
                                .unwrap()
                                .client,
                            key
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn master_resize_stack_keyboard_axes_preserve_mouse_admission() {
        use crate::backend::api::ResizeEdge;
        use crate::backend::common_define::keys;
        use crate::core::layout::LayoutEnum;
        use crate::jwm::mouse_handler::DragMode;
        let (mut jwm, mut backend, mon, clients) = master_resize_scene(LayoutEnum::TILE, 4);
        let key = clients[3];
        jwm.key_bindings = crate::config::Config::default().get_keys();
        jwm.state.monitors[mon].set_selected_client_for_current_tag(Some(key));
        let before = live_rect(&jwm, key);
        jwm.resize_vertical(&mut backend, &WMArgEnum::Float(-0.025))
            .unwrap();
        let smaller = live_rect(&jwm, key);
        assert!(smaller.h < before.h);
        for (sym, grows) in [(keys::KEY_h, true), (keys::KEY_l, false)] {
            let previous = live_rect(&jwm, key);
            jwm.handle_event(
                &mut backend,
                BackendEvent::WmKeyboardShortcut {
                    keysym: sym,
                    mods: Mods::ALT | Mods::SHIFT,
                },
            )
            .unwrap();
            assert_eq!(live_rect(&jwm, key).h > previous.h, grows);
        }
        let scope = jwm.layout_resize_scope(mon).unwrap();
        assert_eq!(
            jwm.state.monitors[mon].layout_resizes[&scope]
                .intent
                .unwrap()
                .client,
            key
        );
        assert_eq!(jwm.get_selected_client_key(), Some(key));
        assert!(!jwm.is_layout_resize_target(key));
        assert!(matches!(
            jwm.resize_drag_mode(key, ResizeEdge::Right),
            DragMode::Resize(_)
        ));
        assert!(matches!(
            jwm.resize_drag_mode(clients[0], ResizeEdge::Right),
            DragMode::ResizeTiled(_, _)
        ));
    }

    #[test]
    fn master_resize_keyboard_is_visible_and_monitor_local() {
        use crate::backend::common_define::keys;
        use crate::core::layout::LayoutEnum;
        use crate::core::types::Rect;
        let (mut jwm, mut backend, mon, clients) = master_resize_scene(LayoutEnum::TILE, 6);
        jwm.key_bindings = crate::config::Config::default().get_keys();
        jwm.state.clients[clients[0]].state.tags = 2;
        jwm.state.clients[clients[1]].state.is_fullscreen = true;
        jwm.state.clients[clients[1]].state.is_floating = true;
        let mut other_monitor = jwm.state.monitors[mon].clone();
        other_monitor.num = 1;
        other_monitor.layout_resizes.clear();
        other_monitor.geometry.m_x = 1920;
        other_monitor.geometry.w_x = 1920;
        let other = jwm.state.monitors.insert(other_monitor);
        jwm.state.monitor_order.push(other);
        jwm.state.monitor_clients.insert(other, Vec::new());
        jwm.state.monitor_stack.insert(other, Vec::new());
        let other_key = add_maximize_test_client(
            &mut jwm,
            other,
            WindowId::from_raw(0x7301),
            Rect::new(1920, 40, 640, 480),
            false,
        );
        jwm.state.clients[other_key].size_hints.hints_valid = true;
        jwm.state.monitors[other].set_selected_client_for_current_tag(Some(other_key));
        jwm.arrange(&mut backend, Some(other));
        jwm.state.sel_mon = Some(mon);
        jwm.state.monitors[mon].set_selected_client_for_current_tag(Some(clients[5]));
        jwm.arrange(&mut backend, Some(mon));
        let untouched = [clients[0], clients[1], other_key].map(|k| live_rect(&jwm, k));
        let other_context = jwm.state.monitors[other].layout_resizes.clone();
        jwm.handle_event(
            &mut backend,
            BackendEvent::WmKeyboardShortcut {
                keysym: keys::KEY_Left,
                mods: Mods::ALT | Mods::CONTROL,
            },
        )
        .unwrap();
        let scope = jwm.layout_resize_scope(mon).unwrap();
        assert_eq!(
            jwm.state.monitors[mon].layout_resizes[&scope]
                .intent
                .unwrap()
                .client,
            clients[5]
        );
        assert_eq!(
            [clients[0], clients[1], other_key].map(|k| live_rect(&jwm, k)),
            untouched
        );
        assert_eq!(jwm.state.monitors[other].layout_resizes, other_context);
        assert_eq!(jwm.get_selected_client_key(), Some(clients[5]));
        assert_eq!(jwm.state.sel_mon, Some(mon));
        // Invalid or ineligible selections must not silently resize some other window.
        for selected in [Some(clients[0]), Some(clients[1]), Some(other_key), None] {
            jwm.state.monitors[mon].set_selected_client_for_current_tag(selected);
            let contexts = jwm.state.monitors[mon].layout_resizes.clone();
            for (keysym, mods) in [
                (keys::KEY_Left, Mods::ALT | Mods::CONTROL),
                (keys::KEY_h, Mods::ALT | Mods::SHIFT),
            ] {
                jwm.handle_event(
                    &mut backend,
                    BackendEvent::WmKeyboardShortcut { keysym, mods },
                )
                .unwrap();
            }
            assert_eq!(jwm.state.monitors[mon].layout_resizes, contexts);
            assert_eq!(jwm.state.monitors[other].layout_resizes, other_context);
            assert_eq!(live_rect(&jwm, other_key), untouched[2]);
        }
    }

    #[test]
    fn master_resize_keyboard_floating_selection_changes_both_axes() {
        use crate::core::layout::LayoutEnum;
        let (mut jwm, mut backend, mon, clients) = master_resize_scene(LayoutEnum::TILE, 4);
        let key = clients[3];
        jwm.state.clients[key].state.is_floating = true;
        jwm.state.monitors[mon].set_selected_client_for_current_tag(Some(key));
        let before = live_rect(&jwm, key);
        jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.025))
            .unwrap();
        let horizontal = live_rect(&jwm, key);
        jwm.resize_vertical(&mut backend, &WMArgEnum::Float(-0.025))
            .unwrap();
        let after = live_rect(&jwm, key);
        assert!(horizontal.w < before.w && after.h < horizontal.h);
        assert!(jwm.state.clients[key].state.is_floating);
        assert_eq!(jwm.get_selected_client_key(), Some(key));
        assert!(jwm.state.monitors[mon].layout_resizes.is_empty());
    }

    #[test]
    fn master_resize_both_axes_reject_ineligible_selections() {
        use crate::core::layout::LayoutEnum;
        for horizontal in [false, true] {
            for state in 0..7 {
                let (mut jwm, mut backend, mon, clients) = master_resize_scene(LayoutEnum::TILE, 4);
                let selected = clients[3];
                jwm.state.monitors[mon].set_selected_client_for_current_tag(Some(selected));
                let c = &mut jwm.state.clients[selected];
                match state {
                    0 => c.state.is_fixed = true,
                    1 => c.state.is_pip = true,
                    2 => c.state.is_fullscreen = true,
                    3 => c.state.is_hidden = true,
                    4 => c.state.is_swallowed = true,
                    5 => {
                        c.state.is_floating = true;
                        c.state.is_maximized_horz = true;
                    }
                    _ => c.state.tags = 2,
                }
                let before: Vec<_> = clients.iter().map(|&k| live_rect(&jwm, k)).collect();
                if horizontal {
                    jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.025))
                        .unwrap();
                } else {
                    jwm.resize_vertical(&mut backend, &WMArgEnum::Float(-0.025))
                        .unwrap();
                }
                assert!(jwm.state.monitors[mon].layout_resizes.is_empty());
                assert_eq!(
                    clients
                        .iter()
                        .map(|&k| live_rect(&jwm, k))
                        .collect::<Vec<_>>(),
                    before,
                    "state {state} horizontal {horizontal}"
                );
            }
        }
    }

    #[test]
    fn master_resize_stack_target_does_not_depend_on_master_eligibility() {
        use crate::core::layout::LayoutEnum;
        for n_master in [0, 1, 2] {
            for horizontal in [false, true] {
                let (mut jwm, mut backend, mon, clients) = master_resize_scene(LayoutEnum::TILE, 4);
                jwm.state.monitors[mon].layout.n_master = n_master;
                jwm.state.monitors[mon].set_selected_client_for_current_tag(Some(clients[3]));
                for &key in &clients[..2] {
                    jwm.state.clients[key].state.is_fixed = true;
                }
                jwm.arrange(&mut backend, Some(mon));
                let before = live_rect(&jwm, clients[3]);
                if horizontal {
                    jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.025))
                        .unwrap();
                    assert!(live_rect(&jwm, clients[3]).w < before.w);
                } else {
                    jwm.resize_vertical(&mut backend, &WMArgEnum::Float(-0.025))
                        .unwrap();
                    assert!(live_rect(&jwm, clients[3]).h < before.h);
                }
                let scope = jwm.layout_resize_scope(mon).unwrap();
                assert_eq!(
                    jwm.state.monitors[mon].layout_resizes[&scope]
                        .intent
                        .unwrap()
                        .client,
                    clients[3]
                );
            }
        }
    }

    #[test]
    fn master_resize_physical_shortcuts_preserve_focus_and_factors() {
        use crate::backend::common_define::keys;
        use crate::core::layout::LayoutEnum;
        for count in [1, 4] {
            for (sym, mods, horizontal, increase) in [
                (keys::KEY_h, Mods::ALT | Mods::SHIFT, false, true),
                (keys::KEY_l, Mods::ALT | Mods::SHIFT, false, false),
                (keys::KEY_Left, Mods::ALT | Mods::CONTROL, true, false),
                (keys::KEY_Right, Mods::ALT | Mods::CONTROL, true, true),
                (keys::KEY_Up, Mods::ALT | Mods::CONTROL, false, false),
                (keys::KEY_Down, Mods::ALT | Mods::CONTROL, false, true),
            ] {
                let (mut jwm, mut backend, mon, clients) =
                    master_resize_scene(LayoutEnum::TILE, count);
                let key = *clients.last().unwrap();
                jwm.state.monitors[mon].set_selected_client_for_current_tag(Some(key));
                jwm.key_bindings = crate::config::Config::default().get_keys();
                // Leave room to grow on both axes, including a singleton.
                jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.2))
                    .unwrap();
                jwm.resize_vertical(&mut backend, &WMArgEnum::Float(-0.2))
                    .unwrap();
                let before = live_rect(&jwm, key);
                let factor = jwm.state.clients[key].state.client_fact;
                let mfact = jwm.state.monitors[mon].layout.m_fact;
                jwm.handle_event(
                    &mut backend,
                    BackendEvent::WmKeyboardShortcut { keysym: sym, mods },
                )
                .unwrap();
                let after = live_rect(&jwm, key);
                let (old, new) = if horizontal {
                    assert_eq!(after.h, before.h);
                    (before.w, after.w)
                } else {
                    assert_eq!(after.w, before.w);
                    (before.h, after.h)
                };
                assert!(if increase { new > old } else { new < old });
                assert_eq!(jwm.get_selected_client_key(), Some(key));
                assert_eq!(jwm.state.clients[key].state.client_fact, factor);
                assert_eq!(jwm.state.monitors[mon].layout.m_fact, mfact);
                assert!(!jwm.state.clients[key].state.is_floating);
                for _ in 0..4 {
                    jwm.arrange(&mut backend, Some(mon));
                    assert_eq!(live_rect(&jwm, key), after);
                }
            }
        }
        let (mut jwm, mut backend, mon, clients) = master_resize_scene(LayoutEnum::TILE, 3);
        jwm.key_bindings = crate::config::Config::default().get_keys();
        for (sym, target) in [(keys::KEY_j, clients[1]), (keys::KEY_k, clients[0])] {
            jwm.handle_event(
                &mut backend,
                BackendEvent::WmKeyboardShortcut {
                    keysym: sym,
                    mods: Mods::ALT,
                },
            )
            .unwrap();
            assert_eq!(jwm.get_selected_client_key(), Some(target));
            assert!(jwm.state.monitors[mon].layout_resizes.is_empty());
        }
    }

    #[test]
    fn scrolling_column_shortcuts_ignore_cached_columns_after_layout_exit() {
        use crate::backend::common_define::keys;
        use crate::core::layout::LayoutEnum;
        let (mut jwm, mut backend, mon, clients) = master_resize_scene(LayoutEnum::SCROLLING, 3);
        jwm.key_bindings = crate::config::Config::default().get_keys();
        jwm.resize_vertical(&mut backend, &WMArgEnum::Float(-0.1))
            .unwrap();
        let scope = jwm.layout_resize_scope(mon).unwrap();
        let intent = jwm.state.monitors[mon].layout_resizes[&scope].intent;
        for (sym, expected) in [(keys::KEY_Right, clients[1]), (keys::KEY_Left, clients[0])] {
            jwm.handle_event(
                &mut backend,
                BackendEvent::WmKeyboardShortcut {
                    keysym: sym,
                    mods: Mods::ALT,
                },
            )
            .unwrap();
            assert_eq!(jwm.get_selected_client_key(), Some(expected));
            assert_eq!(
                jwm.state.monitors[mon].layout_resizes[&scope].intent,
                intent
            );
        }
        jwm.state.monitors[mon].lt = std::rc::Rc::new(LayoutEnum::TILE);
        jwm.arrange(&mut backend, Some(mon));
        assert!(
            jwm.scrolling_state_for_monitor(mon).is_some(),
            "must retain stale columns for this regression"
        );
        let monitor = jwm.state.monitors[mon].clone();
        let scrolling_snapshot = |jwm: &Jwm| {
            let state = jwm.scrolling_state_for_monitor(mon).unwrap();
            (
                state.columns.clone(),
                state.column_width_factors.clone(),
                state.focused_clients.clone(),
                state.focused_column,
                state.attach_new_windows_to_focused_column,
                state.viewport_x,
            )
        };
        let scrolling = scrolling_snapshot(&jwm);
        let geometry: Vec<_> = clients.iter().map(|k| live_rect(&jwm, *k)).collect();
        let factors: Vec<_> = clients
            .iter()
            .map(|k| jwm.state.clients[*k].state.client_fact)
            .collect();
        for sym in [keys::KEY_Right, keys::KEY_Left] {
            jwm.handle_event(
                &mut backend,
                BackendEvent::WmKeyboardShortcut {
                    keysym: sym,
                    mods: Mods::ALT,
                },
            )
            .unwrap();
            assert_eq!(jwm.state.monitors[mon], monitor);
            assert_eq!(scrolling_snapshot(&jwm), scrolling);
            assert_eq!(
                clients
                    .iter()
                    .map(|k| live_rect(&jwm, *k))
                    .collect::<Vec<_>>(),
                geometry
            );
            assert_eq!(
                clients
                    .iter()
                    .map(|k| jwm.state.clients[*k].state.client_fact)
                    .collect::<Vec<_>>(),
                factors
            );
        }
    }
    #[test]
    fn cancelling_a_removed_drag_owner_never_reinserts_its_client_key() {
        use crate::core::layout::LayoutEnum;
        use crate::jwm::mouse_handler::DragMode;
        for tiled in [false, true] {
            let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 2);
            let key = keys[0];
            let mode = if tiled {
                jwm.resize_drag_mode(key, crate::backend::api::ResizeEdge::Right)
            } else {
                DragMode::MoveFloat
            };
            jwm.start_pointer_drag(&mut backend, key, mode).unwrap();
            jwm.drag_ctl.as_mut().unwrap().activated = true;
            jwm.state.clients.remove(key);
            jwm.state
                .monitor_clients
                .get_mut(mon)
                .unwrap()
                .retain(|&k| k != key);
            jwm.state
                .monitor_stack
                .get_mut(mon)
                .unwrap()
                .retain(|&k| k != key);
            let order = jwm.state.monitor_clients[mon].clone();
            jwm.cancel_pointer_drag(&mut backend);
            assert!(jwm.drag_ctl.is_none());
            assert_eq!(jwm.state.monitor_clients[mon], order);
            assert!(!jwm.state.clients.contains_key(key));
            assert!(jwm.state.monitors[mon].layout_resizes.is_empty());
            assert_eq!(backend.track_releases, 1);
            let previews = backend.snap_previews.clone();
            jwm.cancel_pointer_drag(&mut backend);
            assert_eq!(backend.track_releases, 1);
            assert_eq!(backend.snap_previews, previews);
            jwm.start_pointer_drag(&mut backend, keys[1], DragMode::MoveFloat)
                .unwrap();
            assert_eq!(jwm.drag_ctl.unwrap().client, keys[1]);
            jwm.cancel_pointer_drag(&mut backend);
        }
    }

    #[test]
    fn pointer_drag_reentry_preserves_original_owner_and_cancel_snapshot() {
        use crate::backend::api::ResizeEdge;
        use crate::core::layout::LayoutEnum;
        use crate::jwm::mouse_handler::DragMode;
        for (activated, cancel) in [(false, false), (false, true), (true, false), (true, true)] {
            let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 2);
            let key = keys[0];
            let before = live_rect(&jwm, key);
            let scope = jwm.layout_resize_scope(mon).unwrap();
            let mode = jwm.resize_drag_mode(key, ResizeEdge::Right);
            jwm.start_pointer_drag(&mut backend, key, mode).unwrap();
            if activated {
                let start = jwm.drag_ctl.unwrap().start_root;
                master_resize_send_motion(&mut jwm, &mut backend, start.0 - 80.0, start.1);
                assert_ne!(live_rect(&jwm, key), before);
            }
            let ctl = format!("{:?}", jwm.drag_ctl.unwrap());
            let contexts = jwm.state.monitors[mon].layout_resizes.clone();
            let current = live_rect(&jwm, key);
            // A rejected re-entry must not even ask the backend for a grab.
            backend.fail_track_start = true;
            for candidate in [key, keys[1]] {
                for requested in [
                    mode,
                    DragMode::MoveFloat,
                    DragMode::Resize(ResizeEdge::Bottom),
                    DragMode::Reorder,
                ] {
                    jwm.start_pointer_drag(&mut backend, candidate, requested)
                        .unwrap();
                    assert_eq!(format!("{:?}", jwm.drag_ctl.unwrap()), ctl);
                    assert_eq!(jwm.state.monitors[mon].layout_resizes, contexts);
                    assert_eq!(live_rect(&jwm, key), current);
                    assert_eq!(backend.track_starts, 1);
                }
            }
            backend.fail_track_start = false;
            // Refusing the new request must not stall the original motion.
            let start = jwm.drag_ctl.unwrap().start_root;
            master_resize_send_motion(&mut jwm, &mut backend, start.0 - 120.0, start.1);
            let final_rect = live_rect(&jwm, key);
            assert_ne!(final_rect, current);
            if cancel {
                jwm.cancel_pointer_drag(&mut backend);
                assert_eq!(live_rect(&jwm, key), before);
                assert!(!jwm.state.monitors[mon].layout_resizes.contains_key(&scope));
            } else {
                master_resize_send_release(&mut jwm, &mut backend);
                assert_eq!(live_rect(&jwm, key), final_rect);
                assert!(
                    jwm.state.monitors[mon].layout_resizes[&scope]
                        .drag_snapshot
                        .is_none()
                );
            }
            assert!(jwm.drag_ctl.is_none());
            // Cancel and ordinary release both leave the next gesture usable.
            jwm.start_pointer_drag(&mut backend, key, mode).unwrap();
            master_resize_send_release(&mut jwm, &mut backend);
            assert!(jwm.drag_ctl.is_none());
            jwm.start_pointer_drag(&mut backend, key, mode).unwrap();
            assert_eq!(backend.track_starts, 3);
            jwm.cancel_pointer_drag(&mut backend);
        }
    }

    #[test]
    fn moveresize_reentry_cannot_select_another_monitor_before_rejection() {
        use crate::backend::api::ResizeEdge;
        use crate::core::{layout::LayoutEnum, types::Rect};
        for activated in [false, true] {
            let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 1);
            let key = keys[0];
            let win = jwm.state.clients[key].win;
            let before = live_rect(&jwm, key);
            let mut other = jwm.state.monitors[mon].clone();
            other.num = 1;
            other.sel = None;
            other.geometry.m_x = 1920;
            other.geometry.w_x = 1920;
            let other = jwm.state.monitors.insert(other);
            jwm.state.monitor_order.push(other);
            jwm.state.monitor_clients.insert(other, Vec::new());
            jwm.state.monitor_stack.insert(other, Vec::new());
            let other_win = WindowId::from_raw(0x7301);
            let other_key = add_maximize_test_client(
                &mut jwm,
                other,
                other_win,
                Rect::new(1950, 60, 640, 480),
                true,
            );
            jwm.state.clients[other_key].size_hints.hints_valid = true;
            jwm.state.monitors[other].set_selected_client_for_current_tag(Some(other_key));
            let mode = jwm.resize_drag_mode(key, ResizeEdge::Right);
            jwm.start_pointer_drag(&mut backend, key, mode).unwrap();
            if activated {
                let start = jwm.drag_ctl.unwrap().start_root;
                master_resize_send_motion(&mut jwm, &mut backend, start.0 - 80.0, start.1);
            }
            let owner = format!("{:?}", jwm.drag_ctl.unwrap());
            let snapshots = [
                jwm.state.monitors[mon].clone(),
                jwm.state.monitors[other].clone(),
            ];
            let current = live_rect(&jwm, key);
            for requested_win in [win, other_win] {
                for direction in [3, 8] {
                    jwm.handle_event(
                        &mut backend,
                        BackendEvent::MoveResizeRequest {
                            window: requested_win,
                            direction,
                            button: 1,
                        },
                    )
                    .unwrap();
                    assert_eq!(jwm.state.sel_mon, Some(mon));
                    assert_eq!(jwm.get_selected_client_key(), Some(key));
                    assert_eq!(format!("{:?}", jwm.drag_ctl.unwrap()), owner);
                    assert_eq!(jwm.state.monitors[mon], snapshots[0]);
                    assert_eq!(jwm.state.monitors[other], snapshots[1]);
                    assert_eq!(live_rect(&jwm, key), current);
                    assert_eq!(backend.track_starts, 1);
                }
            }
            jwm.handle_event(
                &mut backend,
                BackendEvent::MoveResizeRequest {
                    window: win,
                    direction: 11,
                    button: 1,
                },
            )
            .unwrap();
            assert!(jwm.drag_ctl.is_none());
            assert_eq!(live_rect(&jwm, key), before);
            jwm.start_pointer_drag(
                &mut backend,
                other_key,
                crate::jwm::mouse_handler::DragMode::MoveFloat,
            )
            .unwrap();
            assert_eq!(jwm.drag_ctl.unwrap().client, other_key);
            assert_eq!(backend.track_starts, 2);
            jwm.cancel_pointer_drag(&mut backend);
        }
    }

    #[test]
    fn pointer_drag_failed_or_unsupported_start_does_not_reserve_an_owner() {
        use crate::backend::api::ResizeEdge;
        use crate::core::layout::LayoutEnum;
        let (mut jwm, mut backend, mon, keys) = master_resize_scene(LayoutEnum::TILE, 1);
        let mode = jwm.resize_drag_mode(keys[0], ResizeEdge::Right);
        backend.track_drags = false;
        jwm.start_pointer_drag(&mut backend, keys[0], mode).unwrap();
        assert!(jwm.drag_ctl.is_none());
        assert!(jwm.state.monitors[mon].layout_resizes.is_empty());
        backend.track_drags = true;
        backend.fail_track_start = true;
        assert!(jwm.start_pointer_drag(&mut backend, keys[0], mode).is_err());
        assert!(jwm.drag_ctl.is_none());
        assert!(jwm.state.monitors[mon].layout_resizes.is_empty());
        backend.fail_track_start = false;
        jwm.start_pointer_drag(&mut backend, keys[0], mode).unwrap();
        assert!(jwm.drag_ctl.is_some());
        assert_eq!(backend.track_starts, 3);
        jwm.cancel_pointer_drag(&mut backend);
    }
}

// =================================================================================
// EventHandler trait 实现 - 事件循环主处理器
// =================================================================================
impl Jwm {
    fn background_job_readiness_is_complete(&self) -> bool {
        use crate::jwm::features::connectivity::BackgroundJob;

        self.features
            .control_snapshot_job
            .as_ref()
            .is_none_or(BackgroundJob::readiness_is_covered)
            && self
                .features
                .connectivity_poll
                .as_ref()
                .is_none_or(BackgroundJob::readiness_is_covered)
            && self
                .features
                .wifi_scan
                .as_ref()
                .is_none_or(BackgroundJob::readiness_is_covered)
            && self
                .features
                .wifi_connect
                .as_ref()
                .is_none_or(BackgroundJob::readiness_is_covered)
            && self
                .features
                .wifi_forget
                .as_ref()
                .is_none_or(BackgroundJob::readiness_is_covered)
            && self
                .features
                .bluetooth_scan
                .as_ref()
                .is_none_or(BackgroundJob::readiness_is_covered)
            && self
                .features
                .bluetooth_action
                .as_ref()
                .is_none_or(BackgroundJob::readiness_is_covered)
            && self
                .features
                .wallpaper_theme
                .as_ref()
                .is_none_or(BackgroundJob::readiness_is_covered)
            && self
                .features
                .launcher_catalog_job
                .as_ref()
                .is_none_or(BackgroundJob::readiness_is_covered)
            && self
                .features
                .media_library
                .scans
                .iter()
                .all(|job| job.as_ref().is_none_or(BackgroundJob::readiness_is_covered))
            && self
                .features
                .media_library
                .launch
                .as_ref()
                .is_none_or(BackgroundJob::readiness_is_covered)
            && self
                .features
                .wallpaper_listing
                .as_ref()
                .is_none_or(BackgroundJob::readiness_is_covered)
            && self
                .features
                .native_root_job
                .as_ref()
                .is_none_or(BackgroundJob::readiness_is_covered)
            && self
                .features
                .screenshot_completions
                .iter()
                .all(|job| job.readiness_is_covered())
            && self.features.system_ui.auth_readiness_is_covered()
    }

    fn maintenance_next_wakeup_at(&self, now: std::time::Instant) -> std::time::Duration {
        let mut next = Some(self.config_reload_next_wakeup(now));
        next = min_optional_duration(next, self.eva_next_wakeup(now));
        next = min_optional_duration(next, self.features.pointer_scroll.next_wakeup(now));
        if !self.features.gif_exports.is_empty() {
            next = min_optional_duration(next, Some(std::time::Duration::from_millis(100)));
        }
        if let Some(capture) = &self.features.scroll_capture {
            next = min_optional_duration(next, capture.next_wakeup(now));
        }
        if self.wallpaper_drag.is_some() {
            next = min_optional_duration(next, Some(FRAME_INTERVAL));
        }
        next = min_optional_duration(next, self.features.wallpaper_rotation.next_wakeup(now));
        next = min_optional_duration(next, self.features.dynamic_wallpaper.next_wakeup(now));
        next = min_optional_duration(
            next,
            self.chord_armed_until
                .map(|deadline| deadline.saturating_duration_since(now)),
        );
        next = min_optional_duration(next, self.features.notifications.quiet_wakeup(now));
        if let Some(picker) = self.layout_picker_wakeup(now) {
            next = min_optional_duration(next, Some(picker.min(FRAME_INTERVAL)));
        }
        next = min_optional_duration(next, self.hidden_client_park_retry_next_wakeup(now));
        if self.has_deferred_grab() {
            next = min_optional_duration(next, Some(crate::jwm::features::deferred_grab::RETRY));
        }
        next = min_optional_duration(next, self.transient_child_next_wakeup(now));
        next = min_optional_duration(next, self.scratchpad_pending.next_wakeup(now));
        next = min_optional_duration(next, self.layout_persist_next_wakeup(now));
        next = min_optional_duration(next, self.window_preferences_next_wakeup(now));
        next = min_optional_duration(next, self.secondary_bar_next_wakeup(now));
        next = min_optional_duration(next, self.desktop_shell_next_wakeup(now));
        next = min_optional_duration(next, self.features.system_ui.activity_wakeup(now));
        next = min_optional_duration(next, self.ping_next_wakeup(now));
        next = min_optional_duration(next, self.idle_next_wakeup(now));
        // The lock screen's clock row repaints when the wall-clock minute
        // flips; unlike the other terms this deadline comes from `SystemTime`.
        next = min_optional_duration(next, self.lock_screen_clock_next_wakeup());
        // A live Bluetooth pairing session owns two deadlines (prompt and
        // whole-session); wake exactly when `poll_bluetooth_jobs` must
        // enforce them.
        if let Some(pairing) = self
            .features
            .bluetooth_pairing
            .as_ref()
            .and_then(|session| session.next_timeout_in(now))
        {
            next = min_optional_duration(next, Some(pairing));
        }
        next = min_optional_duration(next, self.resources_next_wakeup(now));
        next = min_optional_duration(next, Some(self.battery_next_wakeup(now)));
        // A key-stopped microphone recording finishes its file on a worker
        // with no readiness fd; only the tick's `poll_audio_recording` sees
        // it return, so keep ticking at frame rate until it has.
        next = min_optional_duration(
            next,
            audio_recording_maintenance_interval(
                self.features.audio_recording.active,
                self.features.audio_recording.is_finalizing(),
            ),
        );
        next.expect("config reload always supplies a maintenance deadline")
    }
}

impl EventHandler for Jwm {
    fn handle_event(
        &mut self,
        backend: &mut dyn Backend,
        event: BackendEvent,
    ) -> Result<(), BackendError> {
        self.trace_terminal_backend_event(&event);
        let cancelling_touchpad_switcher = self.touchpad_switcher_active();
        if matches!(
            &event,
            BackendEvent::OutputAdded(_)
                | BackendEvent::OutputRemoved(_)
                | BackendEvent::OutputChanged(_)
                | BackendEvent::ScreenLayoutChanged
                | BackendEvent::KeyPress { .. }
                | BackendEvent::WmKeyboardShortcut { .. }
                | BackendEvent::ButtonPress { .. }
        ) && self.pointer_scroll_is_owned()
        {
            // On Wayland, Ctrl and the first wheel packet can arrive in one
            // batch. Ctrl alone changes the grid control, not its owner. The
            // scroll stream separates their partial steps without invalidating
            // that queued packet. Real panel transitions still fence input.
            let window_modifier = matches!(&event,
                BackendEvent::KeyPress { keycode, state, .. }
                    if self.workspace_window_modifier(backend, *state)
                    && matches!(backend.key_ops_mut().keysym_from_keycode(*keycode),
                        Ok(keys::KEY_Control_L | keys::KEY_Control_R))
            );
            if !window_modifier {
                self.cancel_pointer_scroll(backend);
            }
        }
        if matches!(
            &event,
            BackendEvent::OutputAdded(_)
                | BackendEvent::OutputRemoved(_)
                | BackendEvent::OutputChanged(_)
                | BackendEvent::ScreenLayoutChanged
                | BackendEvent::WindowDestroyed(_)
                | BackendEvent::KeyPress { .. }
                | BackendEvent::WmKeyboardShortcut { .. }
                | BackendEvent::ButtonPress { .. }
        ) {
            self.cancel_touchpad_gesture(backend, false);
            if cancelling_touchpad_switcher
                && matches!(
                    &event,
                    BackendEvent::KeyPress { .. } | BackendEvent::ButtonPress { .. }
                )
            {
                backend.request_render();
                return Ok(());
            }
        }
        // A release can arrive after an output has been replaced. Retire
        // the original geometry and its grab before processing the new map.
        if self.features.expose_active
            && matches!(
                &event,
                BackendEvent::OutputAdded(_)
                    | BackendEvent::OutputRemoved(_)
                    | BackendEvent::OutputChanged(_)
                    | BackendEvent::ScreenLayoutChanged
            )
        {
            if let Err(error) =
                self.apply_expose_action(backend, crate::jwm::features::expose_plan::plan_escape())
            {
                error!("Could not retire Exposé on output change: {error}");
            }
        }
        // Lifecycle changes end our grab before another subsystem can take it.
        if matches!(
            &event,
            BackendEvent::OutputAdded(_)
                | BackendEvent::OutputRemoved(_)
                | BackendEvent::OutputChanged(_)
                | BackendEvent::ScreenLayoutChanged
                | BackendEvent::OutputPowerSet { .. }
        ) {
            self.cancel_wallpaper_drag(backend);
            self.exit_celestial_tour(backend);
        } else if matches!(
            &event,
            BackendEvent::WindowCreated(_)
                | BackendEvent::WindowMapped(_)
                | BackendEvent::KeyPress { .. }
        ) {
            self.cancel_wallpaper_drag(backend);
        }
        match event {
            // === 硬件与输出 ===
            BackendEvent::OutputAdded(info) => self.on_output_added(backend, info),
            BackendEvent::OutputRemoved(id) => self.on_output_removed(backend, id),
            BackendEvent::OutputChanged(info) => self.on_output_changed(backend, info),
            // Consumed directly by the udev backend loop; a no-op if it reaches here.
            BackendEvent::OutputConfigure { .. } => {}
            BackendEvent::ScreenLayoutChanged => self.on_screen_layout_changed(backend),
            BackendEvent::ChildProcessExited => self.on_child_process_exited(backend),
            BackendEvent::ConfigChanged => {
                self.observe_config_reload(std::time::Instant::now(), "inotify");
            }

            // === 窗口生命周期 ===
            BackendEvent::WindowCreated(win) => self.on_map_request(backend, win),
            BackendEvent::WindowDestroyed(win) => self.on_destroy_notify(backend, win),
            BackendEvent::WindowMapped(win) => {
                // Track override-redirect windows so the compositor can render them.
                // BUT filter out the compositor's overlay window to avoid feedback loops.
                let is_overlay = backend.compositor_overlay_window() == Some(win);
                if !is_overlay {
                    if let Ok(attr) = backend.window_ops().get_window_attributes(win) {
                        if attr.override_redirect {
                            self.refresh_unmanaged_x11_strut(backend, win);
                            self.override_redirect_windows.insert(win);
                            // Cache initial geometry so build_compositor_scene doesn't
                            // need a synchronous GetGeometry round-trip every frame.
                            if let Ok(geom) = backend.window_ops().get_geometry(win) {
                                self.or_window_geometries
                                    .insert(win, (geom.x, geom.y, geom.w, geom.h));
                            }
                        }
                    }
                    // X11 imports the pixmap at MapNotify, after the initial
                    // decoration decision. Replay CSD insets once the visual
                    // exists, including remaps after it was discarded.
                    if backend.has_compositor()
                        && self
                            .wintoclient(win)
                            .is_some_and(|key| self.state.clients[key].state.no_decorations)
                    {
                        super::property_handler::refresh_gtk_frame_extents(backend, win);
                    }
                    // Some X11 notification daemons (e.g. dunst) use override_redirect windows.
                    // Those bypass MapRequest, so they won't be managed/clamped via normal paths.
                    // Clamp them to the monitor workarea here to avoid being covered by the status bar.
                    self.maybe_clamp_override_redirect_notification(backend, win);
                }

                // A hidden client that is deliberately absent from the Dock
                // can be remapped by recovery from X11 UnmapGravity.  The
                // compositor observes MapNotify before this JWM callback and
                // may therefore have imported a new live pixmap even though
                // no shelf/preview can address it. Retire that late import
                // without changing the client's hidden state or playing a
                // reverse Genie transition.
                if self.wintoclient(win).is_some_and(|client_key| {
                    self.state.clients.get(client_key).is_some_and(|client| {
                        client.state.is_hidden
                            && !StatusBarBuilder::is_minimized_dock_eligible(client)
                    })
                }) {
                    backend.compositor_forget_minimized_window_visual(win);
                }
            }
            BackendEvent::WindowUnmapped {
                window,
                from_configure,
            } => self.on_unmap_notify(backend, window, from_configure),
            BackendEvent::WindowManagerUnmapped { .. } => {
                // The X11 transport has already correlated this with a checked
                // JWM request. The client remains managed; compositor resource
                // policy is applied before dispatch by the shared event bridge.
            }
            BackendEvent::WindowConfigured {
                window,
                x,
                y,
                width,
                height,
                ..
            } => self.on_window_configured(backend, window, x, y, width, height),
            BackendEvent::MappingNotify => self.on_mapping_notify(backend),

            // === 输入事件 ===
            BackendEvent::PointerScroll {
                target,
                state,
                root_x,
                root_y,
                scroll,
            } => {
                self.last_mouse_root = (root_x, root_y);
                if scroll.has_motion() {
                    self.last_user_activity_time = scroll.time;
                }
                self.on_pointer_scroll(backend, target, state, root_x, root_y, scroll);
            }
            BackendEvent::ButtonPress {
                target,
                state,
                detail,
                time,
                root_x,
                root_y,
            } => {
                // A press can arrive without a preceding motion (or after
                // coalescing). Anchor capture drags at the event itself.
                self.last_mouse_root = (root_x, root_y);
                self.last_user_activity_time = time;
                self.on_button_press(backend, target, state, detail, time);
            }
            BackendEvent::ButtonRelease {
                target,
                detail,
                time,
                root_x,
                root_y,
            } => {
                // Preserve the release endpoint without a synchronous pointer
                // query, which could observe a later, already queued gesture.
                self.last_mouse_root = (root_x, root_y);
                self.on_button_release(backend, target, detail, time)
            }
            BackendEvent::PointerEventsDrained { token } => {
                self.wallpaper_pointer_events_drained(backend, token);
            }
            BackendEvent::MotionNotify {
                target,
                root_x,
                root_y,
                time,
            } => {
                // Grabs, selection overlays and monitor focus changes may
                // change the scene even if the pointer image is unchanged.
                let previous_monitor = self.state.motion_mon;
                let ordinary_motion = self.drag_ctl.is_none()
                    && self.tab_drag.is_none()
                    && self.wallpaper_drag.is_none()
                    && !self.features.system_ui.is_active()
                    && !self.features.recording.selecting_region
                    && !self.features.screenshot.active
                    && !self.features.screenshot.scrolling
                    && !self.features.annotation_active;
                self.on_motion_notify(backend, target, root_x, root_y, time);
                if ordinary_motion && previous_monitor == self.state.motion_mon {
                    backend.request_pointer_motion_render();
                    return Ok(());
                }
            }
            BackendEvent::KeyPress {
                keycode,
                state,
                time,
                repeat,
            } => {
                self.last_user_activity_time = time;
                self.on_key_press(backend, keycode, state, time, repeat);
            }
            BackendEvent::KeyRelease {
                keycode,
                state_after,
                time,
            } => self.on_key_release(backend, keycode, state_after, time),
            BackendEvent::EnterNotify {
                window,
                subwindow: _,
                mode,
                root_x,
                root_y,
            } => self.on_enter_notify(backend, window, root_x, root_y, mode),
            BackendEvent::LeaveNotify { window, mode: _ } => self.on_leave_notify(backend, window),
            BackendEvent::FocusIn { window } => self.on_focus_in(backend, window),
            BackendEvent::FocusOut { window } => self.on_focus_out(backend, window),
            BackendEvent::Expose { window } => self.on_expose(backend, window),

            // === 协议与属性 ===
            BackendEvent::ConfigureRequest {
                window,
                mask_bits,
                changes,
            } => self.on_configure_request(backend, window, mask_bits, changes),
            BackendEvent::PropertyChanged { window, kind } => {
                self.on_property_changed(backend, window, kind)
            }
            BackendEvent::WmKeyboardShortcut { keysym, mods } => {
                self.on_wm_keyboard_shortcut(backend, keysym, mods)
            }
            BackendEvent::WindowStateRequest {
                window,
                action,
                state,
            } => self.on_window_state_request(backend, window, action, state),
            BackendEvent::FullscreenOnOutput {
                window,
                output_name,
            } => {
                self.follow_fullscreen_output(backend, window, &output_name);
                self.on_window_state_request(
                    backend,
                    window,
                    NetWmAction::Add,
                    NetWmState::Fullscreen,
                );
            }
            BackendEvent::WindowMaximizeRequest {
                window,
                action,
                axes,
                source,
            } => self.handle_maximize_request(backend, window, action, axes, source),
            BackendEvent::ActiveWindowMessage { window } => self.on_client_message(backend, window),
            BackendEvent::CloseWindowRequest { window } => {
                self.close_managed_window_on_request(backend, window, "_NET_CLOSE_WINDOW");
            }

            BackendEvent::MoveResizeRequest {
                window,
                direction,
                button: _,
            } => self.on_moveresize_request(backend, window, direction),

            // Compositor: damage events are handled at the backend level
            BackendEvent::DamageNotify { .. } => {}

            // Present extension events are handled at the compositor level
            BackendEvent::PresentComplete { .. } => {}
            BackendEvent::PresentIdle { .. } => {}

            // Workspace protocol: client requests tag switch
            BackendEvent::WorkspaceActivate { monitor, tag_mask } => {
                // ext-workspace names its group's monitor; the X11
                // `_NET_CURRENT_DESKTOP` request names none and means the
                // selected monitor.
                self.activate_workspace(backend, monitor, tag_mask);
            }

            // Output power (DPMS) handled at backend level
            BackendEvent::OutputPowerSet { .. } => {}

            // Gamma LUT handled at backend level (DRM property)
            BackendEvent::GammaSet { .. } => {}

            // Foreign toplevel management actions (taskbar → WM)
            BackendEvent::ForeignToplevelActivate(win) => {
                match self.reveal_and_focus(backend, win) {
                    Ok(true) => {
                        if let Some(mk) = self.state.sel_mon {
                            self.broadcast_monitor_bar_ipc(backend, mk);
                        }
                    }
                    Ok(false) => {}
                    Err(error) => {
                        error!("Error activating foreign toplevel {win:?}: {error:?}");
                    }
                }
            }
            BackendEvent::ForeignToplevelClose(win) => {
                self.close_managed_window_on_request(backend, win, "foreign-toplevel close");
            }
            BackendEvent::ForeignToplevelSetMinimized(win, minimized) => {
                if let Some(ck) = self.wintoclient(win) {
                    if let Err(error) =
                        apply_external_minimized_request(self, backend, ck, win, minimized)
                    {
                        error!(
                            "Could not apply foreign-toplevel minimized state for {win:?}: {error}"
                        );
                    }
                }
            }
            // The taskbar's request runs the shared WindowStateRequest
            // policy, which also reports a failed (rolled back) transition.
            BackendEvent::ForeignToplevelSetFullscreen(win, fullscreen) => {
                let action = if fullscreen {
                    NetWmAction::Add
                } else {
                    NetWmAction::Remove
                };
                self.on_window_state_request(backend, win, action, NetWmState::Fullscreen);
            }

            BackendEvent::PingResponse { window } => {
                // The probe changes no pixels. Requesting a frame here wakes
                // every idle monitor once per ping interval.
                self.clear_ping_state(window);
                return Ok(());
            }
            BackendEvent::ShapeChanged { window, shaped } => {
                backend.compositor_set_window_shaped(window, shaped);
            }
            BackendEvent::ClientMessage { .. } => {}

            BackendEvent::GestureSwipeAction {
                fingers,
                direction,
                config_signature,
            } => {
                let cfg = crate::config::CONFIG.load();
                if config_signature == cfg.gesture_swipe_signature() {
                    self.handle_gesture_swipe(backend, fingers, direction);
                }
            }
            BackendEvent::GestureSwipe(event) => self.handle_touchpad_input(backend, event),
            BackendEvent::CelestialPinch {
                root_x,
                root_y,
                scale_delta,
            } => {
                if !self.touchpad_modal_active()
                    && !backend.compositor_session_locked()
                    && scale_delta.is_finite()
                    && scale_delta != 0.0
                {
                    if !backend.compositor_astronomy_zoom(root_x, root_y, scale_delta) {
                        backend.compositor_solar_system_zoom(root_x, root_y, scale_delta);
                    }
                }
            }
        }

        if self.features.expose_active {
            self.flush_expose_application(backend);
        }
        self.sync_pair_divider(backend);
        backend.request_render();
        Ok(())
    }

    fn update(&mut self, backend: &mut dyn Backend) -> Result<(), BackendError> {
        self.companion_scene_tick(backend);
        self.tick_touchpad_gesture(backend);
        self.tick_pointer_scroll(backend);
        self.tick_wallpaper_drag(backend);
        let now = std::time::Instant::now();
        // Clear the counted completion level before inspecting any worker
        // queues. A worker that publishes after this point leaves the eventfd
        // readable for a follow-up update, so no completion can be swallowed
        // by a drain that ran after its queue was already checked.
        if let Some(notifier) = self.async_update_notifier.as_ref()
            && let Err(error) = notifier.drain()
        {
            log::warn!("could not drain async update notifier; restoring timer fallback: {error}");
        }
        #[cfg(feature = "backend-wayland-udev")]
        self.companion_wayland_owner_tick(backend);
        // A chord owns the keyboard only until its deadline, even when no
        // second key ever arrives. Retire it before processing new actions.
        self.expire_chord(backend, now);
        // Backends without SIGCHLD still reap exact child handles, but the
        // supervisor rate-limits this insurance path instead of issuing one
        // wait syscall per live application on every frame/update tick.
        self.poll_transient_children(now);

        // Ensure all monitor bars are running (sequential creation)
        self.expire_pending_scratchpads(now);
        self.tick_hidden_client_park_retries(backend, now);
        self.ensure_desktop_shell_running(backend, now);
        self.ensure_secondary_bars_running(backend, now);

        // Settle an already failed current encoder before answering status or
        // accepting commands. This is an atomic snapshot, never a writer wait.
        self.poll_recording_failure(backend);
        self.expire_notification_quiet(backend, now);
        self.process_commands_from_status_bar(backend);
        self.process_ipc(backend);
        self.poll_config_reload(backend, now);
        self.poll_wallpaper_rotation(backend, now);
        self.reconcile_celestial_tour(backend);
        // After the reload poll: a pending edit of the user's gets to land
        // before JWM writes its own per-tag layouts over the same file.
        self.flush_layout_persistence(backend, now);
        self.flush_window_preferences(backend, now, false);
        let active_bar_monitors: Vec<i32> = self.secondary_bars.keys().copied().collect();
        crate::backend::compositor_common::bar_wallpaper::retain_monitors(&active_bar_monitors);
        for monitor in crate::backend::compositor_common::bar_wallpaper::take_changed_monitors() {
            self.mark_bar_update_needed_if_visible(Some(monitor));
        }
        self.flush_pending_bar_updates();
        self.publish_desktop_shell_state(backend, now);
        // The layout picker commits on its own once the user stops browsing.
        // Ahead of the animation tick, whose panel flush then carries the
        // countdown's new position out in the same iteration.
        self.tick_layout_picker(backend, now);
        self.tick_live_activities(backend, now);

        self.sync_pair_divider(backend);
        self.tick_animations(backend);
        // Deferred Wayland starts complete inside the render above. Collect
        // their owned outcomes in this update without a new polling timer.
        self.poll_recording_start(backend);
        self.poll_recording_failure(backend);
        self.poll_recording_stops(backend);
        self.poll_gif_exports(backend);

        // A request the pointer was busy for retries here rather than from a
        // sleep, so waiting for a status bar's click to end costs no frames.
        self.tick_deferred_grab(backend, now);
        self.tick_scroll_screenshot(backend, now);

        // _NET_WM_PING: send pings every 2 seconds, check for timeouts
        self.tick_ping_check(backend, now);

        // The lock screen's clock row flips with the wall-clock minute; the
        // wakeup that lands here on the flip is the lock term of
        // `maintenance_next_wakeup_at`. Costs one state check when unlocked.
        self.tick_lock_screen_clock(backend);

        // Poll pointer position when magnifier is active.  X11 MotionNotify
        // events are only delivered to the deepest window that selects
        // PointerMotion, so when the pointer is over a client's internal
        // subwindow the WM misses the events and the magnifier gets stuck.
        // Polling via QueryPointer on the root window always succeeds.
        if self.features.magnifier.enabled && backend.has_compositor() {
            if let Ok((x, y)) = backend.input_ops().get_pointer_position() {
                backend.compositor_set_mouse_position(x as f32, y as f32);
            }
        }

        // Individual level sources above have now been consumed. Drain the
        // stable aggregate last, otherwise epoll can immediately requeue a
        // still-readable child and cause one redundant handler update.
        if let Some(readiness) = self.update_readiness.as_mut()
            && let Err(error) = readiness.drain()
        {
            if let Some(notifier) = self.async_update_notifier.as_ref() {
                notifier.mark_unhealthy();
            }
            log::warn!("could not drain update readiness hub; restoring timer fallback: {error}");
        }

        backend.window_ops().flush()?;
        Ok(())
    }

    fn should_exit(&self) -> bool {
        // 检查原子布尔值
        !self.running.load(Ordering::SeqCst)
    }

    fn needs_tick(&self) -> bool {
        let now = std::time::Instant::now();
        // Both overview and Expose schedule their own compositor frames.
        // Keeping the input grab does not require polling policy at refresh rate.
        self.animations.has_active()
            || self.layout_picker_wakeup(now).is_some()
            || self.has_deferred_grab()
            || self.maintenance_next_wakeup_at(now).is_zero()
    }

    fn next_wakeup(&self) -> Option<std::time::Duration> {
        Some(self.maintenance_next_wakeup_at(std::time::Instant::now()))
    }

    fn duplicate_update_readiness_fd(&self) -> Option<std::os::fd::OwnedFd> {
        if let Some(readiness) = self.update_readiness.as_ref() {
            match readiness.duplicate_fd() {
                Ok(fd) => return Some(fd),
                Err(error) => {
                    log::warn!("could not duplicate update readiness hub fd: {error}");
                }
            }
        }
        self.duplicate_ipc_readiness_fd()
    }

    fn duplicate_ipc_readiness_fd(&self) -> Option<std::os::fd::OwnedFd> {
        let ipc = self.ipc_server.as_ref()?;
        match ipc.duplicate_readiness_fd() {
            Ok(fd) => fd,
            Err(error) => {
                log::warn!("[ipc] could not duplicate update readiness fd: {error}");
                None
            }
        }
    }

    fn poll_inactive_ipc(&mut self) {
        self.process_inactive_ipc();
    }

    fn async_update_notifier(
        &self,
    ) -> Option<crate::backend::update_notifier::AsyncUpdateNotifier> {
        self.async_update_notifier.clone()
    }

    fn async_update_readiness_healthy(&self) -> bool {
        self.async_update_notifier
            .as_ref()
            .is_some_and(crate::backend::update_notifier::AsyncUpdateNotifier::is_healthy)
            && self
                .ipc_server
                .as_ref()
                .is_none_or(crate::ipc_server::IpcServer::readiness_is_healthy)
            && self
                .secondary_bars
                .values()
                .all(crate::jwm::types::SecondaryBarInstance::command_readiness_is_healthy)
            && self.background_job_readiness_is_complete()
    }

    fn render_compositor_immediate(&mut self, backend: &mut dyn Backend) {
        self.render_pending_frame(backend);
    }
}

impl Jwm {
    fn ping_next_wakeup(&self, now: std::time::Instant) -> Option<std::time::Duration> {
        ping_schedule_next_wakeup(
            self.last_ping_time,
            self.get_selected_client_key().is_some(),
            self.pending_pings.values().copied(),
            now,
        )
    }

    fn lock_screen_clock_next_wakeup(&self) -> Option<std::time::Duration> {
        lock_screen_clock_wakeup(
            self.features.system_ui.is_locked(),
            std::time::SystemTime::now(),
        )
    }

    /// Push a fresh lock-screen overlay when the rendered minute changed.
    /// The wakeups that make this fire are conditional on the lock, and so is
    /// the early return: an unlocked session never reads the clock here.
    fn tick_lock_screen_clock(&mut self, backend: &mut dyn Backend) {
        if !self.features.system_ui.is_locked() {
            return;
        }
        if self
            .features
            .system_ui
            .refresh_lock_clock(chrono::Local::now().naive_local())
        {
            self.sync_system_ui(backend);
        }
    }

    fn tick_ping_check(&mut self, backend: &mut dyn Backend, now: std::time::Instant) {
        let timed_out: Vec<_> = self
            .pending_pings
            .iter()
            .filter(|(_, sent_at)| now.saturating_duration_since(**sent_at) >= PING_TIMEOUT)
            .map(|(win, _)| *win)
            .collect();
        for win in timed_out {
            self.pending_pings.remove(&win);
            self.unresponsive_windows.insert(win);
        }

        let Some(sel) = self.get_selected_client_key() else {
            return;
        };
        let should_ping = self
            .last_ping_time
            .map(|t| now.saturating_duration_since(t) >= PING_INTERVAL)
            .unwrap_or(true);
        if !should_ping {
            return;
        }
        self.last_ping_time = Some(now);

        let win = match self.state.clients.get(sel) {
            Some(c) => c.win,
            None => return,
        };
        if let std::collections::hash_map::Entry::Vacant(entry) = self.pending_pings.entry(win) {
            // The probe is stamped at dispatch, not by timing this function.
            // Zero means CurrentTime to X11 and is rejected by XWayland.
            let ts = (now.saturating_duration_since(self.started_at).as_millis() as u32).max(1);
            if let Ok(true) = backend.property_ops().send_ping(win, ts) {
                entry.insert(now);
            }
        }
    }

    pub(crate) fn clear_ping_state(&mut self, window: WindowId) {
        self.pending_pings.remove(&window);
        self.unresponsive_windows.remove(&window);
    }

    /// Dispatch a touchpad swipe gesture to its configured WM action.
    /// Looks up the (fingers, direction) pair in `behavior.gesture_swipe`
    /// and invokes the matching command via `ipc::dispatch_command`.
    pub(crate) fn handle_gesture_swipe(
        &mut self,
        backend: &mut dyn Backend,
        fingers: u32,
        direction: &str,
    ) {
        // Check at dispatch as well as backend Begin: a lock can activate
        // while a completed gesture is still queued.
        if self.touchpad_modal_active() || backend.compositor_session_locked() {
            return;
        }
        let cfg = crate::config::CONFIG.load();
        let bindings = &cfg.behavior().gesture_swipe;
        let entry = match bindings
            .iter()
            .find(|g| g.fingers == fingers && g.direction.eq_ignore_ascii_case(direction))
        {
            Some(e) => e.clone(),
            None => return,
        };
        let arg_value = match &entry.argument {
            crate::config::ArgumentConfig::Int(i) => serde_json::json!(i),
            crate::config::ArgumentConfig::UInt(u) => serde_json::json!(u),
            crate::config::ArgumentConfig::Float(f) => serde_json::json!(f),
            crate::config::ArgumentConfig::String(s) => serde_json::json!(s),
            crate::config::ArgumentConfig::StringVec(v) => serde_json::json!(v),
        };
        match crate::ipc::dispatch_command(&entry.function, &arg_value) {
            Ok((func, arg)) => {
                if let Err(e) = func(self, backend, &arg) {
                    log::warn!(
                        "[gesture] {}-finger {} → {}: {e}",
                        fingers,
                        direction,
                        entry.function
                    );
                }
            }
            Err(e) => log::warn!(
                "[gesture] {}-finger {} → unknown command {}: {e}",
                fingers,
                direction,
                entry.function
            ),
        }
    }
}
