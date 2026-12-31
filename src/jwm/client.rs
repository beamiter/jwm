// Client management operations: window management, lifecycle, and configuration

use crate::Jwm;
use crate::backend::api::{
    Backend, Geometry, MaximizeAxes, MinimizedRestoreState, NetWmState, StackMode, WindowChanges,
    WindowType,
};
use crate::backend::common_define::{EventMaskBits, Mods, WindowId};
use crate::config::{BackendFamily, CONFIG, get_backend_family};
use crate::core::animation::AnimationKind;
use crate::core::models::{ClientGeometry, ClientKey, MonitorKey, WMClient, WMMonitor};
use crate::core::types::Rect;
use crate::jwm::geometry::GeometryConstraints;
use crate::jwm::rules::RuleMatcher;
use crate::jwm::statusbar::StatusBarBuilder;
use crate::jwm::types::{
    WITHDRAWN_STATE, WMClickType, WMRule, wm_state_for_minimized, wm_state_or_ewmh_is_minimized,
};
use crate::jwm::visibility::{
    hidden_x_left_of_desktop, restore_hidden_geometry, stage_hidden_geometry,
};
use crate::jwm::window_state::{
    minimized_order_is_safe_to_recover, next_minimized_order, observe_minimized_order,
    x11_geometry_fully_left_of_desktop,
};
use log::{debug, error, info, warn};

/// Seat a newly opened dialog relative to the visible part of its parent.
/// Center horizontally; bias slightly upward without hugging a corner.
/// Keep the requested size, even if fitting it requires using space outside the parent.
fn parent_dialog_position(
    parent: &Rect,
    work_area: &Rect,
    width: i32,
    height: i32,
) -> Option<(i32, i32)> {
    if width <= 0 || height <= 0 || (width >= work_area.w && height >= work_area.h) {
        return None;
    }
    let anchor = GeometryConstraints::rect_intersection(work_area, parent)?;
    let into_i32 = |n: i64| n.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    let mut x = into_i32(i64::from(anchor.x) + (i64::from(anchor.w) - i64::from(width)) / 2);
    let mut y = into_i32(i64::from(anchor.y) + (i64::from(anchor.h) - i64::from(height)) * 2 / 5);
    GeometryConstraints::clamp_rect_to_boundary(&mut x, &mut y, width, height, work_area);
    Some((x, y))
}

/// Keep an explicitly modeless tool near the parent without covering its
/// central working area. Prefer a side gap or inset rail, then an upper/lower edge.
fn modeless_parent_dialog_position(
    parent: &Rect,
    work_area: &Rect,
    width: i32,
    height: i32,
) -> Option<(i32, i32)> {
    if width <= 0 || height <= 0 || width > work_area.w || height > work_area.h {
        return None;
    }
    let anchor = GeometryConstraints::rect_intersection(work_area, parent)?;
    let (left, top, w, h) = (anchor.x, anchor.y, anchor.w, anchor.h);
    let (left, top, w, h) = (i64::from(left), i64::from(top), i64::from(w), i64::from(h));
    let (width64, height64) = (i64::from(width), i64::from(height));
    let work_left = i64::from(work_area.x);
    let work_right = work_left + i64::from(work_area.w);
    let right = left + w;
    let mid_left = left + w * 35 / 100;
    let mid_right = left + (w * 65 + 99) / 100;
    let gap = 16;
    let outside_right = right + gap;
    let outside_left = left - gap - width64;
    let inside_right = right - gap - width64;
    let inside_left = left + gap;
    let right_first = work_right - right >= left - work_left;
    let candidates = if right_first {
        [outside_right, outside_left, inside_right, inside_left]
    } else {
        [outside_left, outside_right, inside_left, inside_right]
    };
    let work_top = i64::from(work_area.y);
    let work_bottom = work_top + i64::from(work_area.h);
    if let Some(x) = candidates.into_iter().find(|&x| {
        let end = x + width64;
        x >= work_left && end <= work_right && (end <= mid_left || x >= mid_right)
    }) {
        let y = (top + (h - height64) / 2).clamp(work_top, work_bottom - height64);
        return Some((i32::try_from(x).ok()?, i32::try_from(y).ok()?));
    }

    // A wide, shallow tool can leave the working area free vertically even
    // when neither horizontal edge fits. Prefer the lower edge on a tie so
    // a tool does not cover the parent's title or toolbar unnecessarily.
    let bottom = top + h;
    let mid_top = top + h * 35 / 100;
    let mid_bottom = top + (h * 65 + 99) / 100;
    let outside_bottom = bottom + gap;
    let outside_top = top - gap - height64;
    let inside_bottom = bottom - gap - height64;
    let inside_top = top + gap;
    let bottom_first = work_bottom - bottom >= top - work_top;
    let candidates = if bottom_first {
        [outside_bottom, outside_top, inside_bottom, inside_top]
    } else {
        [outside_top, outside_bottom, inside_top, inside_bottom]
    };
    let y = candidates.into_iter().find(|&y| {
        let end = y + height64;
        y >= work_top && end <= work_bottom && (end <= mid_top || y >= mid_bottom)
    })?;
    let x = (left + (w - width64) / 2).clamp(work_left, work_right - width64);
    Some((i32::try_from(x).ok()?, i32::try_from(y).ok()?))
}

/// Supplement focus() after sel_mon changes: it only saw the target monitor's
/// remembered selection, not the client that previously held global focus.
fn missing_monitor_focus_updates<K: Copy + Eq>(
    previous_global: Option<K>,
    previous_target: Option<K>,
    current: Option<K>,
) -> [Option<K>; 2] {
    if previous_global == current {
        return [None, None];
    }
    [
        if previous_global != previous_target {
            previous_global
        } else {
            None
        },
        if previous_target == current {
            current
        } else {
            None
        },
    ]
}

impl Jwm {
    pub(crate) fn manage(
        &mut self,
        backend: &mut dyn Backend,
        win: WindowId,
        geom: &Geometry,
    ) -> Result<(), Box<dyn std::error::Error>> {
        info!("[manage] Managing window {:?}", win);
        if self.wintoclient(win).is_some() {
            warn!("Window {:?} already managed", win);
            return Ok(());
        }
        let cfg = CONFIG.load();
        let mut client = WMClient::new(win);
        client.geometry.x = geom.x as i32;
        client.geometry.old_x = geom.x as i32;
        client.geometry.y = geom.y as i32;
        client.geometry.old_y = geom.y as i32;
        client.geometry.w = geom.w as i32;
        client.geometry.old_w = geom.w as i32;
        client.geometry.h = geom.h as i32;
        client.geometry.old_h = geom.h as i32;
        client.geometry.old_border_w = geom.border as i32;
        client.state.client_fact = 1.0;
        client.name = self.fetch_window_title(backend, client.win);
        self.update_class_info(backend, &mut client);
        client.pid = backend.property_ops().get_window_pid(client.win);

        debug!("{}", client);
        if client.is_status_bar(cfg.status_bar_name()) {
            info!("Detected status bar window");

            // With sequential creation, the first unmanaged bar is always the one we just created
            let matched_mon_id = self
                .secondary_bars
                .iter()
                .filter(|(_, bar)| bar.window.is_none())
                .min_by_key(|(mon_id, _)| **mon_id)
                .map(|(mon_id, _)| *mon_id);

            if let Some(mon_id) = matched_mon_id {
                info!(
                    "Matched bar window to monitor {} (sequential creation)",
                    mon_id
                );
                let client_key = self.insert_client(client);
                if let Some(bar) = self.secondary_bars.get_mut(&mon_id) {
                    bar.client_key = Some(client_key);
                    bar.window = Some(win);
                }
                self.secondary_bar_failures.remove(&mon_id);
                self.secondary_bar_retry_after.remove(&mon_id);
                return self.manage_secondary_statusbar(backend, client_key, win, mon_id);
            } else {
                // Don't warn - bar may have exited and been removed while window was still being mapped
                info!("No unmanaged bar found for status bar window, ignoring");
                return Ok(());
            }
        }

        // Check for external strut (polybar, trayer, etc.)
        self.check_strut_on_manage(backend, win);

        // A seamless restart leaves managed clients and their state properties
        // in place. Capture both current ICCCM IconicState and the legacy JWM
        // form that only wrote EWMH Hidden before setup rewrites/normalizes it.
        let initial_wm_state = backend.property_ops().get_wm_state(win)?;
        let initial = backend.property_ops().initial_net_wm_state(win)?;
        let initial_maximize = initial.maximize;
        let publicly_minimized = wm_state_or_ewmh_is_minimized(initial_wm_state, initial.hidden);
        client.state.is_hidden = publicly_minimized;
        // Adopt the task and pager flags before constructing any minimized
        // visual, and the attention request before combining it with WM_HINTS.
        client.state.skip_taskbar = initial.skip_taskbar;
        client.state.skip_pager = initial.skip_pager;
        client.state.demands_attention = initial.demands_attention && !self.do_not_disturb;
        if initial.demands_attention
            && self.do_not_disturb
            && let Err(error) = backend.property_ops().set_net_wm_state_flag(
                win,
                NetWmState::DemandsAttention,
                false,
            )
        {
            warn!(
                "[manage] could not suppress initial demands-attention state for {win:?}: {error}"
            );
        }
        // Above wins an invalid double state. Normalize the public property
        // best-effort without making the client unmanageable.
        client.state.is_above = initial.above;
        client.state.is_below = initial.below && !initial.above;
        client.state.is_sticky = initial.sticky;
        if initial.above
            && initial.below
            && let Err(error) =
                backend
                    .property_ops()
                    .set_net_wm_state_flag(win, NetWmState::Below, false)
        {
            warn!("[manage] could not clear conflicting EWMH Below state for {win:?}: {error}");
        }
        let desktop_left = self.desktop_left_edge();
        let server_geometry_fully_left = x11_geometry_fully_left_of_desktop(*geom, desktop_left);
        let restore_candidate = if publicly_minimized || server_geometry_fully_left {
            backend.property_ops().get_minimized_restore_state(win)?
        } else {
            None
        };
        let mut restore_candidate = restore_candidate;
        if publicly_minimized && let Some(state) = restore_candidate.as_mut() {
            if minimized_order_is_safe_to_recover(state.minimized_order) {
                let observed = observe_minimized_order(state.minimized_order);
                debug_assert!(observed);
            } else {
                let advertised = state.minimized_order;
                state.minimized_order =
                    next_minimized_order().ok_or("minimized Dock order space exhausted")?;
                warn!(
                    "[manage] rebasing untrusted minimized order {advertised} to {} for {win:?}",
                    state.minimized_order
                );
            }
        }
        let interrupted_restore =
            !publicly_minimized && server_geometry_fully_left && restore_candidate.is_some();
        let minimized_restore = if publicly_minimized {
            if let Some(state) = restore_candidate {
                client.state.minimized_order = state.minimized_order;
                Some(state)
            } else {
                client.state.minimized_order =
                    next_minimized_order().ok_or("minimized Dock order space exhausted")?;
                None
            }
        } else if interrupted_restore {
            let state = restore_candidate.expect("interrupted restore has a snapshot");
            // The previous process published NormalState and then died before
            // it could move the real window out of the hidden parking slot.
            // Recover semantic placement, but do not resurrect a Dock item.
            client.state.minimized_order = 0;
            Some(state)
        } else {
            // A stale private property is never authoritative for a Normal
            // on-screen client. A Normal client still fully parked is handled
            // above as a crash-interrupted restore.
            if let Err(error) = backend.property_ops().clear_minimized_restore_state(win) {
                warn!("[manage] could not clear stale restore state for {win:?}: {error}");
            }
            None
        };
        if client.state.is_hidden
            && let Err(error) =
                backend
                    .property_ops()
                    .set_net_wm_state_flag(win, NetWmState::Hidden, true)
        {
            warn!("[manage] could not normalize minimized EWMH state for {win:?}: {error}");
        }

        let client_key = self.insert_client(client);
        self.manage_regular_client(
            backend,
            client_key,
            minimized_restore,
            interrupted_restore,
            initial_maximize,
        )?;

        // A pending scratchpad is an exact process identity, not a global
        // "next window" flag. Status bars returned above without consuming
        // anything, and all fallible regular-client setup has completed before
        // the registry entry is committed here.
        let claimed_scratchpad_name = self
            .state
            .clients
            .get(client_key)
            .and_then(|client| client.pid)
            .and_then(|pid| self.claim_pending_scratchpad(pid, std::time::Instant::now()));
        if claimed_scratchpad_name.is_none()
            && self
                .state
                .clients
                .get(client_key)
                .is_some_and(|client| client.pid.is_none())
            && !self.scratchpad_pending.is_empty()
        {
            debug!(
                "[scratchpad-pending] managed window {win:?} has no PID; pending names remain unconsumed"
            );
        }

        // Broadcast window/new event
        let new_event_data = self
            .state
            .clients
            .get(client_key)
            .map(|c| (c.win.raw(), c.name.clone(), c.class.clone()));
        if let Some((id, name, class)) = new_event_data {
            self.broadcast_ipc_event(
                "window/new",
                serde_json::json!({
                    "id": id, "name": name, "class": class,
                }),
            );
        }
        if let Some(mk) = self.state.clients.get(client_key).and_then(|c| c.mon) {
            self.broadcast_monitor_bar_ipc(backend, mk);
        }

        // Appear animation for new windows
        {
            // Check if this is a scratchpad before starting default animation
            let is_scratchpad = claimed_scratchpad_name.is_some();

            // Persistent desktop surfaces have their final placement from
            // the first frame. Animating them also misaligns their controls.
            let skip_appear = self
                .state
                .clients
                .get(client_key)
                .is_some_and(|client| client.state.is_hidden || client.state.is_desktop);
            if cfg.animation_enabled() && !is_scratchpad && !skip_appear {
                if let Some(client) = self.state.clients.get(client_key) {
                    let target = Rect::new(
                        client.geometry.x,
                        client.geometry.y,
                        client.geometry.w,
                        client.geometry.h,
                    );
                    let skip_wayland_dialog_probe = (client.state.initial_native_dialog_pending
                        && self.parent_client_of(backend, client_key).is_some())
                        || (get_backend_family() == BackendFamily::Wayland
                            && target.w == 800
                            && target.h == 600
                            && backend
                                .property_ops()
                                .get_window_types(client.win)
                                .contains(&WindowType::Dialog));
                    if skip_wayland_dialog_probe {
                        info!(
                            "[manage] skip appear animation for provisional Wayland dialog {:?}",
                            client.win
                        );
                    } else {
                        // Start from 85% scale centered on target
                        let sw = (target.w as f32 * 0.85) as i32;
                        let sh = (target.h as f32 * 0.85) as i32;
                        let sx = target.x + (target.w - sw) / 2;
                        let sy = target.y + (target.h - sh) / 2;
                        let from = Rect::new(sx, sy, sw, sh);
                        self.animations.start(
                            client_key,
                            from,
                            target,
                            cfg.animation_duration(),
                            cfg.animation_easing(),
                            AnimationKind::Appear,
                        );
                    }
                }
            }
        }

        // Detect named scratchpad window
        if let Some(sp_name) = claimed_scratchpad_name {
            self.scratchpads.insert(sp_name.clone(), client_key);
            info!(
                "[manage] detected scratchpad '{}' client {:?}",
                sp_name, client_key
            );
            let mon_key = self.state.clients.get(client_key).and_then(|c| c.mon);
            if let Some(client) = self.state.clients.get_mut(client_key) {
                client.state.is_floating = true;
            }
            if let Some(mk) = mon_key {
                if let Some(area) = self.monitor_work_area(mk) {
                    let rect = self.scratchpad_reveal_rect(client_key, area);
                    let (x, y, w, h) = (rect.x, rect.y, rect.w, rect.h);

                    // Suppress animation during resize to set target position
                    let suppress_flag = self.suppress_layout_animation;
                    self.suppress_layout_animation = true;
                    self.resize_client(backend, client_key, x, y, w, h, false);
                    self.suppress_layout_animation = suppress_flag;
                }
                let _ = self.focus(backend, Some(client_key));
                self.arrange(backend, Some(mk));

                self.start_scratchpad_slide(backend, client_key, true, None);
            }
        }

        Ok(())
    }

    pub(crate) fn setup_client_window(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let structurally_borderless = self.is_popup_like(backend, client_key)
            || self.state.clients.get(client_key).is_some_and(|client| {
                let types = backend.property_ops().get_window_types(client.win);
                types.contains(&WindowType::Dock) || types.contains(&WindowType::Desktop)
            });
        if structurally_borderless {
            if let Some(client) = self.state.clients.get_mut(client_key) {
                client.geometry.border_w = 0;
            }
            self.update_client_decoration(backend, client_key, false)?;

            self.configure_client(backend, client_key)?;
            if let Some(client) = self.state.clients.get(client_key) {
                self.setclientstate(
                    backend,
                    client.win,
                    i64::from(wm_state_for_minimized(client.state.is_hidden)),
                )?;
            }
            return Ok(());
        }

        let win = if let Some(client) = self.state.clients.get(client_key) {
            client.win
        } else {
            return Err("Client not found".into());
        };

        debug!("Setting up window {:?}", win);

        if let Some(client) = self.state.clients.get_mut(client_key) {
            client.geometry.border_w = if client.state.no_decorations {
                0
            } else {
                CONFIG.load().border_px() as i32
            };
        }

        self.update_client_decoration(backend, client_key, true)?;

        self.configure_client(backend, client_key)?;

        // When the compositor is NOT active, temporarily move the window
        // off-screen to avoid visual flicker before arrange() positions it.
        // With the compositor, rendering is done via TFP from the off-screen
        // pixmap, so the actual X11 position must stay correct for input
        // event delivery. An adopted Iconic client is already parked at the
        // safe left-hand coordinate and must never receive the ordinary
        // positive setup offset, which can cross back onto a real output.
        let keep_iconic_offscreen = self
            .state
            .clients
            .get(client_key)
            .is_some_and(|client| client.state.is_hidden);
        if !backend.has_compositor() && !keep_iconic_offscreen {
            let desktop_left = self.desktop_left_edge();
            let (x, y, w, h) = if let Some(client) = self.state.clients.get(client_key) {
                // Derive the staging slot from the complete desktop instead
                // of adding two root widths to an untrusted client x. The old
                // expression could overflow i32 and a stale `s_w` after an
                // output change did not prove the client was actually outside
                // every monitor. Reuse the same saturating left-hand parking
                // contract as hidden clients, without setting a semantic
                // hidden marker on this visible client.
                let offscreen_x =
                    hidden_x_left_of_desktop(desktop_left, client.total_width().max(1));
                (
                    offscreen_x,
                    client.geometry.y,
                    client.geometry.w,
                    client.geometry.h,
                )
            } else {
                return Err("Client not found".into());
            };
            let changes = WindowChanges {
                x: Some(x),
                y: Some(y),
                width: Some(w as u32),
                height: Some(h as u32),
                ..Default::default()
            };
            backend.window_ops().apply_window_changes(win, changes)?;
        }

        if let Some(client) = self.state.clients.get(client_key) {
            self.setclientstate(
                backend,
                client.win,
                i64::from(wm_state_for_minimized(client.state.is_hidden)),
            )?;
        }

        Ok(())
    }

    pub(crate) fn parent_client_of(
        &self,
        backend: &mut dyn Backend,
        child_key: ClientKey,
    ) -> Option<ClientKey> {
        let child_win = self.state.clients.get(child_key).map(|c| c.win)?;
        let parent_win = self.get_transient_for(backend, child_win)?;
        self.wintoclient(parent_win)
    }

    pub(crate) fn handle_new_client_focus(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (client_win, client_mon_key, never_focus) =
            if let Some(c) = self.state.clients.get(client_key) {
                (c.win, c.mon, c.state.never_focus)
            } else {
                return Err("Client not found".into());
            };
        // Input=False alone does not mean "never focus": an ICCCM globally
        // active client (Wine's default) lists WM_TAKE_FOCUS and takes focus
        // through it. Only a true No Input client stays unfocused on map.
        let is_never_focus = never_focus
            && !backend
                .window_ops()
                .supports_take_focus(client_win)
                .unwrap_or(false);
        let current_sel = self.get_selected_client_key();
        let current_sel_mon = self.state.sel_mon;
        if self.is_popup_like(backend, client_key) {
            let parent_key_opt = self.parent_client_of(backend, client_key);
            let sibling = parent_key_opt
                .and_then(|pk| self.state.clients.get(pk))
                .map(|pc| pc.win);
            let changes = WindowChanges {
                sibling: sibling,
                stack_mode: Some(StackMode::Above),
                ..Default::default()
            };
            backend
                .window_ops()
                .apply_window_changes(client_win, changes)?;

            let should_focus_this = if let Some(c) = self.state.clients.get(client_key) {
                if is_never_focus {
                    false
                } else {
                    let types = backend.property_ops().get_window_types(c.win);
                    // A transient parent associates the popup with a client;
                    // it does not make a tooltip/notification an activation
                    // request. Dialogs and other interactive popups still focus.
                    let is_no_auto_focus = types.contains(&WindowType::Tooltip)
                        || types.contains(&WindowType::Notification)
                        || types.contains(&WindowType::Dnd)
                        || types.contains(&WindowType::Combo);
                    !is_no_auto_focus
                }
            } else {
                false
            };

            if should_focus_this {
                self.focus(backend, Some(client_key))?;
            } else {
                // Preserve the actual selection. Focusing a background parent
                // first can briefly redirect keyboard input before FocusIn
                // reconciliation restores the selected client. Use the full
                // focus path so its stack reorder also restores monitor.sel.
                if let Some(prev_sel) = current_sel {
                    let _ = self.focus(backend, Some(prev_sel));
                } else {
                    let _ = self.set_root_focus(backend);
                }
            }

            // Update last_stacking so the compositor scene includes this popup.
            // Without this, the compositor overlay hides newly mapped dialogs.
            if let Some(mon_key) = client_mon_key {
                let _ = self.restack(backend, Some(mon_key));
            }

            return Ok(());
        }
        let is_on_selected_monitor = client_mon_key.is_some() && client_mon_key == current_sel_mon;
        if is_on_selected_monitor {
            if let Some(mon_key) = client_mon_key {
                if let Some(monitor) = self.state.monitors.get_mut(mon_key) {
                    monitor.sel = Some(client_key);
                }
                self.arrange(backend, Some(mon_key));
            }

            if !is_never_focus {
                if let Some(prev_sel) = current_sel {
                    if prev_sel != client_key {
                        self.unfocus_client(backend, prev_sel, false)?;
                    }
                }
                self.focus(backend, Some(client_key))?;
            } else {
                if let Some(prev_sel) = current_sel {
                    let _ = self.focus(backend, Some(prev_sel));
                } else {
                    let _ = self.set_root_focus(backend);
                }
            }
            return Ok(());
        }

        if let Some(target_mon_key) = client_mon_key {
            if let Some(monitor) = self.state.monitors.get_mut(target_mon_key) {
                monitor.sel = Some(client_key);
            }
            self.arrange(backend, Some(target_mon_key));
        }

        if CONFIG.load().behavior().focus_follows_new_window && !is_never_focus {
            if let Some(target_mon_key) = client_mon_key {
                self.switch_to_monitor(backend, target_mon_key)?;
                self.focus(backend, Some(client_key))?;
            }
        } else {
            if let Some(prev_sel) = current_sel {
                let _ = self.focus(backend, Some(prev_sel));
            } else {
                let _ = self.set_root_focus(backend);
            }
        }

        Ok(())
    }

    pub(crate) fn grabbuttons(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
        focused: bool,
    ) {
        let win = if let Some(c) = self.state.clients.get(client_key) {
            c.win
        } else {
            return;
        };
        let _ = backend.window_ops().ungrab_all_buttons(win);

        if focused {
            let buttons = crate::config::CONFIG.load().get_buttons();
            let modifiers_combinations = [
                Mods::NONE,
                Mods::CAPS,
                Mods::NUMLOCK,
                Mods::CAPS | Mods::NUMLOCK,
            ];
            for btn_conf in buttons {
                if btn_conf.click_type == WMClickType::ClickClientWin {
                    let clean_conf_mask = btn_conf.mask
                        & (Mods::SHIFT
                            | Mods::CONTROL
                            | Mods::ALT
                            | Mods::SUPER
                            | Mods::MOD2
                            | Mods::MOD3
                            | Mods::MOD5);
                    for &lock_state in &modifiers_combinations {
                        let final_mask = clean_conf_mask | lock_state;
                        let _ = backend.window_ops().grab_button(
                            win,
                            btn_conf.button.to_u8(),
                            (EventMaskBits::BUTTON_PRESS | EventMaskBits::BUTTON_RELEASE).bits(),
                            final_mask,
                        );
                    }
                }
            }
        } else {
            log::debug!(
                "[grabbuttons] Setting grab_button_any_anymod on unfocused window {:?}",
                win
            );
            let _ = backend.window_ops().grab_button_any_anymod(
                win,
                (EventMaskBits::BUTTON_PRESS | EventMaskBits::BUTTON_RELEASE).bits(),
            );
        }
    }

    pub(crate) fn manage_regular_client(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
        minimized_restore: Option<MinimizedRestoreState>,
        interrupted_restore: bool,
        initial_maximize: MaximizeAxes,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let initially_minimized = self
            .state
            .clients
            .get(client_key)
            .is_some_and(|client| client.state.is_hidden);
        let placed_by_memory = self.handle_transient_for(backend, client_key)?;

        if let Some(state) = minimized_restore {
            self.apply_minimized_restore_before_adjust(client_key, state);
            if interrupted_restore && let Some(client) = self.state.clients.get_mut(client_key) {
                client.state.minimized_order = 0;
            }
        }

        // Exact one-exec placement overrides normal new-window rules and the
        // legacy minimized snapshot's enumeration-based monitor number.
        let placed_by_restart = self.restore_restart_client(backend, client_key)?;
        self.adjust_client_position(backend, client_key);
        if !placed_by_restart
            && minimized_restore.is_none()
            && !initially_minimized
            && !initial_maximize.any()
        {
            if matches!(self.runtime_backend.as_str(), "x11rb" | "xcb") {
                self.place_new_x11_parent_dialog(backend, client_key);
            } else if self.runtime_backend.starts_with("wayland")
                && let Some(client) = self.state.clients.get_mut(client_key)
            {
                client.state.initial_native_dialog_pending = true;
            }
        }
        if initially_minimized
            || (placed_by_restart && self.restart_client_off_view(backend, client_key))
        {
            // An off-view restored window is already mapped on X11. Keep its
            // first configure parked without inventing an EWMH Hidden state.
            self.stage_initially_minimized_geometry(client_key);
        }

        // Decoration hints are client-owned and may already be present before
        // the first MapRequest. Adopt them before setup configures the native
        // X11 border; doing it after MapWindow exposes one framed flash for
        // CSD/Motif-borderless clients when no compositor is available to
        // mask the transition.
        self.apply_motif_hints(backend, client_key);
        self.apply_gtk_frame_extents(backend, client_key);
        self.setup_client_window(backend, client_key)?;

        self.updatewindowtype(backend, client_key);
        self.updatesizehints(backend, client_key)?;
        self.float_if_fixed_size(client_key);
        if let Some(state) = minimized_restore {
            self.apply_minimized_restore_after_window_type(client_key, state);
        }
        // Visible hand-float across seamless X11 exec: adopt `_JWM_FLOATING_V1`
        // only when the client is still tiled (rules / Dialog / fixed-size /
        // transient / minimized restore already floated it).
        self.adopt_floating_restore_if_tiled(backend, client_key);
        if initial_maximize.any() {
            // Adopt pre-set maximize atoms now that floating, fullscreen, PiP
            // and the minimized placement are final. A window the policy
            // refuses (tiled, fixed-size) gets its atoms cleared by the
            // transaction's republish. The adopted geometry is where the
            // window starts, not a move, so it must not animate. A restart
            // snapshot's floating rect is the exact pre-maximize rect of a
            // floating window. A visible maximized window's private
            // `_JWM_MAXIMIZE_RESTORE_V1` fills the same restore_hint when no
            // minimized snapshot carried one; its `promoted` flag re-promotes
            // under a tiling layout so layout membership survives seamless
            // exec (plain Adopt still refuses a plain tiled maximize).
            let win = self.state.clients.get(client_key).map(|client| client.win);
            let maximize_restore = win.and_then(|win| {
                backend
                    .property_ops()
                    .get_maximize_restore_state(win)
                    .ok()
                    .flatten()
            });
            let restore_hint = minimized_restore
                .and_then(|state| state.floating_rect)
                .map(|rect| Rect::new(rect.x, rect.y, rect.w, rect.h))
                .or_else(|| {
                    maximize_restore.map(|state| {
                        Rect::new(
                            state.restore_rect.x,
                            state.restore_rect.y,
                            state.restore_rect.w,
                            state.restore_rect.h,
                        )
                    })
                });
            let promoted = maximize_restore.is_some_and(|state| state.promoted);
            let suppress_flag = self.suppress_layout_animation;
            self.suppress_layout_animation = true;
            let adopted = self.adopt_client_maximized(
                backend,
                client_key,
                initial_maximize,
                restore_hint,
                promoted,
            );
            self.suppress_layout_animation = suppress_flag;
            if let Err(error) = adopted {
                let win = self.state.clients.get(client_key).map(|client| client.win);
                warn!("[manage] could not adopt initial maximize state for {win:?}: {error}");
            }
        }
        if minimized_restore.is_some()
            && let Some(win) = self
                .state
                .clients
                .get(client_key)
                .and_then(|client| client.state.is_pip.then_some(client.win))
        {
            if let Err(error) =
                backend
                    .property_ops()
                    .set_net_wm_state_flag(win, NetWmState::Sticky, true)
            {
                warn!(
                    "[manage] could not normalize restored PiP Sticky state for {win:?}: {error}"
                );
            }
            // PiP is a semantic compositor style, not an X11 property the
            // freshly started compositor can rediscover. Replay it before the
            // minimized visual is adopted so both the Dock thumbnail and its
            // reverse transition retain the PiP presentation.
            backend.compositor_set_window_pip(win, true);
        }
        if initially_minimized
            && let Err(error) = self.persist_minimized_restore_state(backend, client_key)
        {
            // Legacy Iconic/EWMH-Hidden clients have no private snapshot, and
            // valid snapshots can need topology/rule normalization during
            // adoption. Their adoption must still succeed if this best-effort
            // self-heal cannot be written.
            let win = self.state.clients.get(client_key).map(|client| client.win);
            warn!("[manage] could not normalize minimized restore state for {win:?}: {error}");
        }
        if interrupted_restore {
            let win = self.state.clients.get(client_key).map(|client| client.win);
            if let Some(win) = win
                && let Err(error) = backend.property_ops().clear_minimized_restore_state(win)
            {
                // The window has already been configured at its semantic
                // NormalState placement. Leaving the marker behind is safe:
                // the next startup sees it on-screen and treats it as stale.
                warn!("[manage] could not clear interrupted-restore state for {win:?}: {error}");
            }
        }
        self.updatewmhints(backend, client_key);
        self.set_initial_frame_extents(backend, client_key);
        self.set_initial_allowed_actions(backend, client_key);
        self.read_sync_counter(backend, client_key);

        // The first time the window enters the monitor list. Floating it
        // above (Dialog type, fixed size, fullscreen, a restore snapshot, an
        // adopted maximize) only flipped `is_floating`: the regroup leaves
        // an unattached client alone, so this attach lists it once, in its
        // group.
        self.attach_new_client(client_key);
        self.attachstack(client_key);

        self.register_client_events(backend, client_key)?;
        if backend.capabilities().supports_client_list
            && let Some(win) = self.state.clients.get(client_key).map(|client| client.win)
        {
            // The first X11 title read precedes PropertyNotify subscription.
            // Refresh the cache now so a title set during setup is published
            // with the newly managed window.
            let title = self.fetch_window_title(backend, win);
            if let Some(client) = self.state.clients.get_mut(client_key) {
                client.name = title;
            }
        }
        self.grabbuttons(backend, client_key, false);

        let requires_x11_hidden_mapping_barrier =
            initially_minimized && backend.capabilities().supports_client_list;
        let already_mapped = match self.state.clients.get(client_key) {
            Some(client) => match backend.window_ops().get_window_attributes(client.win) {
                Ok(attributes) => attributes.map_state_viewable,
                Err(error) if requires_x11_hidden_mapping_barrier => return Err(error.into()),
                Err(_) => false,
            },
            None => false,
        };
        if !already_mapped {
            // A root-child Iconic window can carry an on-screen server
            // rectangle while physically unmapped. Configure it to the
            // current desktop-left parking slot and read the geometry back
            // before MapWindow: mapping first would expose one real frame if
            // the setup ConfigureWindow was lost or ignored.
            if requires_x11_hidden_mapping_barrier {
                self.retry_x11_minimized_client_park(backend, client_key)?;
            }
            self.map_client_window(backend, client_key)?;
        }
        if requires_x11_hidden_mapping_barrier {
            // These two synchronous replies deliberately follow MapWindow in
            // this order. Besides proving that the map completed, they keep
            // compositor capture behind a server-observed, still-parked
            // geometry. A failure leaves the client mapped at the pre-map
            // verified parking coordinate and admits no snapshot/iconify.
            self.verify_initially_minimized_x11_mapping(backend, client_key)?;
        }

        self.update_net_client_list(backend)?;

        let initial_minimized = self.state.clients.get(client_key).and_then(|client| {
            client.state.is_hidden.then_some((
                client.win,
                StatusBarBuilder::is_minimized_dock_eligible(client),
            ))
        });
        if let Some((win, dock_eligible)) = initial_minimized {
            // Reconcile compositor ownership before arrange moves the real
            // client back to JWM's hidden position. Eligible clients mirror
            // normal minimize ordering without letting a restarted iconic
            // client steal focus.
            if dock_eligible {
                backend.compositor_set_window_minimized(win, true);
            } else {
                // Rules and window-type adoption run before this point. A
                // hidden Dock/SKIP_TASKBAR/swallowed implementation surface
                // must not create a compositor-owned thumbnail that no bar
                // can ever address. An explicit withdrawal also removes a
                // stale target left by an earlier incarnation of this id.
                backend.compositor_set_window_dock_geometry(win, None);
            }
            let monitor = self
                .state
                .clients
                .get(client_key)
                .and_then(|client| client.mon);
            let monitor_num = monitor
                .and_then(|key| self.state.monitors.get(key))
                .map(|monitor| monitor.num);
            self.arrange(backend, monitor);
            self.mark_bar_update_needed_if_visible(monitor_num);
            if dock_eligible
                && let Err(error) = self.request_iconify_for_hidden_dock_client(backend, client_key)
            {
                // Mapping, semantic Hidden state, the restart snapshot and
                // compositor capture are already committed. Admission may be
                // retried by a repeated minimize while this safely parked
                // fallback remains managed.
                warn!("[manage] could not iconify adopted client {win:?}: {error}");
            }
        } else if placed_by_restart || self.state.clients[client_key].state.is_desktop {
            // Neither restart adoption nor mapping a desktop surface should
            // change focus or replace the selection on another output.
            let monitor = self
                .state
                .clients
                .get(client_key)
                .and_then(|client| client.mon);
            self.arrange(backend, monitor);
        } else if placed_by_memory
            && minimized_restore.is_none()
            && !self.shares_focused_view(client_key)
        {
            // The memory sent this window to another monitor or tag than
            // the focused one. It must not pull focus or the view away.
            // (A restart snapshot overriding the memory takes the normal
            // path, as does a window that landed in the current view.)
            self.settle_remembered_placement_elsewhere(backend, client_key)?;
        } else {
            self.handle_new_client_focus(backend, client_key)?;
        }

        self.suppress_mouse_focus_until =
            Some(std::time::Instant::now() + std::time::Duration::from_millis(300));

        self.try_swallow(backend, client_key);

        Ok(())
    }

    fn apply_minimized_restore_before_adjust(
        &mut self,
        client_key: ClientKey,
        state: MinimizedRestoreState,
    ) {
        let restored_monitor = self.get_monitor_by_id(state.monitor_num);
        let tagmask = CONFIG.load().tagmask();
        if let Some(client) = self.state.clients.get_mut(client_key) {
            if restored_monitor.is_some() {
                client.mon = restored_monitor;
            }
            client.state.tags = state.tags & tagmask;
            client.state.is_floating |= state.is_floating || state.is_pip;
            client.state.is_drag_floating = state.is_drag_floating;
            client.state.is_pip = state.is_pip;
            client.state.pip_restore_sticky = state.pip_restore_sticky;
            client.state.old_state = state.old_state;
            if state.is_pip {
                client.state.is_sticky = true;
            }
            client.state.minimized_order = state.minimized_order;
            client.geometry.x = state.visible_rect.x;
            client.geometry.y = state.visible_rect.y;
            client.geometry.w = state.visible_rect.w;
            client.geometry.h = state.visible_rect.h;
            if let Some(rect) = state.floating_rect {
                client.geometry.floating_x = rect.x;
                client.geometry.floating_y = rect.y;
                client.geometry.floating_w = rect.w;
                client.geometry.floating_h = rect.h;
            }
        }
    }

    fn apply_minimized_restore_after_window_type(
        &mut self,
        client_key: ClientKey,
        state: MinimizedRestoreState,
    ) {
        let was_floating = self
            .state
            .clients
            .get(client_key)
            .is_some_and(|client| client.state.is_floating);
        if let Some(client) = self.state.clients.get_mut(client_key) {
            // A standardized fullscreen property wins if an older process
            // left a PiP snapshot behind. `updatewindowtype` has already
            // entered fullscreen through the centralized mode transition, so
            // do not resurrect PiP and make both temporary modes own the same
            // restore slots again.
            let restore_pip = state.is_pip && !client.state.is_fullscreen;
            client.state.is_floating |= state.is_floating || restore_pip;
            client.state.is_drag_floating = state.is_drag_floating;
            client.state.is_pip = restore_pip;
            client.state.pip_restore_sticky = if restore_pip {
                state.pip_restore_sticky
            } else {
                false
            };
            // A snapshot taken in fullscreen carries the resting state in
            // `old_state`; re-entering fullscreen from the atom recorded the
            // snapshot's fullscreen `is_floating` there instead. A PiP
            // snapshot that became fullscreen keeps what leaving PiP restored.
            if !client.state.is_fullscreen || state.fullscreen_restore_rect.is_some() {
                client.state.old_state = state.old_state;
            }
            if restore_pip {
                client.state.is_sticky = true;
            }
            if let Some(rect) = state.floating_rect {
                client.geometry.floating_x = rect.x;
                client.geometry.floating_y = rect.y;
                client.geometry.floating_w = rect.w;
                client.geometry.floating_h = rect.h;
            }
            if client.state.is_fullscreen
                && let Some(rect) = state.fullscreen_restore_rect
            {
                client.geometry.old_x = rect.x;
                client.geometry.old_y = rect.y;
                client.geometry.old_w = rect.w;
                client.geometry.old_h = rect.h;
            }
        }
        let is_floating = self
            .state
            .clients
            .get(client_key)
            .is_some_and(|client| client.state.is_floating);
        if is_floating != was_floating {
            self.reorder_client_in_monitor_groups(client_key);
        }
    }

    /// Re-admit a visible hand-float from `_JWM_FLOATING_V1` across seamless
    /// X11 exec. Only applies when the client is still tiled after rules,
    /// window type, fixed-size float and minimized restore; those paths own
    /// floating for dialogs / transients / fixed-size windows on their own.
    fn adopt_floating_restore_if_tiled(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) {
        let Some(client) = self.state.clients.get(client_key) else {
            return;
        };
        if client.state.is_floating {
            return;
        }
        let win = client.win;
        let Some(state) = backend
            .property_ops()
            .get_floating_restore_state(win)
            .ok()
            .flatten()
        else {
            return;
        };
        let rect = state.floating_rect;
        let rect = self.restart_floating_restore_rect(
            backend,
            client_key,
            Rect::new(rect.x, rect.y, rect.w, rect.h),
        );
        let restart_parked = self.restart_client_off_view(backend, client_key);
        let desktop_left = self.desktop_left_edge();
        if let Some(client) = self.state.clients.get_mut(client_key) {
            client.state.is_floating = true;
            client.state.is_drag_floating = false;
            client.geometry.floating_x = rect.x;
            client.geometry.floating_y = rect.y;
            client.geometry.floating_w = rect.w;
            client.geometry.floating_h = rect.h;
            client.geometry.x = rect.x;
            client.geometry.y = rect.y;
            client.geometry.w = rect.w;
            client.geometry.h = rect.h;
            if restart_parked {
                // The exact floating property supersedes setup's provisional
                // clamped restore rectangle. Keep input parked until view.
                client.geometry.hidden_restore_rect =
                    Some(Rect::new(rect.x, rect.y, rect.w, rect.h));
                let hidden_x = hidden_x_left_of_desktop(desktop_left, client.total_width());
                client.geometry.x = hidden_x;
                client.geometry.hidden_x = Some(hidden_x);
            }
        }
        // Same regroup togglefloating uses; a no-op before attach_new_client.
        self.reorder_client_in_monitor_groups(client_key);
    }

    /// Preserve a visible restore target while keeping an adopted Iconic
    /// client's real/input geometry outside the complete desktop throughout
    /// setup and mapping. `adjust_client_position` has already calculated the
    /// best current-monitor placement; this records that result in the
    /// dedicated hidden restore slot without configuring the client there
    /// before Dock reconstruction.
    fn stage_initially_minimized_geometry(&mut self, client_key: ClientKey) {
        let desktop_left = self.desktop_left_edge();
        let fallback_x = self
            .state
            .clients
            .get(client_key)
            .and_then(|client| client.mon)
            .and_then(|monitor| self.monitor_work_area(monitor))
            .map_or(desktop_left, |area| area.x);

        if let Some(client) = self.state.clients.get_mut(client_key) {
            let total_width = client.total_width().max(1);
            let restore_x = if client.geometry.x.saturating_add(total_width) <= desktop_left {
                fallback_x
            } else {
                client.geometry.x
            };
            let hidden_x = hidden_x_left_of_desktop(desktop_left, total_width);
            let restore = Rect::new(
                restore_x,
                client.geometry.y,
                client.geometry.w,
                client.geometry.h,
            );
            stage_hidden_geometry(&mut client.geometry, restore, hidden_x);
            if client.state.is_floating
                && (client.geometry.floating_w <= 0 || client.geometry.floating_h <= 0)
            {
                client.geometry.floating_x = restore_x;
                client.geometry.floating_y = client.geometry.y;
                client.geometry.floating_w = client.geometry.w;
                client.geometry.floating_h = client.geometry.h;
            }
        }
    }

    fn verify_initially_minimized_x11_mapping(
        &self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let win = self
            .state
            .clients
            .get(client_key)
            .map(|client| client.win)
            .ok_or("client disappeared while verifying initial Iconic mapping")?;
        if !backend
            .window_ops()
            .get_window_attributes(win)?
            .map_state_viewable
        {
            return Err(format!(
                "initially minimized window {win:?} was not viewable after MapWindow"
            )
            .into());
        }
        let geometry = backend.window_ops().get_geometry(win)?;
        if !x11_geometry_fully_left_of_desktop(geometry, self.desktop_left_edge()) {
            return Err(format!(
                "initially minimized window {win:?} left its parking region during MapWindow"
            )
            .into());
        }
        Ok(())
    }

    /// Give a new client its monitor and tags: a transient follows its
    /// parent, anything else starts on the selected monitor, takes the
    /// configured rules, then explicit spawn pins or closed-placement memory.
    /// Returns whether a saved placement moved the client away from the
    /// default, so the caller can preserve the user's focused view.
    pub(crate) fn handle_transient_for(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let win = if let Some(client) = self.state.clients.get(client_key) {
            client.win
        } else {
            return Err("Client not found".into());
        };

        match self.get_transient_for(backend, win) {
            Some(transient_for_win) => {
                if let Some(parent_client_key) = self.wintoclient(transient_for_win) {
                    let (parent_mon, parent_tags) =
                        if let Some(parent) = self.state.clients.get(parent_client_key) {
                            (parent.mon, parent.state.tags)
                        } else {
                            return Err("Parent client not found".into());
                        };

                    if let Some(client) = self.state.clients.get_mut(client_key) {
                        client.mon = parent_mon;
                        client.state.tags = parent_tags;
                        client.state.is_floating = true;
                        warn!(
                            "[handle_transient_for] Client {} is transient for parent",
                            client
                        );
                    }
                } else {
                    debug!("[handle_transient_for] parent client is None, still mark floating");
                    if let Some(client) = self.state.clients.get_mut(client_key) {
                        client.mon = self.state.sel_mon;
                    }
                    self.applyrules_by_key(backend, client_key);
                    // After the rules, which start every window tiled: a
                    // transient floats (docs/window-placement.md, step 1)
                    // even when its parent is not managed, e.g. a dialog of
                    // an override-redirect or not-yet-mapped window.
                    if let Some(client) = self.state.clients.get_mut(client_key) {
                        client.state.is_floating = true;
                    }
                }
                Ok(false)
            }
            None => {
                debug!("no WM_TRANSIENT_FOR property");
                if let Some(client) = self.state.clients.get_mut(client_key) {
                    client.mon = self.state.sel_mon;
                }
                self.applyrules_by_key(backend, client_key);
                Ok(self.adopt_remembered_placement(backend, client_key))
            }
        }
    }

    pub(crate) fn update_class_info(&mut self, backend: &mut dyn Backend, client: &mut WMClient) {
        if let Some((inst, cls)) = self.get_wm_class(backend, client.win) {
            client.instance = inst;
            client.class = cls;
        }
    }

    pub(crate) fn rule_matches(
        &self,
        rule: &WMRule,
        name: &str,
        class: &str,
        instance: &str,
    ) -> bool {
        RuleMatcher::matches(rule, name, class, instance)
    }

    pub(crate) fn apply_single_rule(&mut self, client_key: ClientKey, rule: &WMRule) {
        if let Some(client) = self.state.clients.get_mut(client_key) {
            debug!("[apply_single_rule] Applying rule: {:?}", rule);
            client.state.is_floating = rule.is_floating;
            if rule.tags > 0 {
                client.state.tags |= rule.tags as u32;
            }
            if rule.monitor >= 0 {
                let target_monitor = self
                    .state
                    .monitor_order
                    .iter()
                    .find(|&&mon_key| {
                        if let Some(monitor) = self.state.monitors.get(mon_key) {
                            monitor.num == rule.monitor
                        } else {
                            false
                        }
                    })
                    .copied();
                if let Some(mon_key) = target_monitor {
                    client.mon = Some(mon_key);
                    debug!(
                        "[apply_single_rule] Assigned client to monitor {}",
                        rule.monitor
                    );
                }
            }
            debug!(
                "[apply_single_rule] Applied - floating: {}, tags: {}, monitor: {}",
                client.state.is_floating, client.state.tags, rule.monitor
            );
        }
    }

    pub(crate) fn set_default_tags(&mut self, client_key: ClientKey) {
        if let Some(client) = self.state.clients.get_mut(client_key) {
            let current_tags = client.state.tags & CONFIG.load().tagmask();
            if current_tags > 0 {
                client.state.tags = current_tags;
            } else {
                if let Some(mon_key) = client.mon {
                    if let Some(monitor) = self.state.monitors.get(mon_key) {
                        client.state.tags = monitor.get_active_tags();
                    }
                } else {
                    client.state.tags = 1;
                }
            }
            debug!(
                "[set_default_tags] Set tags to {} for client {:?}",
                client.state.tags, client.win
            );
        }
    }

    pub(crate) fn applyrules_by_key(&mut self, backend: &mut dyn Backend, client_key: ClientKey) {
        let (win, name, mut class, mut instance) =
            if let Some(client) = self.state.clients.get(client_key) {
                (
                    client.win,
                    client.name.clone(),
                    client.class.clone(),
                    client.instance.clone(),
                )
            } else {
                return;
            };
        if class.is_empty() && instance.is_empty() {
            if let Some((inst, cls)) = self.get_wm_class(backend, win) {
                instance = inst;
                class = cls;

                if let Some(client) = self.state.clients.get_mut(client_key) {
                    client.instance.clone_from(&instance);
                    client.class.clone_from(&class);
                }
            }
        }
        debug!(
            "[applyrules_by_key] win: {:?}, name: '{}', instance: '{}', class: '{}'",
            win, name, instance, class
        );
        if let Some(client) = self.state.clients.get_mut(client_key) {
            client.state.is_floating = false;
            client.state.is_drag_floating = false;
        }
        if RuleMatcher::should_auto_float(&name, &class, &instance) {
            if let Some(client) = self.state.clients.get_mut(client_key) {
                client.state.is_floating = true;
            }
            info!("No window info available, setting as floating");
        }
        let mut rule_applied = false;
        for rule in &CONFIG.load().get_rules() {
            if self.rule_matches(rule, &name, &class, &instance) {
                self.apply_single_rule(client_key, rule);
                rule_applied = true;
                break;
            }
        }
        if !rule_applied {
            debug!("No matching rule found, using defaults");
        }
        self.set_default_tags(client_key);
        if let Some(client) = self.state.clients.get(client_key) {
            debug!(
                "Final state - class: '{}', instance: '{}', name: '{}', tags: {}, floating: {}",
                client.class,
                client.instance,
                client.name,
                client.state.tags,
                client.state.is_floating
            );
        }
    }

    pub(crate) fn register_client_events(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let win = if let Some(client) = self.state.clients.get(client_key) {
            client.win
        } else {
            return Err("Client not found".into());
        };

        let mask = (EventMaskBits::ENTER_WINDOW
            | EventMaskBits::FOCUS_CHANGE
            | EventMaskBits::PROPERTY_CHANGE
            | EventMaskBits::STRUCTURE_NOTIFY
            | EventMaskBits::POINTER_MOTION)
            .bits();
        backend.window_ops().change_event_mask(win, mask)?;
        let _ = backend.window_ops().shape_select_input(win);
        if backend.window_ops().get_window_shaped(win) {
            backend.compositor_set_window_shaped(win, true);
        }
        debug!(
            "[register_client_events] Events registered for window {:?}",
            win
        );
        Ok(())
    }

    pub(crate) fn map_client_window(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let win = if let Some(client) = self.state.clients.get(client_key) {
            client.win
        } else {
            return Err("Client not found".into());
        };

        backend.window_ops().map_window(win)?;
        debug!("[map_client_window] Successfully mapped window {:?}", win);
        Ok(())
    }

    pub(crate) fn manage_secondary_statusbar(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
        win: WindowId,
        monitor_id: i32,
    ) -> Result<(), Box<dyn std::error::Error>> {
        info!("Managing secondary bar for monitor {}", monitor_id);

        let mon_key = self.get_monitor_by_id(monitor_id);
        if let Some(client) = self.state.clients.get_mut(client_key) {
            client.mon = mon_key;
            client.state.never_focus = false;
            client.state.is_floating = true;
            client.state.is_dock = true;
            client.state.tags = CONFIG.load().tagmask();
            client.geometry.border_w = 0;
        }

        // Position this bar on its designated monitor
        self.position_secondary_bar_on_monitor(backend, client_key, win, monitor_id)?;

        self.setup_statusbar_window_by_key(backend, client_key)?;

        backend.window_ops().map_window(win)?;
        // A freshly spawned/reconnected bar must receive an authoritative
        // snapshot even if the platform never produces an Expose event. This
        // is what repopulates minimized-window metadata and lets the new bar
        // withdraw/re-report every compositor target after a crash.
        self.mark_bar_update_needed_if_visible(Some(monitor_id));
        Ok(())
    }

    pub(crate) fn position_secondary_bar_on_monitor(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
        win: WindowId,
        monitor_id: i32,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mon_key = match self.get_monitor_by_id(monitor_id) {
            Some(k) => k,
            None => {
                warn!("Monitor {} not found for secondary bar", monitor_id);
                return Ok(());
            }
        };

        let monitor = match self.state.monitors.get(mon_key) {
            Some(m) => m.clone(),
            None => return Ok(()),
        };

        let show_bar = self.monitor_shows_status_bar(mon_key);
        let cfg = CONFIG.load();
        let placement = crate::jwm::bar_geometry::BarGeometry::for_monitor(&monitor, &cfg);
        let desired_strut = if show_bar {
            self.status_bar_strut(&monitor)
        } else {
            [0; 12]
        };
        let target = if show_bar {
            placement.rect
        } else {
            // Park outside the complete desktop, even for left/right bars on
            // vertically stacked outputs or outputs with negative origins.
            Rect::new(
                hidden_x_left_of_desktop(self.desktop_left_edge(), placement.rect.w),
                monitor.geometry.m_y,
                placement.rect.w,
                placement.rect.h,
            )
        };
        let geometry_changed = self.state.clients.get(client_key).is_some_and(|client| {
            (
                client.geometry.x,
                client.geometry.y,
                client.geometry.w,
                client.geometry.h,
            ) != (target.x, target.y, target.w, target.h)
        });
        let strut_changed = self
            .secondary_bars
            .get(&monitor_id)
            .is_none_or(|bar| bar.last_strut != Some(desired_strut));

        // No native configure or compositor redraw for an unchanged layout.
        if geometry_changed {
            let changes = WindowChanges {
                x: Some(target.x),
                y: Some(target.y),
                width: Some(target.w as u32),
                height: Some(target.h as u32),
                ..Default::default()
            };
            backend.window_ops().apply_window_changes(win, changes)?;
            if let Some(client) = self.state.clients.get_mut(client_key) {
                client.geometry.x = target.x;
                client.geometry.y = target.y;
                client.geometry.w = target.w;
                client.geometry.h = target.h;
            }
            if show_bar {
                backend.compositor_force_full_redraw();
            }
        }
        if strut_changed {
            if show_bar && desired_strut[..4].iter().any(|&depth| depth > 0) {
                backend
                    .property_ops()
                    .set_window_strut(win, &desired_strut)?;
            } else {
                self.remove_bar_strut(backend, win)?;
            }
            if let Some(bar) = self.secondary_bars.get_mut(&monitor_id) {
                bar.last_strut = Some(desired_strut);
            }
        }

        Ok(())
    }

    /// Bring `mon_key`'s status-bar window in line with whether it should
    /// occupy the screen. The per-tag `show_bar` flag is only half of that:
    /// a visible fullscreen client (F11) hides the bar without flipping the
    /// preference, just as the fullscreen layout and `togglebar` do by
    /// moving the window. Every path that changes the effective answer
    /// funnels through here; a bar already in place returns without
    /// touching the backend.
    pub(crate) fn sync_secondary_bar_position(
        &mut self,
        backend: &mut dyn Backend,
        mon_key: MonitorKey,
    ) {
        let Some(mon_num) = self.state.monitors.get(mon_key).map(|m| m.num) else {
            return;
        };
        let Some((client_key, win)) = self
            .secondary_bars
            .get(&mon_num)
            .and_then(|bar| bar.client_key.zip(bar.window))
        else {
            return;
        };
        let _ = self.position_secondary_bar_on_monitor(backend, client_key, win, mon_num);
    }

    fn status_bar_strut(&self, monitor: &WMMonitor) -> [u32; 12] {
        let cfg = CONFIG.load();
        let bar = crate::jwm::bar_geometry::BarGeometry::for_monitor(monitor, &cfg);
        let geometry = &monitor.geometry;
        let output = Rect::new(geometry.m_x, geometry.m_y, geometry.m_w, geometry.m_h);
        let bounds = self.state.monitors.values().fold(
            (i64::MAX, i64::MAX, i64::MIN, i64::MIN),
            |(left, top, right, bottom), monitor| {
                let g = &monitor.geometry;
                (
                    left.min(i64::from(g.m_x)),
                    top.min(i64::from(g.m_y)),
                    right.max(i64::from(g.m_x) + i64::from(g.m_w.max(1))),
                    bottom.max(i64::from(g.m_y) + i64::from(g.m_h.max(1))),
                )
            },
        );
        let root = Rect::new(
            bounds.0 as i32,
            bounds.1 as i32,
            (bounds.2 - bounds.0).clamp(1, i64::from(i32::MAX)) as i32,
            (bounds.3 - bounds.1).clamp(1, i64::from(i32::MAX)) as i32,
        );
        crate::jwm::bar_geometry::bar_strut(bar, output, root)
    }

    pub(crate) fn remove_bar_strut(
        &self,
        backend: &mut dyn Backend,
        bar_win: WindowId,
    ) -> Result<(), Box<dyn std::error::Error>> {
        Ok(backend.property_ops().clear_window_strut(bar_win)?)
    }

    pub(crate) fn setup_statusbar_window_by_key(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let win = if let Some(client) = self.state.clients.get(client_key) {
            client.win
        } else {
            return Err("Client not found".into());
        };
        info!(
            "[setup_statusbar_window_by_key] Setting up statusbar window {:?}",
            win
        );

        let mask_bits = (EventMaskBits::STRUCTURE_NOTIFY
            | EventMaskBits::PROPERTY_CHANGE
            | EventMaskBits::ENTER_WINDOW
            | EventMaskBits::FOCUS_CHANGE)
            .bits();
        backend.window_ops().change_event_mask(win, mask_bits)?;
        backend.property_ops().set_window_type_dock(win)?;
        self.configure_client(backend, client_key)?;
        info!(
            "[setup_statusbar_window_by_key] Statusbar window setup completed for {:?}",
            win
        );
        Ok(())
    }

    pub(crate) fn get_monitor_by_id(&self, monitor_id: i32) -> Option<MonitorKey> {
        self.state
            .monitors
            .iter()
            .find(|(_, monitor)| monitor.num == monitor_id)
            .map(|(key, _)| key)
    }

    pub(crate) fn maprequest(
        &mut self,
        backend: &mut dyn Backend,
        window: WindowId,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let window_attr = backend.window_ops().get_window_attributes(window)?;
        if window_attr.override_redirect {
            debug!(
                "Ignoring map request for override_redirect window: {:?}",
                window
            );
            return Ok(());
        }
        if self.wintoclient(window).is_none() {
            let geom = backend.window_ops().get_geometry(window)?;
            self.manage(backend, window, &geom)?;
        } else if backend.capabilities().supports_client_list
            && self
                .wintoclient(window)
                .and_then(|client_key| self.state.clients.get(client_key))
                .is_some_and(|client| client.state.is_hidden)
        {
            // On the X11 backends `WindowCreated` is the bridge's name for a
            // core MapRequest.  A request for an already-managed IconicState
            // client is therefore a deiconify request, not a second manage.
            // This is deliberately defensive rather than a complete ICCCM
            // deiconify transport: JWM keeps minimized clients mapped and
            // off-screen to retain their compositor texture, so an ordinary
            // XMapWindow on such a client is normally a server-side no-op and
            // produces no MapRequest for us to observe.
            // Native Wayland also emits `WindowCreated`, but it deliberately
            // does not advertise the EWMH `_NET_CLIENT_LIST` capability, so a
            // duplicate native lifecycle notification cannot reveal a Dock
            // item accidentally.
            debug!(
                "Restoring already-managed minimized window {:?} after X11 MapRequest",
                window
            );
            let _ = self.reveal_and_focus(backend, window)?;
        } else {
            debug!(
                "Window {:?} is already managed, ignoring map request",
                window
            );
        }
        Ok(())
    }

    pub(crate) fn handle_monitor_switch_by_key(
        &mut self,
        backend: &mut dyn Backend,
        new_monitor_key: Option<MonitorKey>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.switch_monitor_focusing(backend, new_monitor_key, None)
    }

    /// Switch the selected monitor and focus `target` there, or the
    /// monitor's last-focused window when `target` is `None`.
    ///
    /// A pointer crossing onto a window of another monitor names the window
    /// to focus. Focusing the monitor's last window first would hand it the
    /// keyboard for an instant and clear an urgent flag the user never saw.
    pub(crate) fn switch_monitor_focusing(
        &mut self,
        backend: &mut dyn Backend,
        new_monitor_key: Option<MonitorKey>,
        target: Option<ClientKey>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // The one door into the monitor selection — the direction keys, a
        // pointer crossing, an IPC focus. A locked monitor is behind a shade
        // and has no visible window to select, so the selection stays where
        // it is rather than disappearing behind one.
        if new_monitor_key.is_some_and(|key| self.monitor_key_is_locked(key)) {
            return Ok(());
        }

        let current_sel = self.get_selected_client_key();
        let previous_target = new_monitor_key
            .and_then(|key| self.state.monitors.get(key))
            .and_then(|monitor| monitor.sel);
        if let Some(sel_key) = current_sel {
            self.unfocus_client(backend, sel_key, true)?;
        }

        self.state.sel_mon = new_monitor_key;

        self.focus(backend, target)?;

        if let Some(monitor_key) = new_monitor_key {
            if let Some(num) = self
                .state
                .monitors
                .get(monitor_key)
                .map(|monitor| monitor.num)
            {
                debug!("Switched to monitor {num} via mouse motion");
                self.broadcast_ipc_event(
                    "monitor/focus",
                    serde_json::json!({
                        "monitor": num,
                    }),
                );
            }
            self.broadcast_monitor_bar_ipc(backend, monitor_key);
        }

        for client_key in missing_monitor_focus_updates(
            current_sel,
            previous_target,
            self.get_selected_client_key(),
        )
        .into_iter()
        .flatten()
        {
            self.broadcast_window_state_ipc(backend, client_key);
        }

        Ok(())
    }

    pub(crate) fn unmanage(
        &mut self,
        backend: &mut dyn Backend,
        client_key: Option<ClientKey>,
        destroyed: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        debug!("unmanage");
        let client_key = match client_key {
            Some(key) => key,
            None => return Ok(()),
        };

        // A crashed passthrough owner may leave no focusable replacement, or
        // refocusing may fail against another exiting X11 window. Restore the
        // local grabs before any fallible teardown, rather than relying on
        // the focus change at the end of unmanage_regular_client.
        if self.shortcut_passthrough_owner == Some(client_key) {
            self.sync_shortcut_passthrough_focus(backend, None)?;
        }

        let win = if let Some(client) = self.state.clients.get(client_key) {
            client.win
        } else {
            warn!("[unmanage] Client {:?} not found", client_key);
            return Ok(());
        };

        self.clear_ping_state(win);
        self.retire_dock_hover(backend, client_key);
        // Remove any external strut reservation for this window
        self.remove_strut_on_unmanage(backend, win);

        // Broadcast window/close event before removing the client
        let close_event_data = self
            .state
            .clients
            .get(client_key)
            .map(|c| (c.win.raw(), c.name.clone(), c.mon, c.state.is_fullscreen));
        if let Some((id, name, _, _)) = &close_event_data {
            self.broadcast_ipc_event(
                "window/close",
                serde_json::json!({
                    "id": id, "name": name,
                }),
            );
        }

        self.unmanage_regular_client(backend, client_key, destroyed)?;
        // The launcher intentionally keeps its frozen rows. Retire the
        // compositor reference before this window handle can be reused.
        if self.features.system_ui.is_window_switcher()
            || self.features.system_ui.selected_window() == Some(win.raw())
        {
            self.sync_system_ui(backend);
        }
        if let Some((_, _, Some(mon_key), _)) = close_event_data {
            self.broadcast_monitor_bar_ipc(backend, mon_key);
        }
        Ok(())
    }

    pub(crate) fn is_popup_like(&self, backend: &mut dyn Backend, client_key: ClientKey) -> bool {
        let client = if let Some(client) = self.state.clients.get(client_key) {
            client
        } else {
            return false;
        };
        RuleMatcher::is_popup_like(backend, client.win)
    }

    fn new_parent_dialog_anchor(
        &self,
        backend: &mut dyn Backend,
        key: ClientKey,
        width: i32,
        height: i32,
        require_dialog_type: bool,
    ) -> Option<(i32, i32, bool)> {
        let child = self.state.clients.get(key)?;
        let mon = child.mon?;
        let types = backend.property_ops().get_window_types(child.win);
        if (require_dialog_type && !types.contains(&WindowType::Dialog))
            || types.iter().any(|ty| {
                matches!(
                    ty,
                    WindowType::Desktop
                        | WindowType::Dock
                        | WindowType::Notification
                        | WindowType::Tooltip
                        | WindowType::Menu
                        | WindowType::DropdownMenu
                        | WindowType::PopupMenu
                        | WindowType::Combo
                        | WindowType::Dnd
                )
            })
            || backend.property_ops().is_fullscreen(child.win)
        {
            return None;
        }
        let parent_key = self
            .parent_client_of(backend, key)
            .filter(|parent| *parent != key)?;
        let parent = self.state.clients.get(parent_key)?;
        if parent.mon != Some(mon) || parent.state.is_hidden {
            return None;
        }
        let area = self.monitor_work_area(mon)?;
        let parent_rect = Rect::new(
            parent.geometry.x,
            parent.geometry.y,
            parent.total_width(),
            parent.total_height(),
        );
        if !require_dialog_type
            && backend
                .property_ops()
                .is_explicit_native_modeless_dialog(child.win)
            && let Some(position) =
                modeless_parent_dialog_position(&parent_rect, &area, width, height)
        {
            return Some((position.0, position.1, true));
        }
        parent_dialog_position(&parent_rect, &area, width, height).map(|(x, y)| (x, y, false))
    }

    fn place_new_x11_parent_dialog(&mut self, backend: &mut dyn Backend, key: ClientKey) {
        let Some(client) = self.state.clients.get(key) else {
            return;
        };
        if let Some((x, y, _)) = self.new_parent_dialog_anchor(
            backend,
            key,
            client.total_width(),
            client.total_height(),
            true,
        ) && let Some(child) = self.state.clients.get_mut(key)
        {
            child.geometry.x = x;
            child.geometry.y = y;
        }
    }

    /// The backend reports the first real xdg buffer size even if manager
    /// visibility already consumed the generic WindowMapped notification.
    pub(crate) fn place_native_dialog_at_first_commit(
        &mut self,
        backend: &mut dyn Backend,
        win: WindowId,
        width: u32,
        height: u32,
    ) {
        let Some(key) = self.wintoclient(win) else {
            return;
        };
        let Some(child) = self.state.clients.get_mut(key) else {
            return;
        };
        if !std::mem::take(&mut child.state.initial_native_dialog_pending)
            || !child.state.is_floating
            || child.state.is_hidden
            || child.state.is_pip
            || child.state.is_maximize_realized()
        {
            return;
        }
        let Ok(initial) = backend.window_ops().get_geometry(win) else {
            return;
        };
        let border = i32::try_from(initial.border).unwrap_or(i32::MAX);
        let width = i32::try_from(width).unwrap_or(i32::MAX);
        let height = i32::try_from(height).unwrap_or(i32::MAX);
        let border = border.saturating_mul(2);
        let Some((x, y, modeless_side)) = self.new_parent_dialog_anchor(
            backend,
            key,
            width.saturating_add(border),
            height.saturating_add(border),
            // Native xdg parent identity is authoritative; the nested host's
            // generic WindowType can still be Normal.
            false,
        ) else {
            return;
        };
        if let Err(error) = backend.window_ops().set_position(win, x, y) {
            debug!("[dialog placement] unable to place {win:?}: {error}");
            return;
        }
        if let Some(child) = self.state.clients.get_mut(key) {
            child.state.native_dialog_anchor_applied = true;
            child.state.native_modeless_side_placed = modeless_side;
            child.geometry.x = x;
            child.geometry.y = y;
            child.geometry.w = width;
            child.geometry.h = height;
            child.geometry.floating_x = x;
            child.geometry.floating_y = y;
            child.geometry.floating_w = width;
            child.geometry.floating_h = height;
        }
        if self
            .animations
            .active
            .get(&key)
            .is_some_and(|anim| anim.kind == AnimationKind::Appear)
        {
            self.animations.remove(key);
        }
    }

    pub(crate) fn adjust_client_position(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) {
        debug!("[adjust_client_position]");
        let (client_total_width, client_mon_key_opt, win) =
            if let Some(client) = self.state.clients.get(client_key) {
                (client.total_width(), client.mon, client.win)
            } else {
                error!("Client {:?} not found", client_key);
                return;
            };

        // A dock declares screen-edge geometry before MapWindow. Clamping it
        // into the already reserved work area moves it away from its strut and
        // can make geometric fallback reservations count the same edge twice.
        // Window types are authoritative here: initial adoption sets is_dock
        // later, after this placement pass.
        let types = backend.property_ops().get_window_types(win);
        // A desktop widget owns its root position on both X11 paths.
        // Layer-shell also names its output before the first buffer arrives.
        // Assign the right monitor before attachment, without a work-area clamp.
        let layer = backend.property_ops().get_layer_surface_info(win);
        if types.contains(&WindowType::Desktop) || layer.is_some() {
            let layer_output = layer
                .and_then(|info| info.output_origin)
                .and_then(|origin| {
                    self.state.monitor_order.iter().copied().find(|&key| {
                        self.state.monitors.get(key).is_some_and(|monitor| {
                            (monitor.geometry.m_x, monitor.geometry.m_y) == origin
                        })
                    })
                });
            if let Some(output) = layer_output.or_else(|| self.monitor_for_client_drop(client_key))
            {
                self.state.clients[client_key].mon = Some(output);
            }
            return;
        }

        if types.contains(&WindowType::Dock) {
            return;
        }

        // Most popup-like windows (menus/tooltips/etc.) should not be clamped by the WM.
        // Notifications are a special case: if they spawn at monitor y=0 they can end up
        // hidden under the status bar. Dialogs are another special case: apps sometimes
        // position transient dialogs at y=0, and we still want them to respect the monitor
        // workarea (i.e. avoid any top strut / status bar).
        if self.is_popup_like(backend, client_key) {
            let types = backend.property_ops().get_window_types(win);
            let should_clamp =
                types.contains(&WindowType::Notification) || types.contains(&WindowType::Dialog);

            if !should_clamp {
                debug!("is_popup_like (skip position adjustment)");
                return;
            }

            if types.contains(&WindowType::Dialog) {
                debug!("popup-like Dialog (clamp to workarea)");
            }
        }
        let client_mon_key = if let Some(mon_key) = client_mon_key_opt {
            mon_key
        } else {
            error!("Client has no monitor assigned!");
            return;
        };
        let (mon_wx, mon_wy, mon_ww, mon_wh) =
            if let Some(monitor) = self.state.monitors.get(client_mon_key) {
                (
                    monitor.geometry.w_x,
                    monitor.geometry.w_y,
                    monitor.geometry.w_w,
                    monitor.geometry.w_h,
                )
            } else {
                error!("Monitor {:?} not found", client_mon_key);
                return;
            };
        debug!("{:?}", win);
        let (mut client_x, mut client_y, _client_w, _client_h) =
            if let Some(client) = self.state.clients.get(client_key) {
                (
                    client.geometry.x,
                    client.geometry.y,
                    client.geometry.w,
                    client.geometry.h,
                )
            } else {
                return;
            };
        let client_total_height = if let Some(client) = self.state.clients.get(client_key) {
            client.total_height()
        } else {
            return;
        };

        // Windows whose requested geometry covers the full monitor (e.g. screenshot
        // overlays) intentionally want to include areas reserved by struts/status
        // bars.  Skip all workarea clamping so they are not shifted into the
        // workarea.
        if let Some(monitor) = self.state.monitors.get(client_mon_key) {
            let window_rect =
                Rect::new(client_x, client_y, client_total_width, client_total_height);
            let monitor_rect = Rect::new(
                monitor.geometry.m_x,
                monitor.geometry.m_y,
                monitor.geometry.m_w,
                monitor.geometry.m_h,
            );
            if GeometryConstraints::covers_full_monitor(&window_rect, &monitor_rect) {
                debug!(
                    "Window covers full monitor ({}x{} at ({},{})), skipping workarea clamping",
                    client_total_width, client_total_height, client_x, client_y
                );
                return;
            }
        }

        if client_x + client_total_width > mon_wx + mon_ww {
            client_x = mon_wx + mon_ww - client_total_width;
            debug!("Adjusted X to prevent overflow: {}", client_x);
        }
        if client_y + client_total_height > mon_wy + mon_wh {
            client_y = mon_wy + mon_wh - client_total_height;
            debug!("Adjusted Y to prevent overflow: {}", client_y);
        }
        if client_x < mon_wx {
            client_x = mon_wx;
            debug!("Adjusted X to workarea left: {}", client_x);
        }
        if client_y < mon_wy {
            client_y = mon_wy;
            debug!("Adjusted Y to workarea top: {}", client_y);
        }

        // Clamp to workarea by default (so dialogs avoid the status bar strut), and additionally
        // clamp transient dialogs to their parent window bounds so they don't jump across tiled
        // columns (e.g. right tile spawning a dialog at x=0).
        let mut clamp = self
            .monitor_work_area(client_mon_key)
            .unwrap_or(Rect::new(mon_wx, mon_wy, mon_ww, mon_wh));

        let types = backend.property_ops().get_window_types(win);
        let is_dialog = types.contains(&WindowType::Dialog);
        if is_dialog {
            if let Some(parent_key) = self.parent_client_of(backend, client_key) {
                if let Some(parent) = self.state.clients.get(parent_key) {
                    let parent_rect = Rect::new(
                        parent.geometry.x,
                        parent.geometry.y,
                        parent.total_width(),
                        parent.total_height(),
                    );

                    // Intersect clamp rect with parent rect.
                    if let Some(intersection) =
                        GeometryConstraints::rect_intersection(&clamp, &parent_rect)
                    {
                        clamp = intersection;
                        debug!(
                            "Dialog transient clamp: parent=({},{} {}x{}) clamp=({},{} {}x{})",
                            parent_rect.x,
                            parent_rect.y,
                            parent_rect.w,
                            parent_rect.h,
                            clamp.x,
                            clamp.y,
                            clamp.w,
                            clamp.h
                        );
                    } else {
                        warn!(
                            "Skip transient parent clamp because intersection is empty; parent=({},{} {}x{}) clamp=({},{} {}x{})",
                            parent_rect.x,
                            parent_rect.y,
                            parent_rect.w,
                            parent_rect.h,
                            clamp.x,
                            clamp.y,
                            clamp.w,
                            clamp.h
                        );
                    }
                }
            }
        }

        // Clamp to the computed clamp rect (workarea or workarea∩parent).
        GeometryConstraints::clamp_rect_to_boundary(
            &mut client_x,
            &mut client_y,
            client_total_width,
            client_total_height,
            &clamp,
        );

        // Keep within the monitor bounds as a final guard.
        let monitor_bounds = Rect::new(mon_wx, mon_wy, mon_ww, mon_wh);
        GeometryConstraints::clamp_rect_to_boundary(
            &mut client_x,
            &mut client_y,
            client_total_width,
            client_total_height,
            &monitor_bounds,
        );
        if let Some(client) = self.state.clients.get_mut(client_key) {
            client.geometry.x = client_x;
            client.geometry.y = client_y;
            debug!(
                "Final position: ({}, {}) {}x{}",
                client.geometry.x, client.geometry.y, client.geometry.w, client.geometry.h
            );
        }
    }

    pub(crate) fn unmanage_regular_client(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
        destroyed: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.snap_restore_guards.remove(&client_key);
        self.features.snap_returns.remove(&client_key);
        self.remember_scratchpad_size(client_key);
        self.flush_window_preferences(backend, std::time::Instant::now(), true);
        self.animations.remove(client_key);
        // Where this window sat is the best guess for where its application
        // goes next time; capture it while monitor and tags are still bound.
        self.remember_closed_placement(backend, client_key);
        // If this client is swallowing a parent, restore the parent first so
        // it gets remapped before we drop our reference to the swallow link.
        self.try_unswallow(backend, client_key);
        // If this client itself was swallowed, drop the dangling pointer from
        // its swallowing child (the child is still alive).
        let was_swallowed_by: Option<ClientKey> =
            self.state.client_order.iter().copied().find(|&k| {
                self.state.clients.get(k).and_then(|c| c.swallowing) == Some(client_key)
            });
        if let Some(parent_holder) = was_swallowed_by {
            if let Some(c) = self.state.clients.get_mut(parent_holder) {
                c.swallowing = None;
            }
        }
        let win = self.state.clients.get(client_key).map(|c| c.win);
        if let Some(client) = self.state.clients.get(client_key) {
            debug!("[unmanage_regular_client] Removing client {}", client);
        }

        // X11 bridges send WindowUnmapped/WindowDestroyed through compositor
        // retirement before the WM handler; Wayland queues the corresponding
        // dead-surface retirement at its native lifecycle event. Those paths
        // discard the minimized texture/Genie animation. Do not call
        // `compositor_set_window_minimized(false)` here: on X11 that API
        // reimports the window and starts a restore. JWM still owns the Dock
        // target and preview lease, so withdraw those explicitly for both a
        // live withdrawal and a destroyed window.
        self.release_unmanaged_minimized_ownership(backend, client_key);

        // A normal UnmapNotify leaves a live client window that may map again.
        // Hand it back with visible geometry and neutral protocol state before
        // dropping monitor/list ownership. DestroyNotify must not issue any
        // request against the dead surface.
        if !destroyed {
            self.cleanup_window_state(backend, client_key)?;
        }

        self.scratchpads.retain(|_, &mut v| v != client_key);
        let mon_key = self
            .state
            .clients
            .get(client_key)
            .and_then(|client| client.mon);
        if let Some(mon_key) = mon_key {
            self.clear_pertag_references(client_key, mon_key);
        }
        // `detach` re-points the anchors of promoted windows that re-tile in
        // front of this one, so they keep their slot once it is gone.
        self.detach(client_key);
        self.detachstack(client_key);
        if let Some(win) = win {
            self.state.win_to_client.remove(&win);
        }
        self.clear_hidden_client_park_retry(client_key);
        self.state.clients.remove(client_key);
        self.state.client_order.retain(|&k| k != client_key);
        self.state.client_stack_order.retain(|&k| k != client_key);
        self.overview_withdrawn(backend, client_key);
        self.focus(backend, None)?;
        self.update_net_client_list(backend)?;
        if let Some(mon_key) = mon_key {
            self.arrange(backend, Some(mon_key));
        }

        Ok(())
    }

    fn release_unmanaged_minimized_ownership(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) {
        let Some((win, monitor_num)) = self.state.clients.get(client_key).map(|client| {
            let monitor_num = client
                .mon
                .and_then(|monitor| self.state.monitors.get(monitor))
                .map(|monitor| monitor.num);
            (client.win, monitor_num)
        }) else {
            return;
        };

        if let Some((preview_monitor, preview_window)) = self.active_minimized_preview
            && preview_window == win
        {
            self.clear_minimized_preview_for(backend, preview_monitor, Some(preview_window));
        }
        backend.compositor_set_window_dock_geometry(win, None);
        self.mark_bar_update_needed_if_visible(monitor_num);
    }

    pub(crate) fn clear_pertag_references(&mut self, client_key: ClientKey, mon_key: MonitorKey) {
        if let Some(monitor) = self.state.monitors.get_mut(mon_key) {
            monitor.clear_selection_of(client_key);
        }
    }

    pub(crate) fn cleanup_window_state(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let desktop_left = self.desktop_left_edge();
        let monitor_left = self
            .state
            .clients
            .get(client_key)
            .and_then(|client| client.mon)
            .and_then(|monitor| self.state.monitors.get(monitor))
            .map(|monitor| monitor.geometry.w_x)
            .unwrap_or(desktop_left);
        let (win, old_border_w, restored_geometry) =
            if let Some(client) = self.state.clients.get_mut(client_key) {
                let restored_geometry =
                    restore_hidden_geometry(&mut client.geometry, desktop_left, monitor_left);
                client.state.is_hidden = false;
                client.state.minimized_order = 0;
                (client.win, client.geometry.old_border_w, restored_geometry)
            } else {
                return Err("Client not found".into());
            };
        match backend.window_ops().release_client_events(win) {
            Ok(false) => return Ok(()),
            Ok(true) => {}
            Err(e) => warn!("[cleanup_window_state] Failed to clear event mask: {:?}", e),
        }
        let changes = WindowChanges {
            x: restored_geometry.map(|rect| rect.x),
            y: restored_geometry.map(|rect| rect.y),
            width: restored_geometry.map(|rect| rect.w.max(1) as u32),
            height: restored_geometry.map(|rect| rect.h.max(1) as u32),
            border_width: Some(old_border_w as u32),
            ..Default::default()
        };
        let geometry_handoff_succeeded =
            match backend.window_ops().apply_window_changes(win, changes) {
                Ok(()) => true,
                Err(e) => {
                    log::warn!(
                        "[cleanup_window_state] Failed to restore border/geometry: {:?}",
                        e
                    );
                    false
                }
            };
        if let Err(e) = backend.window_ops().ungrab_all_buttons(win) {
            warn!("[cleanup_window_state] Failed to ungrab buttons: {:?}", e);
        }
        if let Err(e) = backend
            .property_ops()
            .set_net_wm_state_flag(win, NetWmState::Hidden, false)
        {
            warn!(
                "[cleanup_window_state] Failed to clear hidden state: {:?}",
                e
            );
        }
        if geometry_handoff_succeeded {
            if let Err(e) = backend.property_ops().clear_minimized_restore_state(win) {
                warn!(
                    "[cleanup_window_state] Failed to clear minimized restore state: {:?}",
                    e
                );
            }
        } else {
            warn!(
                "[cleanup_window_state] Retaining minimized restore state for {:?} after failed geometry handoff",
                win
            );
        }
        if let Err(e) = self.setclientstate(backend, win, i64::from(WITHDRAWN_STATE)) {
            warn!("[cleanup_window_state] Failed to set client state: {:?}", e);
        }

        info!(
            "[cleanup_window_state] Window cleanup completed for {:?}",
            win
        );
        Ok(())
    }

    pub(crate) fn unmapnotify(
        &mut self,
        backend: &mut dyn Backend,
        window: WindowId,
        from_configure: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // info!("[unmapnotify]");
        if let Some(client_key) = self.wintoclient(window) {
            if from_configure {
                debug!("Unmap from configure for window {:?}", window);
                self.converge_configure_unmapped_client(backend, client_key)?;
            } else {
                debug!("Real unmap for window {:?}, unmanaging", window);
                self.unmanage(backend, Some(client_key), false)?;
            }
        } else {
            debug!("Unmap event for unmanaged window: 0{:?}", window);
        }
        Ok(())
    }

    /// Repair an UnmapGravity transition without replaying the semantic
    /// minimize/restore lifecycle. The client remains managed, so Withdrawn
    /// is never a valid resting state: a visible client is checked-mapped back
    /// to Normal, while a hidden client is mapped, re-parked and admitted to
    /// true Iconic ownership again.
    fn converge_configure_unmapped_client(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some((window, is_hidden, original_client_geometry)) = self
            .state
            .clients
            .get(client_key)
            .map(|client| (client.win, client.state.is_hidden, client.geometry.clone()))
        else {
            return Ok(());
        };
        let original_server_geometry =
            backend
                .window_ops()
                .get_geometry(window)
                .unwrap_or(Geometry {
                    x: original_client_geometry.x,
                    y: original_client_geometry.y,
                    w: original_client_geometry.w.max(1) as u32,
                    h: original_client_geometry.h.max(1) as u32,
                    border: original_client_geometry.border_w.max(0) as u32,
                });
        let original_hidden = backend
            .property_ops()
            .has_net_wm_state_flag(window, NetWmState::Hidden)
            .unwrap_or(is_hidden);
        let original_wm_state = backend
            .property_ops()
            .get_wm_state(window)
            .unwrap_or_else(|_| i64::from(wm_state_for_minimized(is_hidden)));

        let converge = (|| -> Result<(), Box<dyn std::error::Error>> {
            // Cancel first so a sent/Iconic generation retains its pin until
            // the checked map is complete. Awaiting owns no physical unmap,
            // but UnmapGravity proves that its mapped invariant also needs an
            // explicit repair.
            backend.compositor_cancel_window_iconify(window)?;
            backend.window_ops().map_window(window)?;
            let attributes = backend.window_ops().get_window_attributes(window)?;
            if !attributes.map_state_viewable {
                return Err(format!(
                    "configure-unmapped client {window:?} was not viewable after checked MapWindow"
                )
                .into());
            }

            if is_hidden {
                self.retry_x11_minimized_client_park(backend, client_key)?;
            }

            // Publish only after the physical state is safe. This is a repair
            // of the existing lifecycle, not a new transition, so it must not
            // call compositor_set_window_minimized, arrange, focus, or Genie.
            self.setclientstate(
                backend,
                window,
                i64::from(wm_state_for_minimized(is_hidden)),
            )?;
            backend
                .property_ops()
                .set_net_wm_state_flag(window, NetWmState::Hidden, is_hidden)?;

            if is_hidden {
                self.request_iconify_for_hidden_dock_client(backend, client_key)?;
            }
            Ok(())
        })();

        if let Err(error) = converge {
            self.rollback_configure_unmapped_client(
                backend,
                client_key,
                &original_client_geometry,
                original_server_geometry,
                original_wm_state,
                original_hidden,
                is_hidden,
            );
            return Err(error);
        }

        Ok(())
    }

    /// Best-effort compensation for every fallible edge in
    /// [`Self::converge_configure_unmapped_client`]. Internal semantic state
    /// never changed; restore the original server/public projection and, for
    /// an already-hidden client, re-arm the existing Iconic incarnation.
    fn rollback_configure_unmapped_client(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
        original_client_geometry: &ClientGeometry,
        original_server_geometry: Geometry,
        original_wm_state: i64,
        original_hidden: bool,
        rearm_iconic: bool,
    ) {
        let Some(window) = self.state.clients.get(client_key).map(|client| client.win) else {
            return;
        };
        if let Some(client) = self.state.clients.get_mut(client_key) {
            client.geometry = original_client_geometry.clone();
        }
        if let Err(error) = backend.window_ops().configure(
            window,
            original_server_geometry.x,
            original_server_geometry.y,
            original_server_geometry.w.max(1),
            original_server_geometry.h.max(1),
            original_server_geometry.border,
        ) {
            warn!(
                "could not restore geometry after configure-unmap recovery failed for {window:?}: {error}"
            );
        }
        if !rearm_iconic {
            let remap = backend.window_ops().map_window(window).and_then(|()| {
                let attributes = backend.window_ops().get_window_attributes(window)?;
                if attributes.map_state_viewable {
                    Ok(())
                } else {
                    Err(crate::backend::error::BackendError::Message(format!(
                        "configure-unmapped client {window:?} remained unmapped during rollback"
                    )))
                }
            });
            if let Err(error) = remap {
                warn!(
                    "could not restore mapped state after configure-unmap recovery failed for {window:?}: {error}"
                );
            }
        }
        if let Err(error) = self.setclientstate(backend, window, original_wm_state) {
            warn!(
                "could not restore WM_STATE after configure-unmap recovery failed for {window:?}: {error}"
            );
        }
        if let Err(error) = backend.property_ops().set_net_wm_state_flag(
            window,
            NetWmState::Hidden,
            original_hidden,
        ) {
            warn!(
                "could not restore EWMH Hidden after configure-unmap recovery failed for {window:?}: {error}"
            );
        }
        if rearm_iconic
            && let Err(error) = self.request_iconify_for_hidden_dock_client(backend, client_key)
        {
            warn!(
                "could not re-arm Iconic ownership after configure-unmap recovery failed for {window:?}: {error}"
            );
        }
    }
}

#[cfg(test)]
mod unmanage_minimized_tests {
    use super::*;
    use crate::backend::api::{
        BackendDiagnostics, Capabilities, CloseResult, ColorAllocator, CompositorAnnotation,
        CompositorBenchmark, CompositorControl, CompositorMedia, CompositorRect,
        CompositorWindowEffects, CompositorWorkspaceEffects, CursorProvider, DisplayControl,
        FloatingRestoreState, InputOps, KeyOps, MaximizeRestoreState, MinimizedRestoreRect,
        MinimizedRestoreState, MotifWmHints, NormalHints, OutputOps, PropertyOps, RenderScheduler,
        RestartProperty, WindowAttributes, WindowHandoffIdentity, WindowOps, WmHints,
    };
    use crate::backend::common_define::Pixel;
    use crate::backend::error::BackendError;
    use crate::backend::wayland_dummy_ops::{
        DummyColorAllocator, DummyCursorProvider, DummyInputOps, DummyKeyOps, DummyOutputOps,
    };
    use std::any::Any;
    use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ProtocolWrite {
        Hidden(bool),
        Above(bool),
        Below(bool),
        WmState(i64),
        Maximized(MaximizeAxes),
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum InitialIconicOperation {
        Configure { x: i32, width: u32 },
        Attributes { viewable: bool },
        AttributesFailed,
        Geometry { x: i32, width: u32 },
        GeometryFailed,
        Map,
        Capture,
        Iconify,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum RestoreAccess {
        Get(WindowId),
        Set(WindowId, MinimizedRestoreState),
        Clear(WindowId),
    }

    #[derive(Default)]
    struct ClientPropertyOps {
        layer_info: Option<crate::backend::api::LayerSurfaceInfo>,
        title: Arc<Mutex<String>>,
        test_struts:
            Arc<Mutex<std::collections::HashMap<WindowId, crate::backend::api::StrutPartial>>>,
        restart_properties: Mutex<Vec<(WindowId, RestartProperty, Vec<u8>)>>,
        fail_restart_snapshot_write: AtomicBool,
        fail_restart_client_write: AtomicBool,
        corrupt_restart_client_read: AtomicBool,
        corrupt_restart_snapshot_read: AtomicBool,
        hidden: AtomicBool,
        above: AtomicBool,
        below: AtomicBool,
        sticky: AtomicBool,
        skip_taskbar: AtomicBool,
        skip_pager: AtomicBool,
        demands_attention: AtomicBool,
        wm_state: AtomicI64,
        dock_type: AtomicBool,
        /// Report `_NET_WM_WINDOW_TYPE_DIALOG` (a floating type) instead of Normal.
        dialog_type: AtomicBool,
        popup_properties:
            Mutex<std::collections::HashMap<WindowId, (WindowType, Option<WindowId>)>>,
        /// Pre-map `_NET_WM_STATE_MAXIMIZED_VERT` / `_HORZ` atoms.
        maximized_vert: AtomicBool,
        maximized_horz: AtomicBool,
        /// WM_NORMAL_HINTS; `None` means the property is absent.
        normal_hints: Mutex<Option<NormalHints>>,
        fullscreen: AtomicBool,
        motif_borderless: AtomicBool,
        gtk_client_frame: AtomicBool,
        fail_restore_get: AtomicBool,
        fail_restore_set: AtomicBool,
        fail_next_wm_state_read: AtomicBool,
        fail_next_hidden_read: AtomicBool,
        fail_next_hidden_write: AtomicBool,
        fail_next_wm_state_write: AtomicBool,
        writes: Mutex<Vec<ProtocolWrite>>,
        minimized_restore: Mutex<Option<MinimizedRestoreState>>,
        maximize_restore: Mutex<Option<MaximizeRestoreState>>,
        floating_restore: Mutex<Option<FloatingRestoreState>>,
        restore_accesses: Mutex<Vec<RestoreAccess>>,
        window_pid: AtomicU32,
        /// `(instance, class)` reported for every window, as `get_class` does.
        class: Mutex<(String, String)>,
    }

    impl PropertyOps for ClientPropertyOps {
        fn get_layer_surface_info(
            &self,
            _win: WindowId,
        ) -> Option<crate::backend::api::LayerSurfaceInfo> {
            self.layer_info
        }

        fn get_window_strut_partial(
            &self,
            win: WindowId,
        ) -> Option<crate::backend::api::StrutPartial> {
            self.test_struts.lock().unwrap().get(&win).copied()
        }

        fn get_restart_property(
            &self,
            win: WindowId,
            property: RestartProperty,
        ) -> Result<Option<Vec<u8>>, BackendError> {
            if property == RestartProperty::ClientGeneration
                && self
                    .corrupt_restart_client_read
                    .swap(false, Ordering::Relaxed)
            {
                return Ok(Some(b"ffffffffffffffffffffffffffffffff".to_vec()));
            }
            if property == RestartProperty::Snapshot
                && self.corrupt_restart_snapshot_read.load(Ordering::Relaxed)
            {
                return Ok(Some(b"{}".to_vec()));
            }
            Ok(self
                .restart_properties
                .lock()
                .unwrap()
                .iter()
                .find(|(window, kind, _)| *window == win && *kind == property)
                .map(|(_, _, value)| value.clone()))
        }
        fn set_restart_property(
            &self,
            win: WindowId,
            property: RestartProperty,
            value: &[u8],
        ) -> Result<(), BackendError> {
            if property == RestartProperty::ClientGeneration
                && self.fail_restart_client_write.load(Ordering::Relaxed)
            {
                return Err(BackendError::Message(
                    "injected restart client write failure".into(),
                ));
            }
            if property == RestartProperty::Snapshot
                && self.fail_restart_snapshot_write.load(Ordering::Relaxed)
            {
                return Err(BackendError::Message(
                    "injected restart snapshot write failure".into(),
                ));
            }
            let mut values = self.restart_properties.lock().unwrap();
            values.retain(|(window, kind, _)| *window != win || *kind != property);
            values.push((win, property, value.to_vec()));
            Ok(())
        }
        fn clear_restart_property(
            &self,
            win: WindowId,
            property: RestartProperty,
        ) -> Result<(), BackendError> {
            self.restart_properties
                .lock()
                .unwrap()
                .retain(|(window, kind, _)| *window != win || *kind != property);
            Ok(())
        }
        fn get_title(&self, _win: WindowId) -> String {
            self.title.lock().expect("title lock").clone()
        }

        fn get_class(&self, _win: WindowId) -> (String, String) {
            self.class.lock().expect("class lock").clone()
        }

        fn get_window_types(&self, win: WindowId) -> Vec<WindowType> {
            if let Some((kind, _)) = self
                .popup_properties
                .lock()
                .expect("popup properties")
                .get(&win)
            {
                return vec![*kind];
            }
            if self.dock_type.load(Ordering::Relaxed) {
                vec![WindowType::Dock]
            } else if self.dialog_type.load(Ordering::Relaxed) {
                vec![WindowType::Dialog]
            } else {
                vec![WindowType::Normal]
            }
        }

        fn get_motif_hints(&self, _win: WindowId) -> Option<MotifWmHints> {
            self.motif_borderless
                .load(Ordering::Relaxed)
                .then_some(MotifWmHints {
                    flags: 0x2,
                    decorations: 0,
                    ..Default::default()
                })
        }

        fn get_gtk_frame_extents(&self, _win: WindowId) -> Option<[u32; 4]> {
            self.gtk_client_frame
                .load(Ordering::Relaxed)
                .then_some([8, 8, 28, 8])
        }

        fn is_fullscreen(&self, _win: WindowId) -> bool {
            self.fullscreen.load(Ordering::Relaxed)
        }

        fn set_fullscreen_state(&self, _win: WindowId, on: bool) -> Result<(), BackendError> {
            self.fullscreen.store(on, Ordering::Relaxed);
            Ok(())
        }

        fn transient_for(&self, win: WindowId) -> Option<WindowId> {
            self.popup_properties
                .lock()
                .expect("popup properties")
                .get(&win)
                .and_then(|(_, parent)| *parent)
        }

        fn get_wm_hints(&self, _win: WindowId) -> Option<WmHints> {
            None
        }

        fn set_urgent_hint(&self, _win: WindowId, _urgent: bool) -> Result<(), BackendError> {
            Ok(())
        }

        fn fetch_normal_hints(&self, _win: WindowId) -> Result<Option<NormalHints>, BackendError> {
            Ok(*self.normal_hints.lock().expect("normal hints lock"))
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
            if self.fail_next_wm_state_read.swap(false, Ordering::Relaxed) {
                return Err(BackendError::Message(
                    "injected WM_STATE read failure".into(),
                ));
            }
            Ok(self.wm_state.load(Ordering::Relaxed))
        }

        fn set_wm_state(&self, _win: WindowId, state: i64) -> Result<(), BackendError> {
            if self.fail_next_wm_state_write.swap(false, Ordering::Relaxed) {
                return Err(BackendError::Message(
                    "injected WM_STATE write failure".into(),
                ));
            }
            self.wm_state.store(state, Ordering::Relaxed);
            self.writes
                .lock()
                .expect("protocol writes lock")
                .push(ProtocolWrite::WmState(state));
            Ok(())
        }

        fn get_minimized_restore_state(
            &self,
            win: WindowId,
        ) -> Result<Option<MinimizedRestoreState>, BackendError> {
            self.restore_accesses
                .lock()
                .expect("restore accesses lock")
                .push(RestoreAccess::Get(win));
            if self.fail_restore_get.load(Ordering::Relaxed) {
                return Err(BackendError::Message(
                    "injected minimized restore read failure".into(),
                ));
            }
            Ok(*self
                .minimized_restore
                .lock()
                .expect("minimized restore lock"))
        }

        fn set_minimized_restore_state(
            &self,
            win: WindowId,
            state: MinimizedRestoreState,
        ) -> Result<(), BackendError> {
            self.restore_accesses
                .lock()
                .expect("restore accesses lock")
                .push(RestoreAccess::Set(win, state));
            if self.fail_restore_set.load(Ordering::Relaxed) {
                return Err(BackendError::Message(
                    "injected minimized restore write failure".into(),
                ));
            }
            *self
                .minimized_restore
                .lock()
                .expect("minimized restore lock") = Some(state);
            Ok(())
        }

        fn clear_minimized_restore_state(&self, win: WindowId) -> Result<(), BackendError> {
            *self
                .minimized_restore
                .lock()
                .expect("minimized restore lock") = None;
            self.restore_accesses
                .lock()
                .expect("restore accesses lock")
                .push(RestoreAccess::Clear(win));
            Ok(())
        }

        fn get_maximize_restore_state(
            &self,
            _win: WindowId,
        ) -> Result<Option<MaximizeRestoreState>, BackendError> {
            Ok(*self.maximize_restore.lock().expect("maximize restore lock"))
        }

        fn set_maximize_restore_state(
            &self,
            _win: WindowId,
            state: MaximizeRestoreState,
        ) -> Result<(), BackendError> {
            *self.maximize_restore.lock().expect("maximize restore lock") = Some(state);
            Ok(())
        }

        fn clear_maximize_restore_state(&self, _win: WindowId) -> Result<(), BackendError> {
            *self.maximize_restore.lock().expect("maximize restore lock") = None;
            Ok(())
        }

        fn get_floating_restore_state(
            &self,
            _win: WindowId,
        ) -> Result<Option<FloatingRestoreState>, BackendError> {
            Ok(*self.floating_restore.lock().expect("floating restore lock"))
        }

        fn set_floating_restore_state(
            &self,
            _win: WindowId,
            state: FloatingRestoreState,
        ) -> Result<(), BackendError> {
            *self.floating_restore.lock().expect("floating restore lock") = Some(state);
            Ok(())
        }

        fn clear_floating_restore_state(&self, _win: WindowId) -> Result<(), BackendError> {
            *self.floating_restore.lock().expect("floating restore lock") = None;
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
            _win: WindowId,
            state: NetWmState,
            on: bool,
        ) -> Result<(), BackendError> {
            if state == NetWmState::Hidden {
                if self.fail_next_hidden_write.swap(false, Ordering::Relaxed) {
                    return Err(BackendError::Message(
                        "injected EWMH Hidden write failure".into(),
                    ));
                }
                self.hidden.store(on, Ordering::Relaxed);
                self.writes
                    .lock()
                    .expect("protocol writes lock")
                    .push(ProtocolWrite::Hidden(on));
            } else if state == NetWmState::Above {
                self.above.store(on, Ordering::Relaxed);
                self.writes
                    .lock()
                    .expect("protocol writes lock")
                    .push(ProtocolWrite::Above(on));
            } else if state == NetWmState::Below {
                self.below.store(on, Ordering::Relaxed);
                self.writes
                    .lock()
                    .expect("protocol writes lock")
                    .push(ProtocolWrite::Below(on));
            } else if state == NetWmState::Sticky {
                self.sticky.store(on, Ordering::Relaxed);
            } else if state == NetWmState::DemandsAttention {
                self.demands_attention.store(on, Ordering::Relaxed);
            }
            Ok(())
        }

        fn has_net_wm_state_flag(
            &self,
            _win: WindowId,
            state: NetWmState,
        ) -> Result<bool, BackendError> {
            if state == NetWmState::Hidden
                && self.fail_next_hidden_read.swap(false, Ordering::Relaxed)
            {
                return Err(BackendError::Message(
                    "injected EWMH Hidden read failure".into(),
                ));
            }
            Ok(match state {
                NetWmState::Hidden => self.hidden.load(Ordering::Relaxed),
                NetWmState::Above => self.above.load(Ordering::Relaxed),
                NetWmState::Below => self.below.load(Ordering::Relaxed),
                NetWmState::Sticky => self.sticky.load(Ordering::Relaxed),
                NetWmState::SkipTaskbar => self.skip_taskbar.load(Ordering::Relaxed),
                NetWmState::SkipPager => self.skip_pager.load(Ordering::Relaxed),
                NetWmState::DemandsAttention => self.demands_attention.load(Ordering::Relaxed),
                NetWmState::MaximizedVert => self.maximized_vert.load(Ordering::Relaxed),
                NetWmState::MaximizedHorz => self.maximized_horz.load(Ordering::Relaxed),
                _ => false,
            })
        }

        fn set_maximized_state(
            &self,
            _win: WindowId,
            axes: MaximizeAxes,
        ) -> Result<(), BackendError> {
            self.maximized_vert.store(axes.vert, Ordering::Relaxed);
            self.maximized_horz.store(axes.horz, Ordering::Relaxed);
            self.writes
                .lock()
                .expect("protocol writes lock")
                .push(ProtocolWrite::Maximized(axes));
            Ok(())
        }

        fn get_window_pid(&self, _win: WindowId) -> Option<u32> {
            let pid = self.window_pid.load(Ordering::Relaxed);
            (pid != 0).then_some(pid)
        }
    }

    #[derive(Clone, Copy, Debug)]
    struct RecordedPlacement {
        window: WindowId,
        x: Option<i32>,
        width: Option<u32>,
        border: Option<u32>,
    }

    #[derive(Default)]
    struct ClientWindowOps {
        property_subscribe_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        subscribe_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        hide_on_subscribe: AtomicBool,
        additive_masks: Mutex<std::collections::HashMap<WindowId, u32>>,
        additive_calls: Mutex<Vec<WindowId>>,
        fail_additive_mask: AtomicBool,
        scanned_windows: Mutex<Vec<WindowId>>,
        override_redirect_windows: Mutex<Vec<WindowId>>,
        placements: Mutex<Vec<RecordedPlacement>>,
        configures: Mutex<Vec<(WindowId, i32, i32, u32, u32)>>,
        positions: Mutex<Vec<(WindowId, i32, i32)>>,
        maps: Mutex<Vec<WindowId>>,
        focuses: Mutex<Vec<Option<WindowId>>>,
        changes: Mutex<Vec<(WindowId, WindowChanges)>>,
        decorations: Mutex<Vec<(WindowId, u32)>>,
        event_masks: Mutex<Vec<WindowId>>,
        destroyed_on_release: AtomicBool,
        fail_event_release: AtomicBool,
        ungrabs: Mutex<Vec<WindowId>>,
        reported_geometry: Mutex<Option<Geometry>>,
        ignore_positions: AtomicBool,
        force_unmapped: AtomicBool,
        fail_next_map: AtomicBool,
        fail_next_attributes: AtomicBool,
        fail_attributes_for_window: Mutex<Option<WindowId>>,
        fail_attributes_on_call: AtomicUsize,
        attributes_calls: AtomicUsize,
        fail_geometry_on_call: AtomicUsize,
        geometry_calls: AtomicUsize,
        fail_next_configure: AtomicBool,
        initial_iconic_operations: Mutex<Vec<InitialIconicOperation>>,
        /// Windows that list WM_TAKE_FOCUS in WM_PROTOCOLS.
        take_focus_windows: Mutex<Vec<WindowId>>,
    }

    impl WindowOps for ClientWindowOps {
        fn supports_take_focus(&self, win: WindowId) -> Result<bool, BackendError> {
            Ok(self
                .take_focus_windows
                .lock()
                .expect("take-focus windows")
                .contains(&win))
        }

        fn set_position(&self, win: WindowId, x: i32, y: i32) -> Result<(), BackendError> {
            self.placements.lock().unwrap().push(RecordedPlacement {
                window: win,
                x: Some(x),
                width: None,
                border: None,
            });
            self.positions
                .lock()
                .expect("window positions lock")
                .push((win, x, y));
            if !self.ignore_positions.load(Ordering::Relaxed)
                && let Some(geometry) = self
                    .reported_geometry
                    .lock()
                    .expect("reported geometry lock")
                    .as_mut()
            {
                geometry.x = x;
                geometry.y = y;
            }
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
            self.placements.lock().unwrap().push(RecordedPlacement {
                window: win,
                x: Some(x),
                width: Some(w),
                border: Some(border),
            });
            self.initial_iconic_operations
                .lock()
                .expect("initial Iconic operations lock")
                .push(InitialIconicOperation::Configure { x, width: w });
            self.configures
                .lock()
                .expect("window configures lock")
                .push((win, x, y, w, h));
            if self.fail_next_configure.swap(false, Ordering::Relaxed) {
                return Err(BackendError::Message(
                    "injected ConfigureWindow failure".into(),
                ));
            }
            let mut reported = self
                .reported_geometry
                .lock()
                .expect("reported geometry lock");
            let geometry = reported.get_or_insert(Geometry {
                x: 120,
                y: 80,
                w: 640,
                h: 480,
                border: 0,
            });
            // Model an X server/client that accepts the ConfigureWindow
            // request but leaves its position unchanged.  Parking and restore
            // now use the full configure path rather than `set_position`, so
            // the failure injection has to cover both entry points.
            if !self.ignore_positions.load(Ordering::Relaxed) {
                geometry.x = x;
                geometry.y = y;
            }
            geometry.w = w;
            geometry.h = h;
            geometry.border = border;
            Ok(())
        }

        fn set_decoration_style(
            &self,
            win: WindowId,
            border_width: u32,
            _border_color: Pixel,
        ) -> Result<(), BackendError> {
            self.placements.lock().unwrap().push(RecordedPlacement {
                window: win,
                x: None,
                width: None,
                border: Some(border_width),
            });
            self.decorations
                .lock()
                .expect("window decorations lock")
                .push((win, border_width));
            Ok(())
        }

        fn raise_window(&self, _win: WindowId) -> Result<(), BackendError> {
            Ok(())
        }

        fn map_window(&self, win: WindowId) -> Result<(), BackendError> {
            self.initial_iconic_operations
                .lock()
                .expect("initial Iconic operations lock")
                .push(InitialIconicOperation::Map);
            self.maps.lock().expect("window maps lock").push(win);
            if self.fail_next_map.swap(false, Ordering::Relaxed) {
                return Err(BackendError::Message("injected MapWindow failure".into()));
            }
            self.force_unmapped.store(false, Ordering::Relaxed);
            Ok(())
        }

        fn unmap_window(&self, _win: WindowId) -> Result<(), BackendError> {
            self.force_unmapped.store(true, Ordering::Relaxed);
            Ok(())
        }

        fn close_window(&self, _win: WindowId) -> Result<CloseResult, BackendError> {
            Ok(CloseResult::Graceful)
        }

        fn set_input_focus(&self, win: WindowId) -> Result<(), BackendError> {
            self.focuses
                .lock()
                .expect("window focuses lock")
                .push(Some(win));
            Ok(())
        }

        fn set_input_focus_root(&self) -> Result<(), BackendError> {
            self.focuses.lock().expect("window focuses lock").push(None);
            Ok(())
        }

        fn get_window_attributes(&self, win: WindowId) -> Result<WindowAttributes, BackendError> {
            let call = self.attributes_calls.fetch_add(1, Ordering::Relaxed) + 1;
            if self.fail_next_attributes.swap(false, Ordering::Relaxed)
                || *self.fail_attributes_for_window.lock().unwrap() == Some(win)
                || self.fail_attributes_on_call.load(Ordering::Relaxed) == call
            {
                self.initial_iconic_operations
                    .lock()
                    .expect("initial Iconic operations lock")
                    .push(InitialIconicOperation::AttributesFailed);
                return Err(BackendError::Message(
                    "injected GetWindowAttributes failure".into(),
                ));
            }
            let viewable = !self.force_unmapped.load(Ordering::Relaxed);
            self.initial_iconic_operations
                .lock()
                .expect("initial Iconic operations lock")
                .push(InitialIconicOperation::Attributes { viewable });
            Ok(WindowAttributes {
                override_redirect: self
                    .override_redirect_windows
                    .lock()
                    .unwrap()
                    .contains(&win),
                map_state_viewable: viewable,
            })
        }

        fn get_geometry(&self, _win: WindowId) -> Result<Geometry, BackendError> {
            let call = self.geometry_calls.fetch_add(1, Ordering::Relaxed) + 1;
            if self.fail_geometry_on_call.load(Ordering::Relaxed) == call {
                self.initial_iconic_operations
                    .lock()
                    .expect("initial Iconic operations lock")
                    .push(InitialIconicOperation::GeometryFailed);
                return Err(BackendError::Message("injected GetGeometry failure".into()));
            }
            let geometry = self
                .reported_geometry
                .lock()
                .expect("reported geometry lock")
                .unwrap_or(Geometry {
                    x: 120,
                    y: 80,
                    w: 640,
                    h: 480,
                    border: 0,
                });
            self.initial_iconic_operations
                .lock()
                .expect("initial Iconic operations lock")
                .push(InitialIconicOperation::Geometry {
                    x: geometry.x,
                    width: geometry.w,
                });
            Ok(geometry)
        }

        fn scan_windows(&self) -> Result<Vec<WindowId>, BackendError> {
            Ok(self.scanned_windows.lock().unwrap().clone())
        }

        fn flush(&self) -> Result<(), BackendError> {
            Ok(())
        }

        fn kill_client(&self, _win: WindowId) -> Result<(), BackendError> {
            Ok(())
        }

        fn apply_window_changes(
            &self,
            win: WindowId,
            changes: WindowChanges,
        ) -> Result<(), BackendError> {
            self.placements.lock().unwrap().push(RecordedPlacement {
                window: win,
                x: changes.x,
                width: changes.width,
                border: changes.border_width,
            });
            self.changes
                .lock()
                .expect("window changes lock")
                .push((win, changes));
            Ok(())
        }

        fn add_event_mask(&self, win: WindowId, mask: u32) -> Result<(), BackendError> {
            self.additive_calls.lock().unwrap().push(win);
            if self.fail_additive_mask.load(Ordering::Relaxed) {
                return Err(BackendError::Unsupported(
                    "injected additive observer failure",
                ));
            }
            *self.additive_masks.lock().unwrap().entry(win).or_default() |= mask;
            let hook = self.subscribe_hook.lock().unwrap().take();
            if let Some(hook) = hook {
                hook();
            }
            if self.hide_on_subscribe.swap(false, Ordering::Relaxed) {
                self.force_unmapped.store(true, Ordering::Relaxed);
            }
            Ok(())
        }

        fn change_event_mask(&self, win: WindowId, mask: u32) -> Result<(), BackendError> {
            self.event_masks.lock().expect("event masks lock").push(win);
            if mask & EventMaskBits::PROPERTY_CHANGE.bits() != 0 {
                let hook = self.property_subscribe_hook.lock().unwrap().take();
                if let Some(hook) = hook {
                    hook();
                }
            }
            Ok(())
        }

        fn release_client_events(&self, win: WindowId) -> Result<bool, BackendError> {
            self.change_event_mask(win, EventMaskBits::NONE.bits())?;
            if self.fail_event_release.load(Ordering::Relaxed) {
                return Err(BackendError::Message("could not release events".into()));
            }
            Ok(!self.destroyed_on_release.load(Ordering::Relaxed))
        }

        fn ungrab_all_buttons(&self, win: WindowId) -> Result<(), BackendError> {
            self.ungrabs.lock().expect("ungrabs lock").push(win);
            Ok(())
        }
    }

    #[derive(Default)]
    struct ClientOutputOps {
        overrides: Option<Vec<crate::backend::api::OutputInfo>>,
    }
    impl OutputOps for ClientOutputOps {
        fn enumerate_outputs(&self) -> Vec<crate::backend::api::OutputInfo> {
            self.overrides
                .clone()
                .unwrap_or_else(|| DummyOutputOps.enumerate_outputs())
        }
        fn screen_info(&self) -> crate::backend::api::ScreenInfo {
            DummyOutputOps.screen_info()
        }
        fn output_at(&self, x: i32, y: i32) -> Option<crate::backend::common_define::OutputId> {
            if let Some(outputs) = &self.overrides {
                outputs
                    .iter()
                    .find(|output| {
                        x >= output.x
                            && y >= output.y
                            && i64::from(x) < i64::from(output.x) + i64::from(output.width)
                            && i64::from(y) < i64::from(output.y) + i64::from(output.height)
                    })
                    .map(|output| output.id)
            } else {
                DummyOutputOps.output_at(x, y)
            }
        }
    }

    struct ClientSpyBackend {
        test_overlay: Option<WindowId>,
        restart_identity: bool,
        focus_changes: Vec<Option<WindowId>>,
        window_ops: ClientWindowOps,
        input_ops: DummyInputOps,
        property_ops: ClientPropertyOps,
        output_ops: ClientOutputOps,
        key_ops: DummyKeyOps,
        cursor_provider: DummyCursorProvider,
        color_allocator: DummyColorAllocator,
        minimized: Vec<(WindowId, bool)>,
        dock_targets: Vec<(WindowId, Option<CompositorRect>)>,
        previews: Vec<(Option<WindowId>, Option<CompositorRect>)>,
        pips: Vec<(WindowId, bool)>,
        toolkit_frames: Vec<(WindowId, [u32; 4])>,
        iconify_requests: Vec<WindowId>,
        iconify_observations: Vec<(WindowId, bool, bool, Geometry)>,
        fail_next_iconify: AtomicBool,
        cancel_requests: Vec<WindowId>,
        fail_next_cancel: AtomicBool,
        has_compositor: bool,
        supports_client_list: bool,
    }

    impl ClientSpyBackend {
        fn new() -> Self {
            Self {
                test_overlay: None,
                restart_identity: false,
                focus_changes: Vec::new(),
                window_ops: ClientWindowOps::default(),
                input_ops: DummyInputOps,
                property_ops: ClientPropertyOps::default(),
                output_ops: ClientOutputOps::default(),
                key_ops: DummyKeyOps,
                cursor_provider: DummyCursorProvider,
                color_allocator: DummyColorAllocator,
                minimized: Vec::new(),
                dock_targets: Vec::new(),
                previews: Vec::new(),
                pips: Vec::new(),
                toolkit_frames: Vec::new(),
                iconify_requests: Vec::new(),
                iconify_observations: Vec::new(),
                fail_next_iconify: AtomicBool::new(false),
                cancel_requests: Vec::new(),
                fail_next_cancel: AtomicBool::new(false),
                has_compositor: true,
                supports_client_list: false,
            }
        }
    }

    impl CompositorBenchmark for ClientSpyBackend {}
    impl BackendDiagnostics for ClientSpyBackend {}
    impl CompositorControl for ClientSpyBackend {}
    impl CompositorMedia for ClientSpyBackend {}
    impl CompositorWorkspaceEffects for ClientSpyBackend {}
    impl CompositorWindowEffects for ClientSpyBackend {
        fn compositor_set_frame_extents(
            &mut self,
            window: WindowId,
            left: u32,
            right: u32,
            top: u32,
            bottom: u32,
        ) {
            self.toolkit_frames
                .push((window, [left, right, top, bottom]));
        }

        fn compositor_cancel_window_iconify(
            &mut self,
            window: WindowId,
        ) -> Result<(), BackendError> {
            self.cancel_requests.push(window);
            if self.fail_next_cancel.swap(false, Ordering::Relaxed) {
                return Err(BackendError::Message(
                    "injected Iconic cancellation failure".into(),
                ));
            }
            self.window_ops
                .force_unmapped
                .store(false, Ordering::Relaxed);
            Ok(())
        }

        fn compositor_request_window_iconify(
            &mut self,
            window: WindowId,
        ) -> Result<(), BackendError> {
            self.window_ops
                .initial_iconic_operations
                .lock()
                .expect("initial Iconic operations lock")
                .push(InitialIconicOperation::Iconify);
            self.iconify_requests.push(window);
            let mapped = self
                .window_ops
                .get_window_attributes(window)?
                .map_state_viewable;
            let captured = self.minimized.contains(&(window, true));
            let geometry = self.window_ops.get_geometry(window)?;
            self.iconify_observations
                .push((window, mapped, captured, geometry));
            if self.fail_next_iconify.swap(false, Ordering::Relaxed) {
                return Err(BackendError::Message(
                    "injected Iconic admission failure".into(),
                ));
            }
            self.window_ops
                .force_unmapped
                .store(true, Ordering::Relaxed);
            Ok(())
        }

        fn compositor_set_window_minimized(&mut self, window: WindowId, minimized: bool) {
            if minimized {
                self.window_ops
                    .initial_iconic_operations
                    .lock()
                    .expect("initial Iconic operations lock")
                    .push(InitialIconicOperation::Capture);
            }
            self.minimized.push((window, minimized));
        }

        fn compositor_set_window_dock_geometry(
            &mut self,
            window: WindowId,
            target: Option<CompositorRect>,
        ) {
            self.dock_targets.push((window, target));
        }

        fn compositor_set_minimized_window_preview(
            &mut self,
            window: Option<WindowId>,
            anchor: Option<CompositorRect>,
        ) {
            self.previews.push((window, anchor));
        }

        fn compositor_set_window_pip(&mut self, window: WindowId, pip: bool) {
            self.pips.push((window, pip));
        }
    }
    impl CompositorAnnotation for ClientSpyBackend {}
    impl DisplayControl for ClientSpyBackend {}
    impl RenderScheduler for ClientSpyBackend {
        fn compositor_overlay_window(&self) -> Option<WindowId> {
            self.test_overlay
        }

        fn has_compositor(&self) -> bool {
            self.has_compositor
        }
    }

    impl Backend for ClientSpyBackend {
        fn window_handoff_identity(&self, window: WindowId) -> Option<WindowHandoffIdentity> {
            self.restart_identity
                .then(|| u32::try_from(window.raw()).ok())
                .flatten()
                .map(WindowHandoffIdentity::X11)
        }
        fn resolve_window_handoff_identity(
            &self,
            identity: WindowHandoffIdentity,
        ) -> Option<WindowId> {
            if !self.restart_identity {
                return None;
            }
            match identity {
                WindowHandoffIdentity::X11(xid) => Some(WindowId::from_raw(u64::from(xid))),
            }
        }
        fn on_focused_client_changed(&mut self, win: Option<WindowId>) -> Result<(), BackendError> {
            self.focus_changes.push(win);
            Ok(())
        }

        fn capabilities(&self) -> Capabilities {
            Capabilities {
                supports_client_list: self.supports_client_list,
                ..Capabilities::default()
            }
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

        fn run(
            &mut self,
            _handler: &mut dyn crate::backend::api::EventHandler,
        ) -> Result<(), BackendError> {
            Ok(())
        }
    }

    fn popup_focus_fixture(
        kind: WindowType,
        has_parent: bool,
        accepts_input: bool,
    ) -> (Jwm, ClientSpyBackend, ClientKey, ClientKey) {
        let mut backend = ClientSpyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let parent = manage_window(&mut jwm, &mut backend, 0xf001);
        let foreground = manage_window(&mut jwm, &mut backend, 0xf002);
        assert_eq!(jwm.get_selected_client_key(), Some(foreground));
        let monitor = jwm.state.clients[foreground].mon.unwrap();
        let window = WindowId::from_raw(0xf003);
        backend
            .property_ops
            .popup_properties
            .lock()
            .expect("popup properties")
            .insert(
                window,
                (kind, has_parent.then_some(jwm.state.clients[parent].win)),
            );
        let mut client = WMClient::new(window);
        client.mon = Some(monitor);
        client.state.tags = 1;
        client.state.never_focus = !accepts_input;
        client.state.is_floating = true;
        client.geometry.w = 180;
        client.geometry.h = 80;
        let popup = jwm.insert_client(client);
        // Use the same attachment path as manage_regular_client, which
        // preserves the current selection until focus policy runs.
        jwm.attach_new_client(popup);
        jwm.attachstack(popup);
        assert_eq!(jwm.get_selected_client_key(), Some(foreground));
        backend.focus_changes.clear();
        (jwm, backend, foreground, popup)
    }

    #[test]
    fn passive_popup_mapping_never_redirects_focus_to_its_parent_or_itself() {
        for kind in [
            WindowType::Tooltip,
            WindowType::Notification,
            WindowType::Dnd,
            WindowType::Combo,
        ] {
            for has_parent in [false, true] {
                for accepts_input in [false, true] {
                    let (mut jwm, mut backend, foreground, popup) =
                        popup_focus_fixture(kind, has_parent, accepts_input);
                    let expected = jwm.state.clients[foreground].win;
                    jwm.handle_new_client_focus(&mut backend, popup).unwrap();
                    assert_eq!(jwm.get_selected_client_key(), Some(foreground));
                    assert_eq!(
                        backend.focus_changes,
                        vec![Some(expected)],
                        "{kind:?}, parent={has_parent}, input={accepts_input}"
                    );
                }
            }
        }
    }

    #[test]
    fn interactive_dialog_focus_and_no_input_dialog_guards_remain_intact() {
        for accepts_input in [false, true] {
            let (mut jwm, mut backend, foreground, popup) =
                popup_focus_fixture(WindowType::Dialog, true, accepts_input);
            let expected = if accepts_input { popup } else { foreground };
            jwm.handle_new_client_focus(&mut backend, popup).unwrap();
            assert_eq!(jwm.get_selected_client_key(), Some(expected));
            assert_eq!(
                backend.focus_changes,
                vec![Some(jwm.state.clients[expected].win)]
            );
        }
    }

    #[test]
    fn normal_no_input_mapping_preserves_foreground_selection() {
        let (mut jwm, mut backend, foreground, window) =
            popup_focus_fixture(WindowType::Normal, false, false);
        jwm.handle_new_client_focus(&mut backend, window).unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(foreground));
        assert_eq!(
            backend.focus_changes,
            vec![Some(jwm.state.clients[foreground].win)]
        );
    }

    #[test]
    fn globally_active_windows_take_focus_when_they_map() {
        // Input=False plus WM_TAKE_FOCUS (Wine's default) is ICCCM's
        // "globally active" model: such a window takes focus on map like any
        // other, through WM_TAKE_FOCUS. Only a true No Input window does not.
        for kind in [WindowType::Normal, WindowType::Dialog] {
            let (mut jwm, mut backend, _foreground, window) =
                popup_focus_fixture(kind, kind == WindowType::Dialog, false);
            let win = jwm.state.clients[window].win;
            backend
                .window_ops
                .take_focus_windows
                .lock()
                .expect("take-focus windows")
                .push(win);
            jwm.handle_new_client_focus(&mut backend, window).unwrap();
            assert_eq!(jwm.get_selected_client_key(), Some(window), "{kind:?}");
            assert_eq!(backend.focus_changes.last(), Some(&Some(win)), "{kind:?}");
        }
    }

    #[test]
    fn passive_popup_without_a_selection_keeps_root_focus() {
        let (mut jwm, mut backend, foreground, popup) =
            popup_focus_fixture(WindowType::Tooltip, true, true);
        let monitor = jwm.state.clients[foreground].mon.unwrap();
        jwm.state.monitors[monitor].set_selected_client_for_current_tag(None);
        jwm.handle_new_client_focus(&mut backend, popup).unwrap();
        assert_eq!(jwm.get_selected_client_key(), None);
        assert_eq!(backend.focus_changes, vec![None]);
    }

    fn add_minimized_client(jwm: &mut Jwm, window: WindowId) -> (ClientKey, MonitorKey, i32) {
        let monitor = jwm.state.monitor_order[0];
        let monitor_num = jwm.state.monitors[monitor].num;
        let mut client = WMClient::new(window);
        client.mon = Some(monitor);
        client.state.tags = 1;
        client.state.is_hidden = true;
        client.state.minimized_order = 17;
        client.geometry.x = -1600;
        client.geometry.old_x = 777;
        client.geometry.y = 80;
        client.geometry.old_y = 333;
        client.geometry.w = 640;
        client.geometry.h = 480;
        client.geometry.old_border_w = 3;
        client.geometry.hidden_x = Some(-1600);
        client.geometry.hidden_restore_rect = Some(Rect::new(420, 80, 640, 480));
        let client_key = jwm.insert_client(client);
        jwm.attach_to_monitor(client_key, monitor);
        (client_key, monitor, monitor_num)
    }

    fn add_configure_unmap_client(
        jwm: &mut Jwm,
        backend: &mut ClientSpyBackend,
        window: WindowId,
        hidden: bool,
    ) -> ClientKey {
        let (client_key, _, _) = add_minimized_client(jwm, window);
        if !hidden {
            let client = &mut jwm.state.clients[client_key];
            client.state.is_hidden = false;
            client.state.minimized_order = 0;
            client.geometry.x = 420;
            client.geometry.y = 80;
            client.geometry.hidden_x = None;
            client.geometry.hidden_restore_rect = None;
        }
        let client = &jwm.state.clients[client_key];
        *backend
            .window_ops
            .reported_geometry
            .lock()
            .expect("reported geometry lock") = Some(Geometry {
            x: client.geometry.x,
            y: client.geometry.y,
            w: client.geometry.w.max(1) as u32,
            h: client.geometry.h.max(1) as u32,
            border: client.geometry.border_w.max(0) as u32,
        });
        backend
            .window_ops
            .force_unmapped
            .store(true, Ordering::Relaxed);
        client_key
    }

    #[test]
    fn configure_unmap_remaps_visible_client_and_repairs_normal_public_state() {
        let mut backend = ClientSpyBackend::new();
        backend.supports_client_list = true;
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let window = WindowId::from_raw(0x8501);
        let client_key = add_configure_unmap_client(&mut jwm, &mut backend, window, false);
        backend.property_ops.hidden.store(true, Ordering::Relaxed);
        backend
            .property_ops
            .wm_state
            .store(i64::from(wm_state_for_minimized(true)), Ordering::Relaxed);
        let original_client = jwm.state.clients[client_key].clone();

        jwm.unmapnotify(&mut backend, window, true).unwrap();

        assert_eq!(jwm.state.clients[client_key], original_client);
        assert!(
            backend
                .window_ops
                .get_window_attributes(window)
                .unwrap()
                .map_state_viewable
        );
        assert_eq!(
            backend.property_ops.wm_state.load(Ordering::Relaxed),
            i64::from(wm_state_for_minimized(false))
        );
        assert!(!backend.property_ops.hidden.load(Ordering::Relaxed));
        assert_eq!(backend.cancel_requests, vec![window]);
        assert_eq!(
            *backend.window_ops.maps.lock().expect("window maps lock"),
            vec![window]
        );
        assert!(backend.iconify_requests.is_empty());
        assert!(backend.minimized.is_empty(), "must not replay Genie state");
        assert!(
            backend
                .window_ops
                .focuses
                .lock()
                .expect("window focuses lock")
                .is_empty(),
            "physical recovery must not change focus"
        );
    }

    #[test]
    fn configure_unmap_reparks_hidden_client_then_rearms_true_iconic() {
        let mut backend = ClientSpyBackend::new();
        backend.supports_client_list = true;
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let window = WindowId::from_raw(0x8502);
        let client_key = add_configure_unmap_client(&mut jwm, &mut backend, window, true);
        backend.property_ops.hidden.store(false, Ordering::Relaxed);
        backend
            .property_ops
            .wm_state
            .store(i64::from(wm_state_for_minimized(false)), Ordering::Relaxed);
        backend.minimized.push((window, true));
        let semantic_before = jwm.state.clients[client_key].state.clone();

        jwm.unmapnotify(&mut backend, window, true).unwrap();

        assert_eq!(jwm.state.clients[client_key].state, semantic_before);
        assert_eq!(
            backend.property_ops.wm_state.load(Ordering::Relaxed),
            i64::from(wm_state_for_minimized(true))
        );
        assert!(backend.property_ops.hidden.load(Ordering::Relaxed));
        assert_eq!(backend.cancel_requests, vec![window]);
        assert_eq!(backend.iconify_requests, vec![window]);
        let (_, mapped_at_admission, captured, geometry) = backend.iconify_observations[0];
        assert!(mapped_at_admission);
        assert!(captured);
        assert!(x11_geometry_fully_left_of_desktop(
            geometry,
            jwm.desktop_left_edge()
        ));
        assert!(
            !backend
                .window_ops
                .get_window_attributes(window)
                .unwrap()
                .map_state_viewable
        );
        assert_eq!(backend.minimized, vec![(window, true)]);
        assert!(
            backend
                .window_ops
                .focuses
                .lock()
                .expect("window focuses lock")
                .is_empty(),
            "Iconic re-arm must not change focus"
        );
    }

    #[derive(Clone, Copy, Debug)]
    enum ConfigureUnmapFault {
        Cancel,
        Map,
        Attributes,
        Park,
        WmStateProperty,
        HiddenProperty,
        Request,
    }

    fn inject_configure_unmap_fault(backend: &mut ClientSpyBackend, fault: ConfigureUnmapFault) {
        match fault {
            ConfigureUnmapFault::Cancel => backend.fail_next_cancel.store(true, Ordering::Relaxed),
            ConfigureUnmapFault::Map => backend
                .window_ops
                .fail_next_map
                .store(true, Ordering::Relaxed),
            ConfigureUnmapFault::Attributes => backend
                .window_ops
                .fail_next_attributes
                .store(true, Ordering::Relaxed),
            ConfigureUnmapFault::Park => backend
                .window_ops
                .fail_next_configure
                .store(true, Ordering::Relaxed),
            ConfigureUnmapFault::WmStateProperty => backend
                .property_ops
                .fail_next_wm_state_write
                .store(true, Ordering::Relaxed),
            ConfigureUnmapFault::HiddenProperty => backend
                .property_ops
                .fail_next_hidden_write
                .store(true, Ordering::Relaxed),
            ConfigureUnmapFault::Request => {
                backend.fail_next_iconify.store(true, Ordering::Relaxed)
            }
        }
    }

    #[test]
    fn configure_unmap_failure_matrix_restores_public_geometry_and_semantics() {
        let cases: &[(bool, &[ConfigureUnmapFault])] = &[
            (
                false,
                &[
                    ConfigureUnmapFault::Cancel,
                    ConfigureUnmapFault::Map,
                    ConfigureUnmapFault::Attributes,
                    ConfigureUnmapFault::WmStateProperty,
                    ConfigureUnmapFault::HiddenProperty,
                ],
            ),
            (
                true,
                &[
                    ConfigureUnmapFault::Cancel,
                    ConfigureUnmapFault::Map,
                    ConfigureUnmapFault::Attributes,
                    ConfigureUnmapFault::Park,
                    ConfigureUnmapFault::WmStateProperty,
                    ConfigureUnmapFault::HiddenProperty,
                    ConfigureUnmapFault::Request,
                ],
            ),
        ];

        for &(hidden, faults) in cases {
            for &fault in faults {
                let mut backend = ClientSpyBackend::new();
                backend.supports_client_list = true;
                let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
                let window = WindowId::from_raw(if hidden { 0x8510 } else { 0x8520 });
                let client_key = add_configure_unmap_client(&mut jwm, &mut backend, window, hidden);
                backend.property_ops.hidden.store(hidden, Ordering::Relaxed);
                backend
                    .property_ops
                    .wm_state
                    .store(i64::from(wm_state_for_minimized(hidden)), Ordering::Relaxed);
                if hidden {
                    backend.minimized.push((window, true));
                }
                let original_client = jwm.state.clients[client_key].clone();
                let original_server_geometry = backend.window_ops.get_geometry(window).unwrap();
                let original_minimized = backend.minimized.clone();
                inject_configure_unmap_fault(&mut backend, fault);

                let error = jwm
                    .unmapnotify(&mut backend, window, true)
                    .expect_err("injected configure-unmap fault must abort convergence");
                assert!(
                    !error.to_string().is_empty(),
                    "{fault:?} must retain a diagnostic"
                );
                assert_eq!(
                    jwm.state.clients[client_key], original_client,
                    "{fault:?} changed internal semantic/geometry state (hidden={hidden})"
                );
                let restored_server_geometry = backend.window_ops.get_geometry(window).unwrap();
                assert_eq!(
                    (
                        restored_server_geometry.x,
                        restored_server_geometry.y,
                        restored_server_geometry.w,
                        restored_server_geometry.h,
                        restored_server_geometry.border,
                    ),
                    (
                        original_server_geometry.x,
                        original_server_geometry.y,
                        original_server_geometry.w,
                        original_server_geometry.h,
                        original_server_geometry.border,
                    ),
                    "{fault:?} did not restore server geometry (hidden={hidden})"
                );
                assert_eq!(
                    backend.property_ops.wm_state.load(Ordering::Relaxed),
                    i64::from(wm_state_for_minimized(hidden)),
                    "{fault:?} did not restore WM_STATE (hidden={hidden})"
                );
                assert_eq!(
                    backend.property_ops.hidden.load(Ordering::Relaxed),
                    hidden,
                    "{fault:?} did not restore EWMH Hidden (hidden={hidden})"
                );
                assert_eq!(
                    backend.minimized, original_minimized,
                    "{fault:?} replayed compositor minimize/Genie (hidden={hidden})"
                );
                assert!(
                    backend
                        .window_ops
                        .focuses
                        .lock()
                        .expect("window focuses lock")
                        .is_empty(),
                    "{fault:?} changed focus (hidden={hidden})"
                );
                if hidden {
                    assert!(
                        !backend.iconify_requests.is_empty(),
                        "{fault:?} did not re-arm hidden Iconic ownership"
                    );
                } else {
                    assert!(
                        backend.iconify_requests.is_empty(),
                        "{fault:?} armed Iconic ownership for a visible client"
                    );
                    assert!(
                        backend
                            .window_ops
                            .get_window_attributes(window)
                            .unwrap()
                            .map_state_viewable,
                        "{fault:?} did not restore the visible client's mapped state"
                    );
                }
            }
        }
    }

    #[test]
    fn manage_claims_only_the_exact_pending_scratchpad_pid() {
        let mut backend = ClientSpyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let expected_pid = std::process::id();
        let expected_start_time =
            crate::jwm::scratchpad_pending::linux_process_start_time(expected_pid)
                .expect("test process must be observable in /proc");
        jwm.scratchpad_pending
            .register_spawned(
                expected_pid,
                "term".into(),
                Some(expected_start_time),
                std::time::Instant::now(),
            )
            .unwrap();

        let unrelated_pid = expected_pid.wrapping_add(1).max(1);
        backend
            .property_ops
            .window_pid
            .store(unrelated_pid, Ordering::Relaxed);
        let unrelated = WindowId::from_raw(0x8001);
        jwm.manage(
            &mut backend,
            unrelated,
            &Geometry {
                x: 30,
                y: 40,
                w: 500,
                h: 300,
                border: 0,
            },
        )
        .unwrap();
        assert!(jwm.scratchpads.is_empty());
        assert_eq!(
            jwm.scratchpad_pending.pending_pid_for_name("term"),
            Some(expected_pid),
            "an unrelated window must leave the pending identity intact"
        );

        backend
            .property_ops
            .window_pid
            .store(expected_pid, Ordering::Relaxed);
        let matching = WindowId::from_raw(0x8002);
        jwm.manage(
            &mut backend,
            matching,
            &Geometry {
                x: 60,
                y: 70,
                w: 500,
                h: 300,
                border: 0,
            },
        )
        .unwrap();

        let matching_key = jwm.wintoclient(matching).expect("matching client managed");
        assert_eq!(jwm.scratchpads.get("term"), Some(&matching_key));
        assert!(jwm.state.clients[matching_key].state.is_floating);
        assert!(jwm.scratchpad_pending.is_empty());
    }

    #[test]
    fn normal_unmanage_returns_a_minimized_window_to_visible_withdrawn_state() {
        let mut backend = ClientSpyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let window = WindowId::from_raw(0x8101);
        let (client, _monitor, monitor_num) = add_minimized_client(&mut jwm, window);
        jwm.schedule_hidden_client_park_retry(client, std::time::Instant::now());
        assert!(jwm.has_hidden_client_park_retry(client));
        jwm.active_minimized_preview = Some((monitor_num, window));
        backend.property_ops.hidden.store(true, Ordering::Relaxed);
        backend.property_ops.wm_state.store(
            i64::from(crate::jwm::types::ICONIC_STATE),
            Ordering::Relaxed,
        );

        jwm.unmanage(&mut backend, Some(client), false).unwrap();

        assert!(!jwm.state.clients.contains_key(client));
        assert!(!jwm.has_hidden_client_park_retry(client));
        assert_eq!(jwm.active_minimized_preview, None);
        assert_eq!(backend.previews, vec![(None, None)]);
        assert_eq!(backend.dock_targets, vec![(window, None)]);
        assert!(
            backend.minimized.is_empty(),
            "unmanage must not start restore"
        );
        assert!(!backend.property_ops.hidden.load(Ordering::Relaxed));
        assert_eq!(
            backend.property_ops.wm_state.load(Ordering::Relaxed),
            i64::from(WITHDRAWN_STATE)
        );
        assert!(!wm_state_or_ewmh_is_minimized(
            backend.property_ops.wm_state.load(Ordering::Relaxed),
            backend.property_ops.hidden.load(Ordering::Relaxed),
        ));
        assert_eq!(
            *backend
                .property_ops
                .writes
                .lock()
                .expect("protocol writes lock"),
            vec![
                ProtocolWrite::Hidden(false),
                ProtocolWrite::WmState(i64::from(WITHDRAWN_STATE)),
            ]
        );
        assert_eq!(
            *backend
                .property_ops
                .restore_accesses
                .lock()
                .expect("restore accesses lock"),
            vec![RestoreAccess::Clear(window)]
        );
        let changes = backend
            .window_ops
            .changes
            .lock()
            .expect("window changes lock");
        assert!(changes.iter().any(|(candidate, changes)| {
            *candidate == window && changes.x == Some(420) && changes.border_width == Some(3)
        }));
    }

    #[test]
    fn unmap_before_destroy_stops_at_the_first_confirmed_dead_window_request() {
        let mut backend = ClientSpyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let window = WindowId::from_raw(0x8103);
        let (client, _, monitor) = add_minimized_client(&mut jwm, window);
        jwm.active_minimized_preview = Some((monitor, window));
        backend
            .window_ops
            .destroyed_on_release
            .store(true, Ordering::Relaxed);

        jwm.unmapnotify(&mut backend, window, false).unwrap();

        assert!(!jwm.state.clients.contains_key(client));
        assert!(!jwm.has_hidden_client_park_retry(client));
        assert_eq!(backend.previews, vec![(None, None)]);
        assert_eq!(backend.dock_targets, vec![(window, None)]);
        assert_eq!(*backend.window_ops.event_masks.lock().unwrap(), [window]);
        assert!(backend.window_ops.changes.lock().unwrap().is_empty());
        assert!(backend.window_ops.ungrabs.lock().unwrap().is_empty());
        assert!(backend.property_ops.writes.lock().unwrap().is_empty());
        assert!(
            backend
                .property_ops
                .restore_accesses
                .lock()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn event_release_error_does_not_skip_the_live_window_handoff() {
        let mut backend = ClientSpyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let window = WindowId::from_raw(0x8104);
        let (client, _, _) = add_minimized_client(&mut jwm, window);
        backend
            .window_ops
            .fail_event_release
            .store(true, Ordering::Relaxed);

        jwm.unmanage(&mut backend, Some(client), false).unwrap();

        assert_eq!(*backend.window_ops.ungrabs.lock().unwrap(), [window]);
        assert_eq!(
            *backend.property_ops.restore_accesses.lock().unwrap(),
            [RestoreAccess::Clear(window)]
        );
        assert_eq!(
            *backend.property_ops.writes.lock().unwrap(),
            [
                ProtocolWrite::Hidden(false),
                ProtocolWrite::WmState(i64::from(WITHDRAWN_STATE)),
            ]
        );
    }

    #[test]
    fn destroyed_unmanage_only_releases_jwm_and_compositor_ownership() {
        let mut backend = ClientSpyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let window = WindowId::from_raw(0x8102);
        let (client, _monitor, monitor_num) = add_minimized_client(&mut jwm, window);
        jwm.active_minimized_preview = Some((monitor_num, window));
        backend.property_ops.hidden.store(true, Ordering::Relaxed);
        backend.property_ops.wm_state.store(
            i64::from(crate::jwm::types::ICONIC_STATE),
            Ordering::Relaxed,
        );

        jwm.unmanage(&mut backend, Some(client), true).unwrap();

        assert!(!jwm.state.clients.contains_key(client));
        assert_eq!(jwm.active_minimized_preview, None);
        assert_eq!(backend.previews, vec![(None, None)]);
        assert_eq!(backend.dock_targets, vec![(window, None)]);
        assert!(backend.minimized.is_empty());
        assert!(backend.property_ops.hidden.load(Ordering::Relaxed));
        assert_eq!(
            backend.property_ops.wm_state.load(Ordering::Relaxed),
            i64::from(crate::jwm::types::ICONIC_STATE)
        );
        assert!(
            backend
                .property_ops
                .writes
                .lock()
                .expect("protocol writes lock")
                .is_empty()
        );
        assert!(
            backend
                .property_ops
                .restore_accesses
                .lock()
                .expect("restore accesses lock")
                .is_empty(),
            "DestroyNotify must not issue a private-property request against the dead window"
        );
        assert!(
            backend
                .window_ops
                .changes
                .lock()
                .expect("window changes lock")
                .is_empty()
        );
        assert!(
            backend
                .window_ops
                .event_masks
                .lock()
                .expect("event masks lock")
                .is_empty()
        );
        assert!(
            backend
                .window_ops
                .ungrabs
                .lock()
                .expect("ungrabs lock")
                .is_empty()
        );
    }

    #[test]
    fn x11_restore_that_remains_parked_rolls_back_and_can_be_retried() {
        let mut backend = ClientSpyBackend::new();
        backend.supports_client_list = true;
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let window = WindowId::from_raw(0x8103);
        let (client_key, _monitor, monitor_num) = add_minimized_client(&mut jwm, window);
        {
            let client = &mut jwm.state.clients[client_key];
            client.state.is_floating = true;
            client.geometry.floating_x = 420;
            client.geometry.floating_y = 80;
            client.geometry.floating_w = 640;
            client.geometry.floating_h = 480;
        }
        let snapshot = MinimizedRestoreState {
            tags: 1,
            monitor_num,
            visible_rect: MinimizedRestoreRect {
                x: 420,
                y: 80,
                w: 640,
                h: 480,
            },
            is_floating: true,
            is_drag_floating: false,
            floating_rect: Some(MinimizedRestoreRect {
                x: 420,
                y: 80,
                w: 640,
                h: 480,
            }),
            is_pip: false,
            pip_restore_sticky: false,
            old_state: false,
            fullscreen_restore_rect: None,
            minimized_order: 17,
        };
        *backend
            .property_ops
            .minimized_restore
            .lock()
            .expect("minimized restore lock") = Some(snapshot);
        backend.property_ops.hidden.store(true, Ordering::Relaxed);
        backend.property_ops.wm_state.store(
            i64::from(crate::jwm::types::ICONIC_STATE),
            Ordering::Relaxed,
        );
        *backend
            .window_ops
            .reported_geometry
            .lock()
            .expect("reported geometry lock") = Some(Geometry {
            x: -1600,
            y: 80,
            w: 640,
            h: 480,
            border: 0,
        });
        backend
            .window_ops
            .ignore_positions
            .store(true, Ordering::Relaxed);

        assert!(
            jwm.set_client_minimized(&mut backend, client_key, false)
                .is_err()
        );
        let client = &jwm.state.clients[client_key];
        assert!(client.state.is_hidden);
        assert_eq!(client.state.minimized_order, 17);
        assert_eq!(
            client.geometry.hidden_restore_rect,
            Some(Rect::new(420, 80, 640, 480))
        );
        assert_eq!(
            *backend
                .property_ops
                .minimized_restore
                .lock()
                .expect("minimized restore lock"),
            Some(snapshot),
            "failed unpark must retain the recovery snapshot"
        );
        assert!(backend.property_ops.hidden.load(Ordering::Relaxed));
        assert_eq!(
            backend.property_ops.wm_state.load(Ordering::Relaxed),
            i64::from(crate::jwm::types::ICONIC_STATE)
        );
        assert!(backend.minimized.is_empty());

        backend
            .window_ops
            .ignore_positions
            .store(false, Ordering::Relaxed);
        assert!(
            jwm.set_client_minimized(&mut backend, client_key, false)
                .unwrap()
        );
        let client = &jwm.state.clients[client_key];
        assert!(!client.state.is_hidden);
        assert_eq!(client.state.minimized_order, 0);
        assert_eq!(client.geometry.x, 420);
        assert_eq!(backend.minimized, vec![(window, false)]);
        assert!(
            backend
                .property_ops
                .minimized_restore
                .lock()
                .expect("minimized restore lock")
                .is_none()
        );
    }

    #[test]
    fn adopted_iconic_client_stays_offscreen_until_an_explicit_restore() {
        for (index, has_compositor) in [true, false].into_iter().enumerate() {
            let mut backend = ClientSpyBackend::new();
            backend.has_compositor = has_compositor;
            backend.property_ops.wm_state.store(
                i64::from(crate::jwm::types::ICONIC_STATE),
                Ordering::Relaxed,
            );
            let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
            let desktop_left = jwm.desktop_left_edge();
            let window = WindowId::from_raw(0x8200 + index as u64);
            let geometry = Geometry {
                x: desktop_left.saturating_sub(1600),
                y: 90,
                w: 640,
                h: 480,
                border: 0,
            };

            jwm.manage(&mut backend, window, &geometry).unwrap();

            let client_key = jwm.wintoclient(window).expect("managed iconic client");
            let client = &jwm.state.clients[client_key];
            let total_width = client.total_width().max(1);
            assert!(client.state.is_hidden);
            assert_ne!(client.state.minimized_order, 0);
            assert!(client.geometry.hidden_x.is_some());
            assert!(client.geometry.x.saturating_add(total_width) <= desktop_left);
            assert!(
                client
                    .geometry
                    .hidden_restore_rect
                    .is_some_and(|restore| restore.x.saturating_add(total_width) > desktop_left)
            );

            let configures = backend
                .window_ops
                .configures
                .lock()
                .expect("window configures lock");
            assert!(
                configures
                    .iter()
                    .any(|(candidate, ..)| *candidate == window)
            );
            assert!(configures.iter().all(|(candidate, x, _, width, _)| {
                *candidate != window
                    || x.saturating_add(i32::try_from(*width).unwrap_or(i32::MAX)) <= desktop_left
            }));
            drop(configures);

            let positions = backend
                .window_ops
                .positions
                .lock()
                .expect("window positions lock");
            assert!(positions.iter().all(|(candidate, x, _)| {
                *candidate != window || x.saturating_add(total_width) <= desktop_left
            }));
            drop(positions);

            let changes = backend
                .window_ops
                .changes
                .lock()
                .expect("window changes lock");
            assert!(changes.iter().all(|(candidate, changes)| {
                *candidate != window
                    || changes
                        .x
                        .is_none_or(|x| x.saturating_add(total_width) <= desktop_left)
            }));
            assert_eq!(backend.minimized, vec![(window, true)]);

            let normalized = backend
                .property_ops
                .minimized_restore
                .lock()
                .expect("minimized restore lock")
                .expect("legacy Iconic client must gain a restart snapshot");
            let restore = client
                .geometry
                .hidden_restore_rect
                .expect("legacy fallback restore slot");
            assert_eq!(normalized.minimized_order, client.state.minimized_order);
            assert_eq!(
                normalized.visible_rect,
                MinimizedRestoreRect {
                    x: restore.x,
                    y: restore.y,
                    w: restore.w,
                    h: restore.h,
                }
            );
            assert_eq!(
                *backend
                    .property_ops
                    .restore_accesses
                    .lock()
                    .expect("restore accesses lock"),
                vec![
                    RestoreAccess::Get(window),
                    RestoreAccess::Set(window, normalized),
                ]
            );
        }
    }

    #[test]
    fn hidden_secondary_bar_stays_outside_vertically_stacked_outputs() {
        let mut backend = ClientSpyBackend::new();
        backend.has_compositor = false;
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let upper = jwm.state.monitor_order[0];
        let upper_monitor = jwm.state.monitors.get_mut(upper).unwrap();
        upper_monitor.geometry.m_x = 0;
        upper_monitor.geometry.m_y = 0;
        upper_monitor.geometry.m_w = 1920;
        upper_monitor.geometry.m_h = 1080;
        let mut lower_monitor = jwm.createmon_numbered(false, 1, None);
        lower_monitor.geometry.m_x = 0;
        lower_monitor.geometry.m_y = 1080;
        lower_monitor.geometry.m_w = 1920;
        lower_monitor.geometry.m_h = 1080;
        let lower = jwm.insert_monitor(lower_monitor);
        let window = WindowId::from_raw(0x82fe);
        let mut bar = WMClient::new(window);
        bar.mon = Some(lower);
        bar.state.is_dock = true;
        bar.geometry.x = 0;
        bar.geometry.y = 1080;
        bar.geometry.w = 1920;
        bar.geometry.h = CONFIG.load().status_bar_height();
        bar.geometry.border_w = 0;
        let key = jwm.insert_client(bar);

        let assert_parked = |jwm: &Jwm, backend: &ClientSpyBackend| {
            let bar = &jwm.state.clients[key];
            assert!(
                i64::from(bar.geometry.x) + i64::from(bar.total_width())
                    <= i64::from(jwm.desktop_left_edge()),
                "a hidden lower-output bar must not cover the upper output"
            );
            let changes = backend.window_ops.changes.lock().unwrap();
            let (changed_window, changes) = changes.last().unwrap();
            assert_eq!(*changed_window, window);
            assert_eq!(changes.x, Some(bar.geometry.x));
            assert_eq!(changes.y, Some(bar.geometry.y));
        };
        jwm.position_secondary_bar_on_monitor(&mut backend, key, window, 1)
            .unwrap();
        assert_parked(&jwm, &backend);
        let count = backend.window_ops.changes.lock().unwrap().len();
        jwm.position_secondary_bar_on_monitor(&mut backend, key, window, 1)
            .unwrap();
        assert_eq!(backend.window_ops.changes.lock().unwrap().len(), count);

        // A new left-most output invalidates the previous parking coordinate.
        jwm.state.monitors[upper].geometry.m_x = -4096;
        jwm.position_secondary_bar_on_monitor(&mut backend, key, window, 1)
            .unwrap();
        assert_parked(&jwm, &backend);

        let pertag = jwm.state.monitors[lower].pertag.as_mut().unwrap();
        pertag.show_bars[pertag.cur_tag] = true;
        jwm.position_secondary_bar_on_monitor(&mut backend, key, window, 1)
            .unwrap();
        let bar = &jwm.state.clients[key];
        let pad = CONFIG.load().status_bar_padding();
        assert_eq!((bar.geometry.x, bar.geometry.y), (pad, 1080 + pad));
        assert_eq!(bar.geometry.h, CONFIG.load().status_bar_height());
    }

    #[test]
    fn restart_refreshes_visible_floating_and_maximize_restore_slots() {
        for maximized in [false, true] {
            let mut backend = ClientSpyBackend::new();
            let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
            let monitor = jwm.state.monitor_order[0];
            let window = WindowId::from_raw(0x82fd);
            let original = Rect::new(100, 120, 640, 480);
            let mut client = WMClient::new(window);
            client.mon = Some(monitor);
            client.state.tags = 1;
            client.state.is_floating = true;
            client.geometry.x = original.x;
            client.geometry.y = original.y;
            client.geometry.w = original.w;
            client.geometry.h = original.h;
            client.geometry.floating_x = original.x;
            client.geometry.floating_y = original.y;
            client.geometry.floating_w = original.w;
            client.geometry.floating_h = original.h;
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, monitor);
            if maximized {
                jwm.set_client_maximized(
                    &mut backend,
                    key,
                    MaximizeAxes::BOTH,
                    crate::core::maximize::MaximizeOrigin::User,
                )
                .unwrap();
                assert_eq!(
                    backend
                        .property_ops
                        .get_maximize_restore_state(window)
                        .unwrap()
                        .unwrap()
                        .restore_rect
                        .x,
                    original.x
                );
            } else {
                jwm.sync_floating_restore_property(&mut backend, key);
                assert_eq!(
                    backend
                        .property_ops
                        .get_floating_restore_state(window)
                        .unwrap()
                        .unwrap()
                        .floating_rect
                        .x,
                    original.x
                );
            }

            // Exercise the production monitor-transfer path: it rebases
            // both live floating geometry and the pre-maximize return slot.
            jwm.add_monitor(crate::jwm::monitor::test_support::output(
                2, 4000, 0, 1920, 1080,
            ));
            let target = *jwm.state.monitor_order.last().unwrap();
            jwm.sendmon(&mut backend, Some(key), Some(target));
            let client = &jwm.state.clients[key];
            assert_eq!(client.mon, Some(target));
            let moved = if maximized {
                client.geometry.maximize_restore_rect.unwrap()
            } else {
                Rect::new(
                    client.geometry.floating_x,
                    client.geometry.floating_y,
                    client.geometry.floating_w,
                    client.geometry.floating_h,
                )
            };
            assert_ne!(moved, original, "the return slot must have migrated");
            jwm.is_restarting.store(true, Ordering::SeqCst);
            jwm.cleanup_all_clients_x11_state(&mut backend).unwrap();
            let persisted = if maximized {
                backend
                    .property_ops
                    .get_maximize_restore_state(window)
                    .unwrap()
                    .unwrap()
                    .restore_rect
            } else {
                backend
                    .property_ops
                    .get_floating_restore_state(window)
                    .unwrap()
                    .unwrap()
                    .floating_rect
            };
            assert_eq!(
                Rect::new(persisted.x, persisted.y, persisted.w, persisted.h),
                moved,
                "restart must persist the latest visible restore slot, maximized={maximized}"
            );
        }
    }

    #[test]
    fn native_new_window_staging_is_overflow_safe_and_outside_the_complete_desktop() {
        let mut backend = ClientSpyBackend::new();
        backend.has_compositor = false;
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        // This deliberately made the former `x + 2 * s_w` expression panic
        // in debug builds before it had a chance to stage the client.
        jwm.s_w = i32::MAX;
        let desktop_left = jwm.desktop_left_edge();
        let window = WindowId::from_raw(0x82ff);
        let mut client = WMClient::new(window);
        client.geometry.x = i32::MAX - 8;
        client.geometry.y = 90;
        client.geometry.w = 640;
        client.geometry.h = 480;
        let client_key = jwm.insert_client(client);

        jwm.setup_client_window(&mut backend, client_key).unwrap();

        let client = &jwm.state.clients[client_key];
        let total_width = client.total_width().max(1);
        let changes = backend
            .window_ops
            .changes
            .lock()
            .expect("window changes lock");
        let staging_x = changes
            .iter()
            .find_map(|(candidate, changes)| (*candidate == window).then_some(changes.x).flatten())
            .expect("native setup staging configure");
        assert!(staging_x.saturating_add(total_width) <= desktop_left);
        assert!(client.geometry.hidden_x.is_none());
        assert!(client.geometry.hidden_restore_rect.is_none());
    }

    #[test]
    fn native_decoration_hints_apply_before_map_and_reconcile_live_deletions() {
        let mut backend = ClientSpyBackend::new();
        backend.has_compositor = false;
        backend
            .property_ops
            .motif_borderless
            .store(true, Ordering::Relaxed);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let window = WindowId::from_raw(0x8300);
        let geometry = Geometry {
            x: 160,
            y: 90,
            w: 640,
            h: 480,
            border: 0,
        };

        jwm.manage(&mut backend, window, &geometry).unwrap();

        let client_key = jwm.wintoclient(window).expect("managed CSD client");
        let client = &jwm.state.clients[client_key];
        assert!(client.state.no_decorations);
        assert_eq!(client.geometry.border_w, 0);
        assert!(
            backend
                .window_ops
                .decorations
                .lock()
                .expect("window decorations lock")
                .iter()
                .filter(|(candidate, _)| *candidate == window)
                .all(|(_, border)| *border == 0),
            "the native border must never appear before or after MapWindow"
        );

        backend
            .property_ops
            .motif_borderless
            .store(false, Ordering::Relaxed);
        jwm.handle_motif_hints_change(&mut backend, client_key)
            .unwrap();
        let expected = CONFIG.load().border_px();
        assert!(!jwm.state.clients[client_key].state.no_decorations);
        assert_eq!(
            jwm.state.clients[client_key].geometry.border_w,
            expected as i32
        );
        assert_eq!(
            backend
                .window_ops
                .decorations
                .lock()
                .expect("window decorations lock")
                .last(),
            Some(&(window, expected))
        );

        backend
            .property_ops
            .gtk_client_frame
            .store(true, Ordering::Relaxed);
        jwm.handle_gtk_frame_extents_change(&mut backend, client_key)
            .unwrap();
        assert_eq!(
            backend.toolkit_frames.last(),
            Some(&(window, [8, 8, 28, 8]))
        );
        assert!(jwm.state.clients[client_key].state.no_decorations);
        assert_eq!(jwm.state.clients[client_key].geometry.border_w, 0);
        assert_eq!(
            backend
                .window_ops
                .decorations
                .lock()
                .expect("window decorations lock")
                .last(),
            Some(&(window, 0))
        );

        jwm.setfullscreen(&mut backend, client_key, true).unwrap();
        backend
            .property_ops
            .gtk_client_frame
            .store(false, Ordering::Relaxed);
        jwm.handle_gtk_frame_extents_change(&mut backend, client_key)
            .unwrap();
        assert_eq!(backend.toolkit_frames.last(), Some(&(window, [0; 4])));
        let client = &jwm.state.clients[client_key];
        assert!(client.state.is_fullscreen);
        assert_eq!(client.geometry.border_w, 0);
        assert_eq!(client.geometry.old_border_w, expected as i32);

        jwm.setfullscreen(&mut backend, client_key, false).unwrap();
        assert_eq!(
            jwm.state.clients[client_key].geometry.border_w, expected as i32,
            "leaving fullscreen must restore the border policy adopted while fullscreen"
        );
    }

    #[test]
    fn native_external_dock_is_floating_focusless_and_never_gets_a_server_border() {
        let mut backend = ClientSpyBackend::new();
        backend.has_compositor = false;
        backend
            .property_ops
            .dock_type
            .store(true, Ordering::Relaxed);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let window = WindowId::from_raw(0x8301);

        jwm.manage(
            &mut backend,
            window,
            &Geometry {
                x: 0,
                y: 0,
                w: 1920,
                h: 32,
                border: 0,
            },
        )
        .unwrap();

        let client_key = jwm.wintoclient(window).expect("managed external Dock");
        let client = &jwm.state.clients[client_key];
        assert!(client.state.is_dock);
        assert!(client.state.is_floating);
        assert!(client.state.never_focus);
        assert_eq!(client.geometry.border_w, 0);
        assert!(
            backend
                .window_ops
                .decorations
                .lock()
                .expect("window decorations lock")
                .iter()
                .filter(|(candidate, _)| *candidate == window)
                .all(|(_, border)| *border == 0)
        );
    }

    #[test]
    fn legacy_iconic_adoption_survives_restart_snapshot_write_failure() {
        let mut backend = ClientSpyBackend::new();
        backend.property_ops.wm_state.store(
            i64::from(crate::jwm::types::ICONIC_STATE),
            Ordering::Relaxed,
        );
        backend
            .property_ops
            .fail_restore_set
            .store(true, Ordering::Relaxed);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let desktop_left = jwm.desktop_left_edge();
        let window = WindowId::from_raw(0x8299);
        let geometry = Geometry {
            x: desktop_left.saturating_sub(1600),
            y: 90,
            w: 640,
            h: 480,
            border: 0,
        };

        jwm.manage(&mut backend, window, &geometry).unwrap();

        let client_key = jwm
            .wintoclient(window)
            .expect("managed legacy Iconic client");
        let client = &jwm.state.clients[client_key];
        assert!(client.state.is_hidden);
        assert_ne!(client.state.minimized_order, 0);
        assert!(client.geometry.hidden_restore_rect.is_some());
        assert!(client.geometry.x.saturating_add(client.total_width()) <= desktop_left);
        assert!(
            backend
                .property_ops
                .minimized_restore
                .lock()
                .expect("minimized restore lock")
                .is_none()
        );
        let accesses = backend
            .property_ops
            .restore_accesses
            .lock()
            .expect("restore accesses lock");
        assert_eq!(accesses.len(), 2);
        assert_eq!(accesses[0], RestoreAccess::Get(window));
        assert!(matches!(accesses[1], RestoreAccess::Set(candidate, _) if candidate == window));
    }

    #[test]
    fn restart_snapshot_restores_floating_pip_state_and_stable_order() {
        let mut backend = ClientSpyBackend::new();
        backend.property_ops.wm_state.store(
            i64::from(crate::jwm::types::ICONIC_STATE),
            Ordering::Relaxed,
        );
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let monitor_num = jwm.state.monitors[monitor].num;
        let area = jwm.monitor_work_area(monitor).expect("monitor work area");
        let visible = MinimizedRestoreRect {
            x: area.x + 35,
            y: area.y + 45,
            w: 420,
            h: 260,
        };
        let floating = MinimizedRestoreRect {
            x: area.x + 90,
            y: area.y + 80,
            w: 960,
            h: 700,
        };
        let adopted_order = 9_000_000_000_u64;
        let snapshot = MinimizedRestoreState {
            tags: 0b100,
            monitor_num,
            visible_rect: visible,
            is_floating: true,
            is_drag_floating: true,
            floating_rect: Some(floating),
            is_pip: true,
            pip_restore_sticky: true,
            old_state: true,
            fullscreen_restore_rect: None,
            minimized_order: adopted_order,
        };
        *backend
            .property_ops
            .minimized_restore
            .lock()
            .expect("minimized restore lock") = Some(snapshot);

        let desktop_left = jwm.desktop_left_edge();
        let window = WindowId::from_raw(0x8301);
        let geometry = Geometry {
            x: desktop_left.saturating_sub(2000),
            y: visible.y,
            w: visible.w as u32,
            h: visible.h as u32,
            border: 0,
        };
        jwm.manage(&mut backend, window, &geometry).unwrap();

        let client_key = jwm.wintoclient(window).expect("adopted PiP client");
        let client = &jwm.state.clients[client_key];
        assert_eq!(client.mon, Some(monitor));
        assert_eq!(client.state.tags, snapshot.tags & CONFIG.load().tagmask());
        assert_eq!(client.state.minimized_order, adopted_order);
        assert!(client.state.is_hidden);
        assert!(client.state.is_floating);
        assert!(client.state.is_drag_floating);
        assert!(client.state.is_pip);
        assert!(client.state.is_sticky);
        assert!(client.state.pip_restore_sticky);
        assert!(client.state.old_state);
        assert_eq!(
            client.geometry.hidden_restore_rect,
            Some(Rect::new(visible.x, visible.y, visible.w, visible.h))
        );
        assert_eq!(
            (
                client.geometry.floating_x,
                client.geometry.floating_y,
                client.geometry.floating_w,
                client.geometry.floating_h,
            ),
            (floating.x, floating.y, floating.w, floating.h)
        );
        assert!(client.geometry.x.saturating_add(client.total_width()) <= desktop_left);
        assert_eq!(backend.pips, vec![(window, true)]);
        assert_eq!(backend.minimized, vec![(window, true)]);
        assert_eq!(
            *backend
                .property_ops
                .minimized_restore
                .lock()
                .expect("minimized restore lock"),
            Some(snapshot),
            "normalization must retain PiP's small visible rect and separate exit geometry"
        );
        assert!(
            crate::jwm::window_state::next_minimized_order().expect("minimized order capacity")
                > adopted_order,
            "new Dock orders must advance past an adopted restart order"
        );

        assert!(
            jwm.set_client_minimized(&mut backend, client_key, false)
                .unwrap()
        );
        let client = &jwm.state.clients[client_key];
        assert_eq!(
            Rect::new(
                client.geometry.x,
                client.geometry.y,
                client.geometry.w,
                client.geometry.h,
            ),
            Rect::new(visible.x, visible.y, visible.w, visible.h)
        );
        assert!(jwm.set_client_pip(&mut backend, client_key, false).unwrap());
        let client = &jwm.state.clients[client_key];
        assert!(!client.state.is_pip);
        assert!(client.state.is_floating);
        assert!(client.state.is_sticky);
        assert!(!client.state.pip_restore_sticky);
        assert_eq!(
            Rect::new(
                client.geometry.x,
                client.geometry.y,
                client.geometry.w,
                client.geometry.h,
            ),
            Rect::new(floating.x, floating.y, floating.w, floating.h)
        );
        assert_eq!(backend.pips, vec![(window, true), (window, false)]);
        assert!(
            backend
                .property_ops
                .minimized_restore
                .lock()
                .expect("minimized restore lock")
                .is_none()
        );
    }

    #[test]
    fn physically_unmapped_iconic_adoption_keeps_v1_restore_rect_separate_from_server_geometry() {
        let mut backend = ClientSpyBackend::new();
        backend.supports_client_list = true;
        backend.property_ops.wm_state.store(
            i64::from(crate::jwm::types::ICONIC_STATE),
            Ordering::Relaxed,
        );
        backend
            .window_ops
            .force_unmapped
            .store(true, Ordering::Relaxed);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let monitor_num = jwm.state.monitors[monitor].num;
        let area = jwm.monitor_work_area(monitor).expect("monitor work area");
        let visible = MinimizedRestoreRect {
            x: area.x + 180,
            y: area.y + 120,
            w: 760,
            h: 540,
        };
        let snapshot = MinimizedRestoreState {
            tags: jwm.state.monitors[monitor].get_active_tags(),
            monitor_num,
            visible_rect: visible,
            is_floating: true,
            is_drag_floating: false,
            floating_rect: Some(visible),
            is_pip: false,
            pip_restore_sticky: false,
            old_state: true,
            fullscreen_restore_rect: None,
            minimized_order: 9_000_000_075,
        };
        *backend
            .property_ops
            .minimized_restore
            .lock()
            .expect("minimized restore lock") = Some(snapshot);
        let desktop_left = jwm.desktop_left_edge();
        let server_geometry = Geometry {
            x: desktop_left.saturating_sub(9000),
            y: -7100,
            w: 123,
            h: 77,
            border: 5,
        };
        *backend
            .window_ops
            .reported_geometry
            .lock()
            .expect("reported geometry lock") = Some(server_geometry);
        let window = WindowId::from_raw(0x8309);

        jwm.manage(&mut backend, window, &server_geometry).unwrap();

        let client_key = jwm.wintoclient(window).expect("adopted Iconic client");
        let client = &jwm.state.clients[client_key];
        assert!(client.state.is_hidden);
        assert_eq!(
            client.geometry.hidden_restore_rect,
            Some(Rect::new(visible.x, visible.y, visible.w, visible.h)),
            "the durable V1 rect, not the server's parking rect, is the restore target"
        );
        let parked = backend.window_ops.get_geometry(window).unwrap();
        assert!(x11_geometry_fully_left_of_desktop(parked, desktop_left));
        assert_eq!(
            (parked.y, parked.w, parked.h),
            (visible.y, visible.w as u32, visible.h as u32)
        );
        assert_eq!(
            backend
                .property_ops
                .minimized_restore
                .lock()
                .expect("minimized restore lock")
                .expect("normalized V1")
                .visible_rect,
            visible
        );

        assert!(
            jwm.set_client_minimized(&mut backend, client_key, false)
                .unwrap()
        );
        let client = &jwm.state.clients[client_key];
        assert_eq!(
            Rect::new(
                client.geometry.x,
                client.geometry.y,
                client.geometry.w,
                client.geometry.h,
            ),
            Rect::new(visible.x, visible.y, visible.w, visible.h)
        );
    }

    #[test]
    fn hostile_restart_order_is_rebased_without_losing_restore_geometry() {
        let mut backend = ClientSpyBackend::new();
        backend.property_ops.wm_state.store(
            i64::from(crate::jwm::types::ICONIC_STATE),
            Ordering::Relaxed,
        );
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let monitor_num = jwm.state.monitors[monitor].num;
        let active_tags = jwm.state.monitors[monitor].get_active_tags();
        let area = jwm.monitor_work_area(monitor).expect("monitor work area");
        let visible = MinimizedRestoreRect {
            x: area.x + 73,
            y: area.y + 51,
            w: 640,
            h: 420,
        };
        let advertised_order = crate::backend::api::MAX_MINIMIZED_RESTORE_ORDER;
        let snapshot = MinimizedRestoreState {
            tags: active_tags,
            monitor_num,
            visible_rect: visible,
            is_floating: true,
            is_drag_floating: false,
            floating_rect: Some(visible),
            is_pip: false,
            pip_restore_sticky: false,
            old_state: true,
            fullscreen_restore_rect: None,
            minimized_order: advertised_order,
        };
        *backend
            .property_ops
            .minimized_restore
            .lock()
            .expect("minimized restore lock") = Some(snapshot);

        let desktop_left = jwm.desktop_left_edge();
        let window = WindowId::from_raw(0x8308);
        let geometry = Geometry {
            x: desktop_left.saturating_sub(2200),
            y: visible.y,
            w: visible.w as u32,
            h: visible.h as u32,
            border: 0,
        };
        jwm.manage(&mut backend, window, &geometry).unwrap();

        let client_key = jwm.wintoclient(window).expect("adopted Iconic client");
        let client = &jwm.state.clients[client_key];
        assert!(client.state.is_hidden);
        assert_ne!(client.state.minimized_order, advertised_order);
        assert!(
            (1..=crate::jwm::window_state::MAX_RECOVERED_MINIMIZED_ORDER)
                .contains(&client.state.minimized_order)
        );
        assert_eq!(
            client.geometry.hidden_restore_rect,
            Some(Rect::new(visible.x, visible.y, visible.w, visible.h))
        );

        let normalized = backend
            .property_ops
            .minimized_restore
            .lock()
            .expect("minimized restore lock")
            .expect("adoption rewrites the normalized snapshot");
        assert_eq!(normalized.visible_rect, visible);
        assert_eq!(normalized.minimized_order, client.state.minimized_order);
    }

    #[test]
    fn fullscreen_property_wins_over_pip_snapshot_without_exposing_iconic_geometry() {
        let mut backend = ClientSpyBackend::new();
        backend.property_ops.wm_state.store(
            i64::from(crate::jwm::types::ICONIC_STATE),
            Ordering::Relaxed,
        );
        backend
            .property_ops
            .fullscreen
            .store(true, Ordering::Relaxed);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let monitor_num = jwm.state.monitors[monitor].num;
        let area = jwm.monitor_work_area(monitor).expect("monitor work area");
        let pip_rect = MinimizedRestoreRect {
            x: area.x + area.w - 430,
            y: area.y + area.h - 280,
            w: 420,
            h: 270,
        };
        let before_pip = MinimizedRestoreRect {
            x: area.x + 110,
            y: area.y + 85,
            w: 880,
            h: 640,
        };
        let snapshot = MinimizedRestoreState {
            tags: jwm.state.monitors[monitor].get_active_tags(),
            monitor_num,
            visible_rect: pip_rect,
            is_floating: true,
            is_drag_floating: false,
            floating_rect: Some(before_pip),
            is_pip: true,
            pip_restore_sticky: true,
            old_state: false,
            fullscreen_restore_rect: None,
            minimized_order: 9_000_000_050,
        };
        *backend
            .property_ops
            .minimized_restore
            .lock()
            .expect("minimized restore lock") = Some(snapshot);

        let desktop_left = jwm.desktop_left_edge();
        let window = WindowId::from_raw(0x8306);
        let geometry = Geometry {
            x: desktop_left.saturating_sub(pip_rect.w.saturating_mul(2)),
            y: pip_rect.y,
            w: pip_rect.w as u32,
            h: pip_rect.h as u32,
            border: 0,
        };
        jwm.manage(&mut backend, window, &geometry).unwrap();

        let client_key = jwm.wintoclient(window).expect("adopted fullscreen client");
        let client = &jwm.state.clients[client_key];
        assert!(client.state.is_hidden);
        assert!(client.state.is_fullscreen);
        assert!(!client.state.is_pip);
        assert!(!client.state.pip_restore_sticky);
        assert!(client.state.is_sticky);
        assert!(!client.state.old_state);
        assert_eq!(
            Rect::new(
                client.geometry.old_x,
                client.geometry.old_y,
                client.geometry.old_w,
                client.geometry.old_h,
            ),
            Rect::new(before_pip.x, before_pip.y, before_pip.w, before_pip.h,)
        );
        assert_eq!(backend.pips, vec![(window, false)]);
        assert!(
            backend
                .window_ops
                .configures
                .lock()
                .expect("window configures lock")
                .iter()
                .all(|(candidate, x, _, width, _)| {
                    *candidate != window
                        || x.saturating_add(i32::try_from(*width).unwrap_or(i32::MAX))
                            <= desktop_left
                })
        );
        let normalized = backend
            .property_ops
            .minimized_restore
            .lock()
            .expect("minimized restore lock")
            .expect("normalized fullscreen snapshot");
        assert!(!normalized.is_pip);
        assert!(!normalized.pip_restore_sticky);
        assert_eq!(normalized.fullscreen_restore_rect, Some(before_pip));

        assert!(
            jwm.set_client_minimized(&mut backend, client_key, false)
                .unwrap()
        );
        jwm.setfullscreen(&mut backend, client_key, false).unwrap();
        let client = &jwm.state.clients[client_key];
        assert!(!client.state.is_hidden);
        assert!(!client.state.is_fullscreen);
        assert!(!client.state.is_pip);
        assert!(!client.state.is_floating);
        assert!(client.state.is_sticky);
    }

    #[test]
    fn fullscreen_snapshot_adoption_never_configures_the_iconic_window_onscreen() {
        let mut backend = ClientSpyBackend::new();
        backend.property_ops.wm_state.store(
            i64::from(crate::jwm::types::ICONIC_STATE),
            Ordering::Relaxed,
        );
        backend
            .property_ops
            .fullscreen
            .store(true, Ordering::Relaxed);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let monitor_num = jwm.state.monitors[monitor].num;
        let active_tags = jwm.state.monitors[monitor].get_active_tags();
        let mon = &jwm.state.monitors[monitor];
        let fullscreen = MinimizedRestoreRect {
            x: mon.geometry.m_x,
            y: mon.geometry.m_y,
            w: mon.geometry.m_w,
            h: mon.geometry.m_h,
        };
        let before_fullscreen = MinimizedRestoreRect {
            x: mon.geometry.w_x + 160,
            y: mon.geometry.w_y + 110,
            w: 980,
            h: 720,
        };
        let snapshot = MinimizedRestoreState {
            tags: active_tags,
            monitor_num,
            visible_rect: fullscreen,
            is_floating: true,
            is_drag_floating: false,
            floating_rect: Some(before_fullscreen),
            is_pip: false,
            pip_restore_sticky: false,
            old_state: true,
            fullscreen_restore_rect: Some(before_fullscreen),
            minimized_order: 9_000_000_100,
        };
        *backend
            .property_ops
            .minimized_restore
            .lock()
            .expect("minimized restore lock") = Some(snapshot);

        let desktop_left = jwm.desktop_left_edge();
        let window = WindowId::from_raw(0x8302);
        let geometry = Geometry {
            x: desktop_left.saturating_sub(fullscreen.w.saturating_mul(2)),
            y: fullscreen.y,
            w: fullscreen.w as u32,
            h: fullscreen.h as u32,
            border: 0,
        };
        jwm.manage(&mut backend, window, &geometry).unwrap();

        let client_key = jwm.wintoclient(window).expect("adopted fullscreen client");
        let client = &jwm.state.clients[client_key];
        assert!(client.state.is_hidden);
        assert!(client.state.is_fullscreen);
        assert_eq!(
            client.geometry.hidden_restore_rect,
            Some(Rect::new(
                fullscreen.x,
                fullscreen.y,
                fullscreen.w,
                fullscreen.h,
            ))
        );
        assert_eq!(
            Rect::new(
                client.geometry.old_x,
                client.geometry.old_y,
                client.geometry.old_w,
                client.geometry.old_h,
            ),
            Rect::new(
                before_fullscreen.x,
                before_fullscreen.y,
                before_fullscreen.w,
                before_fullscreen.h,
            )
        );
        let configures = backend
            .window_ops
            .configures
            .lock()
            .expect("window configures lock");
        assert!(
            configures
                .iter()
                .any(|(candidate, ..)| *candidate == window)
        );
        assert!(configures.iter().all(|(candidate, x, _, width, _)| {
            *candidate != window
                || x.saturating_add(i32::try_from(*width).unwrap_or(i32::MAX)) <= desktop_left
        }));
        drop(configures);
        let changes = backend
            .window_ops
            .changes
            .lock()
            .expect("window changes lock");
        assert!(changes.iter().all(|(candidate, changes)| {
            *candidate != window
                || changes
                    .x
                    .is_none_or(|x| x.saturating_add(fullscreen.w) <= desktop_left)
        }));
        drop(changes);

        assert!(
            jwm.set_client_minimized(&mut backend, client_key, false)
                .unwrap()
        );
        assert_eq!(
            jwm.state.clients[client_key].geometry.hidden_restore_rect,
            None
        );
        assert_eq!(
            Rect::new(
                jwm.state.clients[client_key].geometry.x,
                jwm.state.clients[client_key].geometry.y,
                jwm.state.clients[client_key].geometry.w,
                jwm.state.clients[client_key].geometry.h,
            ),
            Rect::new(fullscreen.x, fullscreen.y, fullscreen.w, fullscreen.h,)
        );
        jwm.setfullscreen(&mut backend, client_key, false).unwrap();
        assert_eq!(
            Rect::new(
                jwm.state.clients[client_key].geometry.x,
                jwm.state.clients[client_key].geometry.y,
                jwm.state.clients[client_key].geometry.w,
                jwm.state.clients[client_key].geometry.h,
            ),
            Rect::new(
                before_fullscreen.x,
                before_fullscreen.y,
                before_fullscreen.w,
                before_fullscreen.h,
            )
        );
    }

    /// Regression: a fullscreen window rests in its `old_state`, and a
    /// minimized promoted window is snapshotted resting tiled there. Re-entering
    /// fullscreen from the atom on manage recorded the snapshot's (fullscreen)
    /// `is_floating` as the resting state and the snapshot's `old_state` was
    /// skipped, so the adopted maximize was applied as a floating one and the
    /// window came back floating instead of to its tile.
    #[test]
    fn fullscreen_snapshot_adoption_keeps_the_tiled_resting_state() {
        let mut backend = ClientSpyBackend::new();
        backend.property_ops.wm_state.store(
            i64::from(crate::jwm::types::ICONIC_STATE),
            Ordering::Relaxed,
        );
        backend
            .property_ops
            .fullscreen
            .store(true, Ordering::Relaxed);
        backend
            .property_ops
            .maximized_vert
            .store(true, Ordering::Relaxed);
        backend
            .property_ops
            .maximized_horz
            .store(true, Ordering::Relaxed);
        // A named window is layout-managed; an anonymous one floats.
        set_class(&backend, "FullscreenProbe", "fullscreen-probe");
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let monitor_num = jwm.state.monitors[monitor].num;
        let active_tags = jwm.state.monitors[monitor].get_active_tags();
        let mon = &jwm.state.monitors[monitor];
        let fullscreen = MinimizedRestoreRect {
            x: mon.geometry.m_x,
            y: mon.geometry.m_y,
            w: mon.geometry.m_w,
            h: mon.geometry.m_h,
        };
        let before_fullscreen = MinimizedRestoreRect {
            x: mon.geometry.w_x,
            y: mon.geometry.w_y,
            w: mon.geometry.w_w / 2,
            h: mon.geometry.w_h,
        };
        // As `minimized_restore_snapshot` writes a promoted fullscreen
        // window: fullscreen's `is_floating`, the tiled resting state.
        let snapshot = MinimizedRestoreState {
            tags: active_tags,
            monitor_num,
            visible_rect: fullscreen,
            is_floating: true,
            is_drag_floating: false,
            floating_rect: Some(before_fullscreen),
            is_pip: false,
            pip_restore_sticky: false,
            old_state: false,
            fullscreen_restore_rect: Some(before_fullscreen),
            minimized_order: 9_000_000_200,
        };
        *backend
            .property_ops
            .minimized_restore
            .lock()
            .expect("minimized restore lock") = Some(snapshot);

        let desktop_left = jwm.desktop_left_edge();
        let window = WindowId::from_raw(0x8310);
        let geometry = Geometry {
            x: desktop_left.saturating_sub(fullscreen.w.saturating_mul(2)),
            y: fullscreen.y,
            w: fullscreen.w as u32,
            h: fullscreen.h as u32,
            border: 0,
        };
        jwm.manage(&mut backend, window, &geometry).unwrap();

        let client_key = jwm.wintoclient(window).expect("adopted fullscreen client");
        let client = &jwm.state.clients[client_key];
        assert!(client.state.is_hidden);
        assert!(client.state.is_fullscreen);
        assert!(!client.state.old_state, "the window rests tiled");
        // A tiled window under fullscreen has no floating slot to maximize
        // into: the adopted maximize is refused and its atoms cleared.
        assert!(!client.state.maximized_axes().any());
        assert!(!client.state.maximize_restore_tiled);
        assert!(!backend.property_ops.maximized_vert.load(Ordering::Relaxed));
        assert!(!backend.property_ops.maximized_horz.load(Ordering::Relaxed));

        assert!(
            jwm.set_client_minimized(&mut backend, client_key, false)
                .unwrap()
        );
        jwm.setfullscreen(&mut backend, client_key, false).unwrap();
        let client = &jwm.state.clients[client_key];
        assert!(!client.state.is_fullscreen);
        assert!(!client.state.is_floating, "it returns to its tile");
    }

    #[test]
    fn normal_state_still_parked_with_a_snapshot_recovers_interrupted_restore() {
        let mut backend = ClientSpyBackend::new();
        backend.property_ops.wm_state.store(
            i64::from(crate::jwm::types::NORMAL_STATE),
            Ordering::Relaxed,
        );
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let monitor_num = jwm.state.monitors[monitor].num;
        let active_tags = jwm.state.monitors[monitor].get_active_tags();
        let area = jwm.monitor_work_area(monitor).expect("monitor work area");
        let visible = MinimizedRestoreRect {
            x: area.x + 210,
            y: area.y + 130,
            w: 780,
            h: 560,
        };
        let floating = MinimizedRestoreRect {
            x: area.x + 190,
            y: area.y + 115,
            w: 820,
            h: 590,
        };
        let snapshot = MinimizedRestoreState {
            tags: active_tags,
            monitor_num,
            visible_rect: visible,
            is_floating: true,
            is_drag_floating: true,
            floating_rect: Some(floating),
            is_pip: false,
            pip_restore_sticky: false,
            old_state: true,
            fullscreen_restore_rect: None,
            minimized_order: 9_000_000_150,
        };
        *backend
            .property_ops
            .minimized_restore
            .lock()
            .expect("minimized restore lock") = Some(snapshot);
        let desktop_left = jwm.desktop_left_edge();
        let window = WindowId::from_raw(0x8305);
        let geometry = Geometry {
            x: desktop_left.saturating_sub(1800),
            y: visible.y,
            w: visible.w as u32,
            h: visible.h as u32,
            border: 0,
        };

        jwm.manage(&mut backend, window, &geometry).unwrap();

        let client_key = jwm.wintoclient(window).expect("recovered restore client");
        let client = &jwm.state.clients[client_key];
        assert!(!client.state.is_hidden);
        assert_eq!(client.state.minimized_order, 0);
        assert_eq!(client.mon, Some(monitor));
        assert_eq!(client.state.tags, snapshot.tags & CONFIG.load().tagmask());
        assert!(client.state.is_floating);
        assert!(client.state.is_drag_floating);
        assert!(client.state.old_state);
        assert_eq!(
            Rect::new(
                client.geometry.x,
                client.geometry.y,
                client.geometry.w,
                client.geometry.h,
            ),
            Rect::new(visible.x, visible.y, visible.w, visible.h)
        );
        assert_eq!(
            (
                client.geometry.floating_x,
                client.geometry.floating_y,
                client.geometry.floating_w,
                client.geometry.floating_h,
            ),
            (floating.x, floating.y, floating.w, floating.h)
        );
        assert!(backend.minimized.is_empty());
        assert!(
            backend
                .property_ops
                .minimized_restore
                .lock()
                .expect("minimized restore lock")
                .is_none()
        );
        assert_eq!(
            *backend
                .property_ops
                .restore_accesses
                .lock()
                .expect("restore accesses lock"),
            vec![RestoreAccess::Get(window), RestoreAccess::Clear(window)]
        );
        assert!(
            backend
                .window_ops
                .configures
                .lock()
                .expect("window configures lock")
                .iter()
                .filter(|(candidate, ..)| *candidate == window)
                .all(|(_, x, _, width, _)| {
                    x.saturating_add(i32::try_from(*width).unwrap_or(i32::MAX)) > desktop_left
                }),
            "interrupted restore must configure the semantic target, not the parking x"
        );
    }

    #[test]
    fn normal_onscreen_client_discards_a_stale_snapshot_without_adopting_it() {
        let mut backend = ClientSpyBackend::new();
        backend.property_ops.wm_state.store(
            i64::from(crate::jwm::types::NORMAL_STATE),
            Ordering::Relaxed,
        );
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let monitor_num = jwm.state.monitors[monitor].num;
        let area = jwm.monitor_work_area(monitor).expect("monitor work area");
        let stale = MinimizedRestoreState {
            tags: 0b1000,
            monitor_num,
            visible_rect: MinimizedRestoreRect {
                x: area.x + 400,
                y: area.y + 300,
                w: 500,
                h: 350,
            },
            is_floating: true,
            is_drag_floating: false,
            floating_rect: Some(MinimizedRestoreRect {
                x: area.x + 420,
                y: area.y + 320,
                w: 470,
                h: 320,
            }),
            is_pip: false,
            pip_restore_sticky: false,
            old_state: true,
            fullscreen_restore_rect: None,
            minimized_order: 9_000_000_151,
        };
        *backend
            .property_ops
            .minimized_restore
            .lock()
            .expect("minimized restore lock") = Some(stale);
        let server = Rect::new(area.x + 25, area.y + 35, 640, 480);
        let window = WindowId::from_raw(0x8306);
        let geometry = Geometry {
            x: server.x,
            y: server.y,
            w: server.w as u32,
            h: server.h as u32,
            border: 0,
        };

        jwm.manage(&mut backend, window, &geometry).unwrap();

        let client_key = jwm.wintoclient(window).expect("normal client");
        let client = &jwm.state.clients[client_key];
        assert!(!client.state.is_hidden);
        assert_eq!(client.state.minimized_order, 0);
        assert_eq!(client.geometry.x, server.x);
        assert_eq!(client.geometry.y, server.y);
        assert_eq!(
            *backend
                .property_ops
                .restore_accesses
                .lock()
                .expect("restore accesses lock"),
            vec![RestoreAccess::Clear(window)]
        );
        assert!(
            backend
                .property_ops
                .minimized_restore
                .lock()
                .expect("minimized restore lock")
                .is_none()
        );
    }

    #[test]
    fn seamless_restart_refreshes_moved_hidden_state_without_clearing_it() {
        let mut backend = ClientSpyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let window = WindowId::from_raw(0x8303);
        let (client_key, monitor, monitor_num) = add_minimized_client(&mut jwm, window);
        let refreshed_visible = Rect::new(610, 175, 710, 515);
        {
            let client = &mut jwm.state.clients[client_key];
            client.state.tags = 0b1000;
            client.state.minimized_order = 9_000_000_200;
            client.state.is_floating = true;
            client.geometry.hidden_restore_rect = Some(refreshed_visible);
            client.geometry.floating_x = 630;
            client.geometry.floating_y = 195;
            client.geometry.floating_w = 680;
            client.geometry.floating_h = 470;
        }
        let stale = MinimizedRestoreState {
            tags: 1,
            monitor_num,
            visible_rect: MinimizedRestoreRect {
                x: 10,
                y: 20,
                w: 300,
                h: 200,
            },
            is_floating: false,
            is_drag_floating: false,
            floating_rect: None,
            is_pip: false,
            pip_restore_sticky: false,
            old_state: false,
            fullscreen_restore_rect: None,
            minimized_order: 17,
        };
        *backend
            .property_ops
            .minimized_restore
            .lock()
            .expect("minimized restore lock") = Some(stale);
        backend.property_ops.hidden.store(true, Ordering::Relaxed);
        backend.property_ops.wm_state.store(
            i64::from(crate::jwm::types::ICONIC_STATE),
            Ordering::Relaxed,
        );
        jwm.is_restarting.store(true, Ordering::SeqCst);

        jwm.cleanup_all_clients_x11_state(&mut backend).unwrap();

        let expected = MinimizedRestoreState {
            tags: 0b1000,
            monitor_num,
            visible_rect: MinimizedRestoreRect {
                x: refreshed_visible.x,
                y: refreshed_visible.y,
                w: refreshed_visible.w,
                h: refreshed_visible.h,
            },
            is_floating: true,
            is_drag_floating: false,
            floating_rect: Some(MinimizedRestoreRect {
                x: 630,
                y: 195,
                w: 680,
                h: 470,
            }),
            is_pip: false,
            pip_restore_sticky: false,
            old_state: false,
            fullscreen_restore_rect: None,
            minimized_order: 9_000_000_200,
        };
        assert_eq!(
            *backend
                .property_ops
                .minimized_restore
                .lock()
                .expect("minimized restore lock"),
            Some(expected)
        );
        assert_eq!(
            *backend
                .property_ops
                .restore_accesses
                .lock()
                .expect("restore accesses lock"),
            vec![RestoreAccess::Set(window, expected)]
        );
        assert!(jwm.state.clients[client_key].state.is_hidden);
        assert_eq!(jwm.state.clients[client_key].mon, Some(monitor));
        assert!(backend.property_ops.hidden.load(Ordering::Relaxed));
        assert_eq!(
            backend.property_ops.wm_state.load(Ordering::Relaxed),
            i64::from(crate::jwm::types::ICONIC_STATE)
        );
    }

    #[test]
    fn normal_shutdown_clears_restart_state_and_returns_hidden_window_visible() {
        let mut backend = ClientSpyBackend::new();
        backend.supports_client_list = true;
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let window = WindowId::from_raw(0x8304);
        let (client_key, _monitor, monitor_num) = add_minimized_client(&mut jwm, window);
        let snapshot = MinimizedRestoreState {
            tags: 1,
            monitor_num,
            visible_rect: MinimizedRestoreRect {
                x: 420,
                y: 80,
                w: 640,
                h: 480,
            },
            is_floating: false,
            is_drag_floating: false,
            floating_rect: None,
            is_pip: false,
            pip_restore_sticky: false,
            old_state: false,
            fullscreen_restore_rect: None,
            minimized_order: 17,
        };
        *backend
            .property_ops
            .minimized_restore
            .lock()
            .expect("minimized restore lock") = Some(snapshot);
        backend.property_ops.hidden.store(true, Ordering::Relaxed);
        backend.property_ops.wm_state.store(
            i64::from(crate::jwm::types::ICONIC_STATE),
            Ordering::Relaxed,
        );

        jwm.cleanup_all_clients_x11_state(&mut backend).unwrap();

        let client = &jwm.state.clients[client_key];
        assert!(!client.state.is_hidden);
        assert_eq!(client.state.minimized_order, 0);
        assert_eq!(client.geometry.x, 420);
        assert!(
            backend
                .property_ops
                .minimized_restore
                .lock()
                .expect("minimized restore lock")
                .is_none()
        );
        assert_eq!(
            *backend
                .property_ops
                .restore_accesses
                .lock()
                .expect("restore accesses lock"),
            vec![RestoreAccess::Clear(window)]
        );
        assert!(!backend.property_ops.hidden.load(Ordering::Relaxed));
        assert_eq!(
            backend.property_ops.wm_state.load(Ordering::Relaxed),
            i64::from(WITHDRAWN_STATE)
        );
    }

    fn prepare_initially_iconic_x11(backend: &mut ClientSpyBackend) -> (Jwm, Geometry, i32) {
        backend.supports_client_list = true;
        backend.property_ops.wm_state.store(
            i64::from(crate::jwm::types::ICONIC_STATE),
            Ordering::Relaxed,
        );
        backend
            .window_ops
            .force_unmapped
            .store(true, Ordering::Relaxed);
        let jwm = Jwm::new_with_runtime_backend(backend, "test").unwrap();
        let desktop_left = jwm.desktop_left_edge();
        let geometry = Geometry {
            x: desktop_left.saturating_add(240),
            y: 90,
            w: 640,
            h: 480,
            border: 0,
        };
        *backend
            .window_ops
            .reported_geometry
            .lock()
            .expect("reported geometry lock") = Some(geometry);
        backend
            .window_ops
            .initial_iconic_operations
            .lock()
            .expect("initial Iconic operations lock")
            .clear();
        backend
            .window_ops
            .attributes_calls
            .store(0, Ordering::Relaxed);
        backend
            .window_ops
            .geometry_calls
            .store(0, Ordering::Relaxed);

        (jwm, geometry, desktop_left)
    }

    fn manage_initially_iconic_x11(
        backend: &mut ClientSpyBackend,
        window: WindowId,
    ) -> (Jwm, ClientKey, i32) {
        let (mut jwm, geometry, desktop_left) = prepare_initially_iconic_x11(backend);

        jwm.manage(backend, window, &geometry).unwrap();
        let client_key = jwm.wintoclient(window).expect("managed Iconic client");
        (jwm, client_key, desktop_left)
    }

    #[test]
    fn initially_iconic_protocol_read_failures_stop_before_parking_or_mapping() {
        for (index, failed_read) in ["WM_STATE", "EWMH Hidden"].into_iter().enumerate() {
            let mut backend = ClientSpyBackend::new();
            let window = WindowId::from_raw(0x8410 + index as u64);
            let (mut jwm, geometry, _) = prepare_initially_iconic_x11(&mut backend);
            match failed_read {
                "WM_STATE" => backend
                    .property_ops
                    .fail_next_wm_state_read
                    .store(true, Ordering::Relaxed),
                "EWMH Hidden" => backend
                    .property_ops
                    .fail_next_hidden_read
                    .store(true, Ordering::Relaxed),
                _ => unreachable!(),
            }

            let error = jwm
                .manage(&mut backend, window, &geometry)
                .expect_err("an inconclusive minimized-state read must fail closed");

            assert!(error.to_string().contains(failed_read));
            assert!(jwm.wintoclient(window).is_none());
            assert!(
                backend
                    .window_ops
                    .maps
                    .lock()
                    .expect("window maps lock")
                    .is_empty()
            );
            assert!(backend.minimized.is_empty());
            assert!(backend.iconify_requests.is_empty());
            assert!(
                backend
                    .window_ops
                    .initial_iconic_operations
                    .lock()
                    .expect("initial Iconic operations lock")
                    .is_empty(),
                "no physical mutation may precede conclusive minimized-state reads"
            );
        }
    }

    #[test]
    fn initially_iconic_v1_read_failure_never_overwrites_or_maps_from_server_geometry() {
        let mut backend = ClientSpyBackend::new();
        let window = WindowId::from_raw(0x8412);
        let (mut jwm, geometry, _) = prepare_initially_iconic_x11(&mut backend);
        let monitor = jwm.state.monitor_order[0];
        let area = jwm.monitor_work_area(monitor).expect("monitor work area");
        let snapshot = MinimizedRestoreState {
            tags: jwm.state.monitors[monitor].get_active_tags(),
            monitor_num: jwm.state.monitors[monitor].num,
            visible_rect: MinimizedRestoreRect {
                x: area.x + 140,
                y: area.y + 100,
                w: 700,
                h: 500,
            },
            is_floating: true,
            is_drag_floating: false,
            floating_rect: None,
            is_pip: false,
            pip_restore_sticky: false,
            old_state: true,
            fullscreen_restore_rect: None,
            minimized_order: 9_000_000_076,
        };
        *backend
            .property_ops
            .minimized_restore
            .lock()
            .expect("minimized restore lock") = Some(snapshot);
        backend
            .property_ops
            .fail_restore_get
            .store(true, Ordering::Relaxed);

        let error = jwm
            .manage(&mut backend, window, &geometry)
            .expect_err("an unreadable V1 must stop adoption");

        assert!(error.to_string().contains("minimized restore read"));
        assert!(jwm.wintoclient(window).is_none());
        assert_eq!(
            *backend
                .property_ops
                .minimized_restore
                .lock()
                .expect("minimized restore lock"),
            Some(snapshot),
            "an unreadable V1 must not be replaced from server parking geometry"
        );
        assert_eq!(
            *backend
                .property_ops
                .restore_accesses
                .lock()
                .expect("restore accesses lock"),
            vec![RestoreAccess::Get(window)]
        );
        assert!(
            backend
                .window_ops
                .maps
                .lock()
                .expect("window maps lock")
                .is_empty()
        );
        assert!(backend.minimized.is_empty());
        assert!(backend.iconify_requests.is_empty());
    }

    #[test]
    fn initially_iconic_x11_client_is_mapped_captured_parked_then_iconified() {
        let mut backend = ClientSpyBackend::new();
        let window = WindowId::from_raw(0x8401);

        let (jwm, client_key, desktop_left) = manage_initially_iconic_x11(&mut backend, window);

        assert!(jwm.state.clients[client_key].state.is_hidden);
        assert_eq!(
            *backend.window_ops.maps.lock().expect("window maps lock"),
            vec![window]
        );
        assert_eq!(backend.minimized, vec![(window, true)]);
        assert_eq!(backend.iconify_requests, vec![window]);
        let operations = backend
            .window_ops
            .initial_iconic_operations
            .lock()
            .expect("initial Iconic operations lock")
            .clone();
        let map = operations
            .iter()
            .position(|operation| *operation == InitialIconicOperation::Map)
            .expect("MapWindow operation");
        let pre_map_configure = operations[..map]
            .iter()
            .rposition(|operation| matches!(operation, InitialIconicOperation::Configure { .. }))
            .expect("pre-map parking ConfigureWindow");
        let pre_map_geometry = operations[..map]
            .iter()
            .rposition(|operation| matches!(operation, InitialIconicOperation::Geometry { .. }))
            .expect("pre-map parking geometry readback");
        let post_map_attributes = operations[map + 1..]
            .iter()
            .position(|operation| {
                matches!(
                    operation,
                    InitialIconicOperation::Attributes { viewable: true }
                )
            })
            .map(|position| position + map + 1)
            .expect("post-map attributes readback");
        let post_map_geometry = operations[post_map_attributes + 1..]
            .iter()
            .position(|operation| matches!(operation, InitialIconicOperation::Geometry { .. }))
            .map(|position| position + post_map_attributes + 1)
            .expect("post-map geometry readback");
        let capture = operations
            .iter()
            .position(|operation| *operation == InitialIconicOperation::Capture)
            .expect("compositor capture request");
        let iconify = operations
            .iter()
            .position(|operation| *operation == InitialIconicOperation::Iconify)
            .expect("Iconic admission request");
        assert!(
            pre_map_configure < pre_map_geometry
                && pre_map_geometry < map
                && map < post_map_attributes
                && post_map_attributes < post_map_geometry
                && post_map_geometry < capture
                && capture < iconify,
            "unexpected initial Iconic operation order: {operations:?}"
        );
        for operation in operations.iter().filter(|operation| {
            matches!(
                operation,
                InitialIconicOperation::Configure { .. } | InitialIconicOperation::Geometry { .. }
            )
        }) {
            let (x, width) = match *operation {
                InitialIconicOperation::Configure { x, width }
                | InitialIconicOperation::Geometry { x, width } => (x, width),
                _ => unreachable!(),
            };
            assert!(
                x.saturating_add(i32::try_from(width).unwrap_or(i32::MAX)) <= desktop_left,
                "initial Iconic operation reached the desktop: {operation:?}; {operations:?}"
            );
        }
        let (observed_window, mapped, captured, geometry) = backend.iconify_observations[0];
        assert_eq!(observed_window, window);
        assert!(mapped, "the adopted client must be mapped before admission");
        assert!(captured, "the retained visual must exist before admission");
        assert!(x11_geometry_fully_left_of_desktop(geometry, desktop_left));
        assert!(
            backend
                .window_ops
                .focuses
                .lock()
                .expect("window focuses lock")
                .is_empty(),
            "adopting an Iconic client must not focus it"
        );
        assert!(
            !backend
                .window_ops
                .get_window_attributes(window)
                .unwrap()
                .map_state_viewable,
            "successful admission models true ICCCM IconicState"
        );
    }

    #[test]
    fn initially_iconic_pre_map_parking_failure_never_maps_or_captures() {
        let mut backend = ClientSpyBackend::new();
        backend
            .window_ops
            .ignore_positions
            .store(true, Ordering::Relaxed);
        let window = WindowId::from_raw(0x8402);
        let (mut jwm, geometry, desktop_left) = prepare_initially_iconic_x11(&mut backend);

        let error = jwm
            .manage(&mut backend, window, &geometry)
            .expect_err("an unverified parking ConfigureWindow must stop before MapWindow");

        let client_key = jwm.wintoclient(window).expect("staged Iconic client");
        assert!(jwm.state.clients[client_key].state.is_hidden);
        assert!(error.to_string().contains("remained inside the desktop"));
        assert!(
            backend
                .window_ops
                .maps
                .lock()
                .expect("window maps lock")
                .is_empty()
        );
        assert!(backend.window_ops.force_unmapped.load(Ordering::Relaxed));
        assert!(backend.minimized.is_empty());
        assert!(backend.iconify_requests.is_empty());
        assert!(
            !x11_geometry_fully_left_of_desktop(
                backend.window_ops.get_geometry(window).unwrap(),
                desktop_left
            ),
            "the injected server geometry should explain why mapping was refused"
        );
    }

    #[test]
    fn initially_iconic_post_map_attributes_failure_stays_mapped_and_parked_without_capture() {
        let mut backend = ClientSpyBackend::new();
        let window = WindowId::from_raw(0x8404);
        let (mut jwm, geometry, desktop_left) = prepare_initially_iconic_x11(&mut backend);
        backend
            .window_ops
            .fail_attributes_on_call
            .store(2, Ordering::Relaxed);

        let error = jwm
            .manage(&mut backend, window, &geometry)
            .expect_err("post-map attributes failure must stop before capture");

        assert!(error.to_string().contains("GetWindowAttributes"));
        assert_eq!(
            *backend.window_ops.maps.lock().expect("window maps lock"),
            vec![window]
        );
        assert!(
            backend
                .window_ops
                .get_window_attributes(window)
                .unwrap()
                .map_state_viewable,
            "a post-map verification failure must not unmap the only live fallback"
        );
        assert!(x11_geometry_fully_left_of_desktop(
            backend.window_ops.get_geometry(window).unwrap(),
            desktop_left
        ));
        assert!(backend.minimized.is_empty());
        assert!(backend.iconify_requests.is_empty());
        let operations = backend
            .window_ops
            .initial_iconic_operations
            .lock()
            .expect("initial Iconic operations lock");
        let map = operations
            .iter()
            .position(|operation| *operation == InitialIconicOperation::Map)
            .expect("MapWindow operation");
        let failure = operations
            .iter()
            .position(|operation| *operation == InitialIconicOperation::AttributesFailed)
            .expect("post-map attributes failure");
        assert!(map < failure, "operations: {operations:?}");
        assert!(!operations.contains(&InitialIconicOperation::Capture));
    }

    #[test]
    fn initially_iconic_post_map_geometry_failure_stays_mapped_and_parked_without_capture() {
        let mut backend = ClientSpyBackend::new();
        let window = WindowId::from_raw(0x8405);
        let (mut jwm, geometry, desktop_left) = prepare_initially_iconic_x11(&mut backend);
        backend
            .window_ops
            .fail_geometry_on_call
            .store(2, Ordering::Relaxed);

        let error = jwm
            .manage(&mut backend, window, &geometry)
            .expect_err("post-map geometry failure must stop before capture");

        assert!(error.to_string().contains("GetGeometry"));
        assert_eq!(
            *backend.window_ops.maps.lock().expect("window maps lock"),
            vec![window]
        );
        assert!(
            backend
                .window_ops
                .get_window_attributes(window)
                .unwrap()
                .map_state_viewable
        );
        assert!(x11_geometry_fully_left_of_desktop(
            backend.window_ops.get_geometry(window).unwrap(),
            desktop_left
        ));
        assert!(backend.minimized.is_empty());
        assert!(backend.iconify_requests.is_empty());
        let operations = backend
            .window_ops
            .initial_iconic_operations
            .lock()
            .expect("initial Iconic operations lock");
        let map = operations
            .iter()
            .position(|operation| *operation == InitialIconicOperation::Map)
            .expect("MapWindow operation");
        let attributes = operations[map + 1..]
            .iter()
            .position(|operation| {
                matches!(
                    operation,
                    InitialIconicOperation::Attributes { viewable: true }
                )
            })
            .map(|position| position + map + 1)
            .expect("post-map attributes readback");
        let failure = operations
            .iter()
            .position(|operation| *operation == InitialIconicOperation::GeometryFailed)
            .expect("post-map geometry failure");
        assert!(
            map < attributes && attributes < failure,
            "operations: {operations:?}"
        );
        assert!(!operations.contains(&InitialIconicOperation::Capture));
    }

    #[test]
    fn initially_iconic_already_mapped_verification_failure_remains_parked_without_capture() {
        let mut backend = ClientSpyBackend::new();
        let window = WindowId::from_raw(0x8406);
        let (mut jwm, geometry, desktop_left) = prepare_initially_iconic_x11(&mut backend);
        backend
            .window_ops
            .force_unmapped
            .store(false, Ordering::Relaxed);
        backend
            .window_ops
            .fail_geometry_on_call
            .store(1, Ordering::Relaxed);

        let error = jwm
            .manage(&mut backend, window, &geometry)
            .expect_err("mapped hidden clients must also pass the geometry barrier");

        let client_key = jwm.wintoclient(window).expect("staged Iconic client");
        assert!(jwm.state.clients[client_key].state.is_hidden);
        assert!(error.to_string().contains("GetGeometry"));
        assert!(
            backend
                .window_ops
                .maps
                .lock()
                .expect("window maps lock")
                .is_empty()
        );
        assert!(
            backend
                .window_ops
                .get_window_attributes(window)
                .unwrap()
                .map_state_viewable
        );
        assert!(x11_geometry_fully_left_of_desktop(
            backend.window_ops.get_geometry(window).unwrap(),
            desktop_left
        ));
        assert!(backend.minimized.is_empty());
        assert!(backend.iconify_requests.is_empty());
        let operations = backend
            .window_ops
            .initial_iconic_operations
            .lock()
            .expect("initial Iconic operations lock");
        assert!(!operations.contains(&InitialIconicOperation::Map));
        assert!(operations.contains(&InitialIconicOperation::GeometryFailed));
        assert!(!operations.contains(&InitialIconicOperation::Capture));
    }

    #[test]
    fn initially_iconic_request_failure_stays_hidden_mapped_and_retries() {
        let mut backend = ClientSpyBackend::new();
        backend.fail_next_iconify.store(true, Ordering::Relaxed);
        let window = WindowId::from_raw(0x8403);

        let (mut jwm, client_key, _) = manage_initially_iconic_x11(&mut backend, window);

        assert!(jwm.state.clients[client_key].state.is_hidden);
        assert!(
            backend
                .window_ops
                .get_window_attributes(window)
                .unwrap()
                .map_state_viewable
        );
        assert_eq!(backend.minimized, vec![(window, true)]);
        assert_eq!(backend.iconify_requests, vec![window]);

        assert!(
            !jwm.set_client_minimized(&mut backend, client_key, true)
                .unwrap(),
            "the retry must preserve the existing Dock incarnation"
        );
        assert_eq!(backend.minimized, vec![(window, true)]);
        assert_eq!(backend.iconify_requests, vec![window, window]);
        assert!(
            !backend
                .window_ops
                .get_window_attributes(window)
                .unwrap()
                .map_state_viewable
        );
    }

    fn assert_initially_minimized_ineligible_does_not_create_ghost(
        skip_taskbar: bool,
        dock_type: bool,
        swallowed: bool,
    ) {
        let mut backend = ClientSpyBackend::new();
        backend.supports_client_list = true;
        backend
            .property_ops
            .dock_type
            .store(dock_type, Ordering::Relaxed);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let window = WindowId::from_raw(
            0x8200 + u64::from(skip_taskbar) + 2 * u64::from(dock_type) + 4 * u64::from(swallowed),
        );
        let mut client = WMClient::new(window);
        client.state.is_hidden = true;
        client.state.minimized_order = 23;
        client.state.skip_taskbar = skip_taskbar;
        client.state.is_swallowed = swallowed;
        client.geometry.x = 120;
        client.geometry.old_x = 120;
        client.geometry.y = 80;
        client.geometry.w = 640;
        client.geometry.h = 480;
        let client_key = jwm.insert_client(client);

        jwm.manage_regular_client(&mut backend, client_key, None, false, MaximizeAxes::NONE)
            .unwrap();

        assert!(jwm.state.clients[client_key].state.is_hidden);
        assert!(!StatusBarBuilder::is_minimized_dock_eligible(
            &jwm.state.clients[client_key]
        ));
        assert!(backend.minimized.is_empty());
        assert_eq!(backend.dock_targets, vec![(window, None)]);
        assert!(backend.iconify_requests.is_empty());
    }

    #[test]
    fn initially_minimized_ineligible_clients_never_create_compositor_ghosts() {
        assert_initially_minimized_ineligible_does_not_create_ghost(true, false, false);
        assert_initially_minimized_ineligible_does_not_create_ghost(false, true, false);
        assert_initially_minimized_ineligible_does_not_create_ghost(false, false, true);
    }

    // ---- closed-placement memory ----------------------------------------

    fn second_output() -> crate::backend::api::OutputInfo {
        crate::backend::api::OutputInfo {
            id: crate::backend::common_define::OutputId(1),
            name: "Virtual-2".into(),
            x: 1920,
            y: 0,
            width: 1920,
            height: 1080,
            scale: 1.0,
            refresh_rate: 60_000,
            transform: 0,
            hdr_capable: false,
            hdr_metadata: None,
            identity: crate::backend::api::OutputIdentity::connector_only("Virtual-2"),
            physical_width_mm: 0,
            physical_height_mm: 0,
            preferred_width: 0,
            preferred_height: 0,
            preferred_refresh_mhz: 0,
        }
    }

    fn set_class(backend: &ClientSpyBackend, class: &str, instance: &str) {
        *backend.property_ops.class.lock().expect("class lock") =
            (instance.to_owned(), class.to_owned());
    }

    /// The test process itself: alive in `/proc`, with an ancestry (cargo,
    /// a shell, an init) that contains neither a managed client nor a JWM
    /// spawn, so a window carrying this PID is an external launch.
    fn external_pid() -> u32 {
        std::process::id()
    }

    fn manage_window(jwm: &mut Jwm, backend: &mut ClientSpyBackend, raw: u64) -> ClientKey {
        let window = WindowId::from_raw(raw);
        jwm.manage(
            backend,
            window,
            &Geometry {
                x: 10,
                y: 20,
                w: 640,
                h: 480,
                border: 0,
            },
        )
        .unwrap();
        jwm.wintoclient(window).expect("window managed")
    }

    #[test]
    fn desktop_windows_keep_their_own_output_and_leave_both_selections_alone() {
        for supports_client_list in [true, false] {
            let mut backend = ClientSpyBackend::new();
            backend.supports_client_list = supports_client_list;
            let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
            jwm.add_monitor(second_output());
            let first = jwm.state.monitor_order[0];
            let second = jwm.state.monitor_order[1];
            jwm.switch_to_monitor(&mut backend, second).unwrap();
            let right = manage_window(&mut jwm, &mut backend, 0x6701);
            jwm.switch_to_monitor(&mut backend, first).unwrap();
            let left = manage_window(&mut jwm, &mut backend, 0x6702);
            for (id, x, output) in [(0x6703, 1372, first), (0x6704, 3292, second)] {
                let win = WindowId::from_raw(id);
                backend
                    .property_ops
                    .popup_properties
                    .lock()
                    .unwrap()
                    .insert(win, (WindowType::Desktop, None));
                jwm.manage(
                    &mut backend,
                    win,
                    &Geometry {
                        x,
                        y: 76,
                        w: 460,
                        h: 261,
                        border: 0,
                    },
                )
                .unwrap();
                let widget = &jwm.state.clients[jwm.wintoclient(win).unwrap()];
                assert_eq!(widget.mon, Some(output));
                assert_eq!((widget.geometry.x, widget.geometry.y), (x, 76));
                assert!(widget.state.is_desktop);
                assert!(
                    !jwm.animations
                        .active
                        .contains_key(&jwm.wintoclient(win).unwrap())
                );
                jwm.arrange(&mut backend, None);
                assert_eq!(
                    jwm.state.clients[jwm.wintoclient(win).unwrap()].geometry.x,
                    x
                );
                assert_eq!(jwm.state.sel_mon, Some(first));
                assert_eq!(jwm.state.monitors[first].sel, Some(left));
                assert_eq!(jwm.state.monitors[second].sel, Some(right));
            }
            if !supports_client_list {
                // A layer is advertised before the client attaches its first
                // buffer. Its zero-area placeholder cannot win an overlap test.
                let win = WindowId::from_raw(0x6705);
                backend.property_ops.layer_info = Some(crate::backend::api::LayerSurfaceInfo {
                    output_origin: Some((1920, 0)),
                    ..Default::default()
                });
                backend
                    .property_ops
                    .popup_properties
                    .lock()
                    .unwrap()
                    .insert(win, (WindowType::Desktop, None));
                jwm.manage(
                    &mut backend,
                    win,
                    &Geometry {
                        x: 0,
                        y: 0,
                        w: 0,
                        h: 0,
                        border: 0,
                    },
                )
                .unwrap();
                assert_eq!(
                    jwm.state.clients[jwm.wintoclient(win).unwrap()].mon,
                    Some(second)
                );
                assert_eq!(jwm.state.sel_mon, Some(first));
                assert_eq!(jwm.state.monitors[first].sel, Some(left));
                assert_eq!(jwm.state.monitors[second].sel, Some(right));
            }
        }
    }

    #[test]
    fn manage_rereads_title_after_subscribing_before_initial_window_publication() {
        let mut backend = ClientSpyBackend::new();
        backend.supports_client_list = true;
        *backend.property_ops.title.lock().unwrap() = "JWM Files".into();
        let title = backend.property_ops.title.clone();
        *backend.window_ops.property_subscribe_hook.lock().unwrap() = Some(Box::new(move || {
            // No PropertyNotify is queued: this models a client update missed
            // between the initial title read and event subscription.
            assert_eq!(*title.lock().unwrap(), "JWM Files");
            *title.lock().unwrap() = "/tmp/revealed-folder — JWM Files".into();
        }));
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let key = manage_window(&mut jwm, &mut backend, 0x96ff);
        let expected = "/tmp/revealed-folder — JWM Files";
        assert!(
            backend
                .window_ops
                .property_subscribe_hook
                .lock()
                .unwrap()
                .is_none()
        );
        assert_eq!(jwm.state.clients[key].name, expected);
        let windows = jwm.query_windows(&backend);
        let window = windows
            .iter()
            .find(|window| window.id == jwm.state.clients[key].win.raw())
            .expect("managed window in IPC query");
        assert_eq!(window.name, expected);
    }

    fn manage_with_initial_stacking(
        raw: u64,
        above: bool,
        below: bool,
    ) -> (
        (i32, i32, i32, i32, i32),
        bool,
        bool,
        bool,
        bool,
        bool,
        Vec<ProtocolWrite>,
    ) {
        let mut backend = ClientSpyBackend::new();
        backend.property_ops.above.store(above, Ordering::Relaxed);
        backend.property_ops.below.store(below, Ordering::Relaxed);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let key = manage_window(&mut jwm, &mut backend, raw);
        let client = &jwm.state.clients[key];
        let writes = backend
            .property_ops
            .writes
            .lock()
            .expect("protocol writes lock")
            .clone();
        (
            (
                client.geometry.x,
                client.geometry.y,
                client.geometry.w,
                client.geometry.h,
                client.geometry.border_w,
            ),
            client.state.is_floating,
            client.state.is_hidden,
            client.state.is_above,
            client.state.is_below,
            backend.property_ops.below.load(Ordering::Relaxed),
            writes,
        )
    }

    #[test]
    fn manage_adopts_initial_above_and_below_without_changing_window_state() {
        let baseline = manage_with_initial_stacking(0x9700, false, false);
        let above = manage_with_initial_stacking(0x9701, true, false);
        let below = manage_with_initial_stacking(0x9702, false, true);
        let both = manage_with_initial_stacking(0x9703, true, true);

        for adopted in [&above, &below, &both] {
            assert_eq!(adopted.0, baseline.0, "stacking adoption changed geometry");
            assert_eq!(adopted.1, baseline.1, "stacking adoption changed floating");
            assert_eq!(adopted.2, baseline.2, "stacking adoption changed hidden");
        }
        assert_eq!((above.3, above.4), (true, false));
        assert_eq!((below.3, below.4), (false, true));
        assert_eq!((both.3, both.4), (true, false));
        assert!(!both.5, "conflicting public Below atom was not cleared");
        assert!(
            both.6.contains(&ProtocolWrite::Below(false)),
            "conflicting Above+Below was not normalized on the client"
        );
    }

    #[test]
    fn manage_adopts_initial_skip_flags_before_minimize_and_honors_dnd() {
        for dnd in [false, true] {
            let mut backend = ClientSpyBackend::new();
            for flag in [
                &backend.property_ops.hidden,
                &backend.property_ops.skip_pager,
                &backend.property_ops.skip_taskbar,
                &backend.property_ops.demands_attention,
            ] {
                flag.store(true, Ordering::Relaxed);
            }
            let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
            jwm.do_not_disturb = dnd;
            let key = manage_window(&mut jwm, &mut backend, 0x8271);
            let state = &jwm.state.clients[key].state;
            assert!(state.is_hidden && state.skip_pager && state.skip_taskbar);
            assert_eq!(state.demands_attention, !dnd);
            assert_eq!(state.is_urgent, !dnd);
            assert_eq!(
                backend
                    .property_ops
                    .demands_attention
                    .load(Ordering::Relaxed),
                !dnd
            );
        }
    }

    #[test]
    fn manage_adopts_initial_sticky_without_changing_window_state() {
        let baseline = manage_with_initial_sticky(0x9800, false);
        let sticky = manage_with_initial_sticky(0x9801, true);

        assert_eq!(sticky.0, baseline.0, "sticky adoption changed geometry");
        assert_eq!(sticky.1, baseline.1, "sticky adoption changed floating");
        assert_eq!(sticky.2, baseline.2, "sticky adoption changed hidden");
        assert!(!baseline.3);
        assert!(sticky.3);
    }

    fn manage_with_initial_sticky(
        raw: u64,
        sticky: bool,
    ) -> ((i32, i32, i32, i32, i32), bool, bool, bool) {
        let mut backend = ClientSpyBackend::new();
        backend.property_ops.sticky.store(sticky, Ordering::Relaxed);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let key = manage_window(&mut jwm, &mut backend, raw);
        let client = &jwm.state.clients[key];
        (
            (
                client.geometry.x,
                client.geometry.y,
                client.geometry.w,
                client.geometry.h,
                client.geometry.border_w,
            ),
            client.state.is_floating,
            client.state.is_hidden,
            client.state.is_sticky,
        )
    }

    /// What manage made of one window, for the maximize adoption tests.
    struct ManagedMaximize {
        live: Rect,
        border_w: i32,
        axes: MaximizeAxes,
        restore: Option<Rect>,
        is_floating: bool,
        /// `maximize_restore_tiled`: admission pulled it out of the layout.
        promoted: bool,
        work: Rect,
        writes: Vec<ProtocolWrite>,
        /// How often the window's monitor lists it.
        listed: usize,
    }

    /// Manage window `raw` in a fresh session. `preset` publishes both
    /// maximize atoms before the map, `dialog` reports a Dialog type (which
    /// floats) and `fixed` advertises min == max WM_NORMAL_HINTS.
    fn manage_with_initial_maximize(
        raw: u64,
        preset: bool,
        dialog: bool,
        fixed: bool,
    ) -> ManagedMaximize {
        manage_with_initial_maximize_in(raw, preset, dialog, fixed, false, None)
    }

    /// [`manage_with_initial_maximize`] with the selected monitor showing
    /// the FLOAT layout when `float_layout`, and an optional
    /// `_JWM_MAXIMIZE_RESTORE_V1` seed `(restore_rect, promoted)`.
    fn manage_with_initial_maximize_in(
        raw: u64,
        preset: bool,
        dialog: bool,
        fixed: bool,
        float_layout: bool,
        maximize_restore: Option<(MinimizedRestoreRect, bool)>,
    ) -> ManagedMaximize {
        let mut backend = ClientSpyBackend::new();
        backend
            .property_ops
            .maximized_vert
            .store(preset, Ordering::Relaxed);
        backend
            .property_ops
            .maximized_horz
            .store(preset, Ordering::Relaxed);
        backend
            .property_ops
            .dialog_type
            .store(dialog, Ordering::Relaxed);
        if fixed {
            *backend
                .property_ops
                .normal_hints
                .lock()
                .expect("normal hints lock") = Some(NormalHints {
                min_w: 400,
                min_h: 300,
                max_w: 400,
                max_h: 300,
                ..Default::default()
            });
        }
        if let Some((restore_rect, promoted)) = maximize_restore {
            *backend
                .property_ops
                .maximize_restore
                .lock()
                .expect("maximize restore lock") = Some(MaximizeRestoreState {
                restore_rect,
                promoted,
            });
        }
        // A window with no class, instance or title floats automatically;
        // name it so a Normal window really is layout-managed.
        set_class(&backend, "MaximizeProbe", "maximize-probe");
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        if float_layout {
            let monitor = jwm.state.sel_mon.expect("a selected monitor");
            jwm.state.monitors[monitor].lt =
                std::rc::Rc::new(crate::core::layout::LayoutEnum::FLOAT);
        }
        // `manage_window` unwraps: adoption must never fail the manage.
        let key = manage_window(&mut jwm, &mut backend, raw);
        let client = &jwm.state.clients[key];
        let monitor = client.mon.expect("managed on a monitor");
        ManagedMaximize {
            live: Rect::new(
                client.geometry.x,
                client.geometry.y,
                client.geometry.w,
                client.geometry.h,
            ),
            border_w: client.geometry.border_w,
            axes: client.state.maximized_axes(),
            restore: client.geometry.maximize_restore_rect,
            is_floating: client.state.is_floating,
            promoted: client.state.maximize_restore_tiled,
            work: jwm.maximize_work_area(monitor).expect("monitor work area"),
            writes: backend
                .property_ops
                .writes
                .lock()
                .expect("protocol writes lock")
                .clone(),
            listed: jwm.state.monitor_clients[monitor]
                .iter()
                .filter(|&&listed| listed == key)
                .count(),
        }
    }

    #[test]
    fn manage_adopts_pre_mapped_maximize_for_floating_clients_and_clears_it_for_tiled() {
        use crate::core::maximize::{initial_restore_rect, maximize_target};

        // A floating (Dialog) window adopts the pair: it fills the work area
        // and restores to where manage would have placed it.
        let dialog_baseline = manage_with_initial_maximize(0x9a00, false, true, false);
        let dialog = manage_with_initial_maximize(0x9a01, true, true, false);
        assert!(dialog_baseline.is_floating);
        assert!(dialog.is_floating);
        // Regression: the Dialog type floats the window before manage
        // attaches it, and the regrouping listed it a second time.
        assert_eq!((dialog_baseline.listed, dialog.listed), (1, 1));
        assert_eq!(dialog.axes, MaximizeAxes::BOTH);
        let placed = dialog_baseline.live;
        let expected_restore = initial_restore_rect(placed, dialog.work, dialog.border_w);
        assert_eq!(
            expected_restore, placed,
            "a 640x480 placement is not full-size, so it is the restore rect"
        );
        assert_eq!(dialog.restore, Some(expected_restore));
        assert_eq!(
            dialog.live,
            maximize_target(
                expected_restore,
                dialog.work,
                MaximizeAxes::BOTH,
                dialog.border_w
            )
        );
        assert!(
            dialog
                .writes
                .contains(&ProtocolWrite::Maximized(MaximizeAxes::BOTH))
        );

        // A layout-managed window refuses a client-set maximize: the atoms
        // are cleared and the window tiles exactly as without them.
        let tiled_baseline = manage_with_initial_maximize(0x9a02, false, false, false);
        let tiled = manage_with_initial_maximize(0x9a03, true, false, false);
        assert!(!tiled_baseline.is_floating);
        assert!(!tiled.is_floating);
        assert_eq!(tiled.axes, MaximizeAxes::NONE);
        assert_eq!(tiled.restore, None);
        assert!(
            tiled
                .writes
                .contains(&ProtocolWrite::Maximized(MaximizeAxes::NONE))
        );
        assert_eq!(tiled.live, tiled_baseline.live);
    }

    /// Regression: under the FLOAT layout admission promotes a tiled window
    /// that maps maximized (a restored browser session, a JWM restart), and
    /// the promotion's regrouping pushed the key before manage attached it.
    /// The attach then listed the window a second time, so focus cycling
    /// visited it twice and its close left a stale key in the monitor list.
    #[test]
    fn manage_lists_a_window_promoted_by_initial_maximize_under_float_layout_once() {
        let promoted = manage_with_initial_maximize_in(0x9a07, true, false, false, true, None);
        assert_eq!(promoted.axes, MaximizeAxes::BOTH, "FLOAT admits the pair");
        assert!(promoted.is_floating, "admission promoted the window");
        assert!(promoted.promoted, "the window remembers it left the layout");
        assert_eq!(promoted.listed, 1, "the monitor lists the window once");
        assert_eq!(
            promoted.live,
            maximize_target_for(&promoted),
            "the adopted maximize fills the work area"
        );

        // The other pre-attach float paths list the window once too.
        for (raw, dialog, fixed) in [(0x9a08, true, false), (0x9a09, false, true)] {
            let managed = manage_with_initial_maximize_in(raw, true, dialog, fixed, true, None);
            assert!(managed.is_floating);
            assert_eq!(managed.listed, 1, "{raw:#x} is listed once");
        }
    }

    /// Seamless X11 restart: `_JWM_MAXIMIZE_RESTORE_V1.promoted` re-admits a
    /// tiling-layout maximize that plain Adopt would refuse.
    #[test]
    fn manage_re_promotes_from_maximize_restore_property_under_tiling() {
        let hint = MinimizedRestoreRect {
            x: 120,
            y: 80,
            w: 640,
            h: 480,
        };
        let promoted =
            manage_with_initial_maximize_in(0x9a0b, true, false, false, false, Some((hint, true)));
        assert_eq!(promoted.axes, MaximizeAxes::BOTH);
        assert!(promoted.is_floating);
        assert!(promoted.promoted);
        assert_eq!(
            promoted.restore,
            Some(Rect::new(hint.x, hint.y, hint.w, hint.h))
        );
        assert_eq!(promoted.listed, 1);
        assert_eq!(promoted.live, maximize_target_for(&promoted));

        // Without the promoted flag, tiling still refuses.
        let refused =
            manage_with_initial_maximize_in(0x9a0c, true, false, false, false, Some((hint, false)));
        assert_eq!(refused.axes, MaximizeAxes::NONE);
        assert!(!refused.is_floating);
        assert!(!refused.promoted);
        assert_eq!(refused.restore, None);
    }

    /// Seamless X11 restart: `_JWM_FLOATING_V1` re-floats a tiled window that
    /// the previous process had hand-floated. Dialogs still float from type
    /// without needing the property.
    #[test]
    fn manage_adopts_hand_float_from_floating_restore_property() {
        let hint = MinimizedRestoreRect {
            x: 140,
            y: 90,
            w: 700,
            h: 500,
        };

        // Tiling + property → floating at the stored rect.
        let mut backend = ClientSpyBackend::new();
        *backend
            .property_ops
            .floating_restore
            .lock()
            .expect("floating restore lock") = Some(FloatingRestoreState {
            floating_rect: hint,
        });
        set_class(&backend, "FloatProbe", "float-probe");
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let key = manage_window(&mut jwm, &mut backend, 0x9b01);
        let client = &jwm.state.clients[key];
        assert!(client.state.is_floating);
        assert!(!client.state.is_drag_floating);
        assert_eq!(client.geometry.x, hint.x);
        assert_eq!(client.geometry.y, hint.y);
        assert_eq!(client.geometry.w, hint.w);
        assert_eq!(client.geometry.h, hint.h);
        assert_eq!(client.geometry.floating_x, hint.x);
        assert_eq!(client.geometry.floating_y, hint.y);
        assert_eq!(client.geometry.floating_w, hint.w);
        assert_eq!(client.geometry.floating_h, hint.h);
        let monitor = client.mon.expect("managed on a monitor");
        let listed = jwm.state.monitor_clients[monitor]
            .iter()
            .filter(|&&listed| listed == key)
            .count();
        assert_eq!(listed, 1);

        // No property → tiled.
        let tiled = manage_with_initial_maximize(0x9b02, false, false, false);
        assert!(!tiled.is_floating);

        // Dialog still floats without the property.
        let dialog = manage_with_initial_maximize(0x9b03, false, true, false);
        assert!(dialog.is_floating);
    }

    /// The live rect a BOTH maximize from `managed`'s restore rect fills.
    fn maximize_target_for(managed: &ManagedMaximize) -> Rect {
        crate::core::maximize::maximize_target(
            managed
                .restore
                .expect("a maximized window keeps a restore rect"),
            managed.work,
            MaximizeAxes::BOTH,
            managed.border_w,
        )
    }

    #[test]
    fn manage_clears_initial_maximized_atoms_on_fixed_size_clients() {
        let fixed = manage_with_initial_maximize(0x9a04, true, false, true);
        assert!(fixed.is_floating, "a fixed-size client floats");
        assert_eq!(
            fixed.listed, 1,
            "floating a fixed-size client lists it once"
        );
        assert_eq!(fixed.axes, MaximizeAxes::NONE);
        assert_eq!(fixed.restore, None);
        assert!(
            fixed
                .writes
                .contains(&ProtocolWrite::Maximized(MaximizeAxes::NONE))
        );
        assert!(
            !fixed
                .writes
                .contains(&ProtocolWrite::Maximized(MaximizeAxes::BOTH))
        );
    }

    /// Regression: a window that maps with `_NET_WM_STATE_FULLSCREEN` is
    /// floated by `setfullscreen` inside `updatewindowtype`, before manage
    /// attaches it. The regroup used to push the unattached key there, and
    /// the attach then listed the window a second time.
    #[test]
    fn manage_lists_a_window_mapped_fullscreen_once() {
        let mut backend = ClientSpyBackend::new();
        backend
            .property_ops
            .fullscreen
            .store(true, Ordering::Relaxed);
        set_class(&backend, "FullscreenProbe", "fullscreen-probe");
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();

        let key = manage_window(&mut jwm, &mut backend, 0x9a0a);
        let client = &jwm.state.clients[key];
        assert!(client.state.is_fullscreen);
        assert!(client.state.is_floating, "fullscreen floats the window");
        let monitor = client.mon.expect("managed on a monitor");
        let listed = jwm.state.monitor_clients[monitor]
            .iter()
            .filter(|&&listed| listed == key)
            .count();
        assert_eq!(listed, 1, "the monitor lists the window once");
    }

    #[test]
    fn manage_without_maximized_atoms_writes_no_maximize_state() {
        for (raw, dialog) in [(0x9a05, false), (0x9a06, true)] {
            let managed = manage_with_initial_maximize(raw, false, dialog, false);
            assert_eq!(managed.axes, MaximizeAxes::NONE);
            assert_eq!(managed.restore, None);
            assert!(
                !managed
                    .writes
                    .iter()
                    .any(|write| matches!(write, ProtocolWrite::Maximized(_))),
                "manage published maximize state nobody asked for: {:?}",
                managed.writes
            );
        }
    }

    fn active_tags(jwm: &Jwm, monitor: MonitorKey) -> u32 {
        jwm.state.monitors[monitor].get_active_tags()
    }

    /// Two monitors; the browser class was last closed on the second one's
    /// tag 3, and both monitors have since gone back to tag 1 with the
    /// first one selected.
    fn jwm_that_remembers_a_browser_on_the_second_monitor(
        backend: &mut ClientSpyBackend,
    ) -> (Jwm, MonitorKey, MonitorKey) {
        let mut jwm = Jwm::new_with_runtime_backend(backend, "test").unwrap();
        jwm.closed_placements.set_enabled_for_test(true);
        jwm.add_monitor(second_output());
        let first = jwm.state.monitor_order[0];
        let second = jwm.state.monitor_order[1];
        set_class(backend, "firefox", "Navigator");
        backend
            .property_ops
            .window_pid
            .store(external_pid(), Ordering::Relaxed);

        jwm.switch_to_monitor(backend, second).unwrap();
        jwm.view(backend, &crate::jwm::types::WMArgEnum::UInt(0b100))
            .unwrap();
        let browser = manage_window(&mut jwm, backend, 0x9101);
        assert_eq!(jwm.state.clients[browser].mon, Some(second));
        assert_eq!(jwm.state.clients[browser].state.tags, 0b100);
        assert!(jwm.state.clients[browser].state.remembers_closed_placement);
        assert!(jwm.closed_placements.is_empty());

        jwm.unmanage(backend, Some(browser), true).unwrap();
        assert!(!jwm.closed_placements.is_empty());

        jwm.view(backend, &crate::jwm::types::WMArgEnum::UInt(0b1))
            .unwrap();
        jwm.switch_to_monitor(backend, first).unwrap();
        assert_eq!(jwm.state.sel_mon, Some(first));
        assert_eq!(active_tags(&jwm, first), 0b1);
        assert_eq!(active_tags(&jwm, second), 0b1);
        (jwm, first, second)
    }

    /// A terminal the user is working in: managed on the selected
    /// monitor's current view and focused. It shares the test process's
    /// PID, so a window managed afterwards with that PID counts as opened
    /// from inside it.
    fn focused_terminal(jwm: &mut Jwm, backend: &mut ClientSpyBackend, raw: u64) -> ClientKey {
        set_class(backend, "kitty", "kitty");
        let terminal = manage_window(jwm, backend, raw);
        assert_eq!(jwm.get_selected_client_key(), Some(terminal));
        assert!(jwm.is_client_visible_by_key(terminal));
        set_class(backend, "firefox", "Navigator");
        terminal
    }

    #[test]
    fn disabled_memory_reopens_on_the_focused_tag_and_monitor() {
        // None exercises the actual built-in default; Some(false) the explicit opt-out.
        for enabled in [None, Some(false)] {
            for cross_monitor in [false, true] {
                let mut backend = ClientSpyBackend::new();
                let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
                if let Some(enabled) = enabled {
                    jwm.closed_placements.set_enabled_for_test(enabled);
                }
                jwm.add_monitor(second_output());
                let first = jwm.state.monitor_order[0];
                let second = jwm.state.monitor_order[1];
                set_class(&backend, "PlacementRegression", "placement-regression");
                jwm.view(&mut backend, &crate::jwm::types::WMArgEnum::UInt(0b100))
                    .unwrap();
                let old = manage_window(&mut jwm, &mut backend, 0x9b01);
                jwm.unmanage(&mut backend, Some(old), true).unwrap();
                assert!(jwm.closed_placements.is_empty());
                let target = if cross_monitor { second } else { first };
                jwm.switch_to_monitor(&mut backend, target).unwrap();
                jwm.view(&mut backend, &crate::jwm::types::WMArgEnum::UInt(0b1000000))
                    .unwrap();
                let reopened = manage_window(&mut jwm, &mut backend, 0x9b02);
                assert_eq!(jwm.state.clients[reopened].mon, Some(target));
                assert_eq!(jwm.state.clients[reopened].state.tags, 0b1000000);
            }
        }
    }

    #[test]
    fn disabled_memory_ignores_stale_history_for_terminal_launched_windows() {
        let mut backend = ClientSpyBackend::new();
        let (mut jwm, first, second) =
            jwm_that_remembers_a_browser_on_the_second_monitor(&mut backend);
        // Deliberately retain stale entries to verify the application gate independently
        // of reload cleanup (including a snapshot that could not be removed).
        jwm.closed_placements.set_enabled_for_test(false);
        jwm.note_jwm_launch(external_pid(), std::time::Instant::now());
        let _terminal = focused_terminal(&mut jwm, &mut backend, 0x9b10);
        let reopened = manage_window(&mut jwm, &mut backend, 0x9b11);
        assert_eq!(jwm.state.clients[reopened].mon, Some(first));
        assert_eq!(
            jwm.state.clients[reopened].state.tags,
            active_tags(&jwm, first)
        );
        assert_eq!(active_tags(&jwm, second), 1);
        assert!(!jwm.closed_placements.is_empty());
        jwm.reconcile_closed_placement_config(false);
        assert!(jwm.closed_placements.is_empty());
    }

    #[test]
    fn ergonomic_parent_dialog_anchor_follows_visible_parent_instead_of_corner() {
        let work = Rect::new(-1280, 48, 1280, 852);
        let parent = Rect::new(-1360, 0, 900, 700);
        // Only the parent's visible area anchors the child; the top bar is excluded.
        assert_eq!(
            super::parent_dialog_position(&parent, &work, 320, 180),
            Some((-1030, 236))
        );
        // A larger dialog may extend beyond the parent but still fit its output.
        let narrow = Rect::new(-420, 64, 260, 270);
        assert_eq!(
            super::parent_dialog_position(&narrow, &work, 600, 420),
            Some((-600, 48))
        );
        assert_eq!(
            super::parent_dialog_position(&Rect::new(0, 0, 300, 300), &work, 200, 150),
            None
        );
        assert_eq!(
            super::parent_dialog_position(&parent, &work, 1280, 852),
            None
        );
    }

    #[test]
    fn explicit_modeless_dialog_keeps_parent_middle_clear_when_it_fits() {
        let work = Rect::new(-1024, 48, 1024, 720);
        let small = Rect::new(-800, 80, 360, 400);
        assert_eq!(
            super::modeless_parent_dialog_position(&small, &work, 320, 200),
            Some((-424, 180))
        );
        let large = Rect::new(-1019, 57, 1008, 700);
        assert_eq!(
            super::modeless_parent_dialog_position(&large, &work, 320, 200),
            Some((-347, 307))
        );
        let enough_left = Rect::new(-420, 64, 416, 600);
        assert_eq!(
            super::modeless_parent_dialog_position(&enough_left, &work, 320, 200),
            Some((-756, 264))
        );
        assert_eq!(
            super::modeless_parent_dialog_position(&large, &work, 680, 200),
            Some((-855, 541))
        );
        let more_space_above = Rect::new(-1020, 260, 1000, 420);
        assert_eq!(
            super::modeless_parent_dialog_position(&more_space_above, &work, 680, 120),
            Some((-860, 124))
        );
        assert_eq!(
            super::modeless_parent_dialog_position(&large, &work, 680, 420),
            None
        );
    }

    #[test]
    fn transient_parent_placement_wins_with_memory_on_or_off() {
        for enabled in [false, true] {
            let mut backend = ClientSpyBackend::new();
            let (mut jwm, first, second) =
                jwm_that_remembers_a_browser_on_the_second_monitor(&mut backend);
            jwm.closed_placements.set_enabled_for_test(enabled);
            set_class(&backend, "PlacementParent", "placement-parent");
            let parent = manage_window(&mut jwm, &mut backend, 0x9b20);
            let parent_tags = jwm.state.clients[parent].state.tags;
            jwm.switch_to_monitor(&mut backend, second).unwrap();
            jwm.view(&mut backend, &crate::jwm::types::WMArgEnum::UInt(0b1000000))
                .unwrap();
            set_class(&backend, "firefox", "Navigator");
            backend
                .property_ops
                .popup_properties
                .lock()
                .unwrap()
                .insert(
                    WindowId::from_raw(0x9b21),
                    (WindowType::Dialog, Some(jwm.state.clients[parent].win)),
                );
            let dialog = manage_window(&mut jwm, &mut backend, 0x9b21);
            assert_eq!(jwm.state.clients[dialog].mon, Some(first));
            assert_eq!(jwm.state.clients[dialog].state.tags, parent_tags);
            assert!(jwm.state.clients[dialog].state.is_floating);
            assert!(!jwm.state.clients[dialog].state.remembers_closed_placement);
        }
    }

    #[test]
    fn spawn_pin_applies_to_jwm_launches_and_toggle_off_restores_default_placement() {
        use crate::jwm::WMArgEnum;

        let mut backend = ClientSpyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        jwm.add_monitor(second_output());
        let first = jwm.state.monitor_order[0];
        let second = jwm.state.monitor_order[1];
        jwm.switch_to_monitor(&mut backend, second).unwrap();
        jwm.view(&mut backend, &WMArgEnum::UInt(0b10100)).unwrap();
        set_class(&backend, "SpawnPinProbe", "probe");
        backend
            .property_ops
            .window_pid
            .store(external_pid(), Ordering::Relaxed);
        let original = manage_window(&mut jwm, &mut backend, 0x9c01);
        jwm.toggle_spawn_placement(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        jwm.unmanage(&mut backend, Some(original), true).unwrap();
        jwm.switch_to_monitor(&mut backend, first).unwrap();
        let terminal = focused_terminal(&mut jwm, &mut backend, 0x9c02);
        set_class(&backend, "SpawnPinProbe", "probe");
        jwm.note_jwm_launch(external_pid(), std::time::Instant::now());
        let reopened = manage_window(&mut jwm, &mut backend, 0x9c03);
        assert_eq!(jwm.state.clients[reopened].mon, Some(second));
        assert_eq!(jwm.state.clients[reopened].state.tags, 0b10100);
        assert_eq!(jwm.get_selected_client_key(), Some(terminal));
        assert!(jwm.state.clients[reopened].state.is_urgent);
        assert!(
            jwm.closed_placements.is_empty(),
            "explicit pins work with close history disabled"
        );

        // Cancelling a pin from a different tag still removes its saved home.
        jwm.reveal_and_focus(&mut backend, jwm.state.clients[reopened].win)
            .unwrap();
        jwm.tag(&mut backend, &WMArgEnum::UInt(0b10)).unwrap();
        jwm.view(&mut backend, &WMArgEnum::UInt(0b10)).unwrap();
        jwm.focus(&mut backend, Some(reopened)).unwrap();
        jwm.toggle_spawn_placement(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        jwm.switch_to_monitor(&mut backend, first).unwrap();
        jwm.view(&mut backend, &WMArgEnum::UInt(0b1000000)).unwrap();
        let unpinned = manage_window(&mut jwm, &mut backend, 0x9c04);
        assert_eq!(jwm.state.clients[unpinned].mon, Some(first));
        assert_eq!(jwm.state.clients[unpinned].state.tags, 0b1000000);
    }

    #[test]
    fn spawn_pin_follows_explicit_tag_moves_until_unpinned() {
        use crate::jwm::WMArgEnum;

        let mut backend = ClientSpyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        set_class(&backend, "MovingPinProbe", "probe");
        let original = manage_window(&mut jwm, &mut backend, 0x9c30);
        jwm.toggle_spawn_placement(&mut backend, &WMArgEnum::Int(0))
            .unwrap();

        // Alt+Shift+8 updates the rule before any disk debounce or close.
        jwm.tag(&mut backend, &WMArgEnum::UInt(1 << 7)).unwrap();
        assert_eq!(jwm.state.clients[original].state.tags, 1 << 7);
        let reopened = manage_window(&mut jwm, &mut backend, 0x9c31);
        assert_eq!(jwm.state.clients[reopened].state.tags, 1 << 7);
        jwm.reveal_and_focus(&mut backend, jwm.state.clients[reopened].win)
            .unwrap();
        assert_eq!(jwm.state.clients[reopened].state.tags, 1 << 7);

        // Move again through the shared drag/keyboard path, then close/reopen.
        jwm.move_client_to_tag(&mut backend, reopened, 0b10)
            .unwrap();
        jwm.move_client_to_tag(&mut backend, reopened, 0).unwrap();
        jwm.unmanage(&mut backend, Some(reopened), true).unwrap();
        jwm.view(&mut backend, &WMArgEnum::UInt(1)).unwrap();
        jwm.note_jwm_launch(external_pid(), std::time::Instant::now());
        backend
            .property_ops
            .window_pid
            .store(external_pid(), Ordering::Relaxed);
        let reopened = manage_window(&mut jwm, &mut backend, 0x9c32);
        assert_eq!(jwm.state.clients[reopened].state.tags, 0b10);

        jwm.reveal_and_focus(&mut backend, jwm.state.clients[reopened].win)
            .unwrap();
        jwm.toggletag(&mut backend, &WMArgEnum::UInt(0b100))
            .unwrap();
        let peer = manage_window(&mut jwm, &mut backend, 0x9c33);
        assert_eq!(jwm.state.clients[peer].state.tags, 0b110);
        jwm.focus(&mut backend, Some(reopened)).unwrap();
        jwm.toggle_spawn_placement(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        jwm.move_client_to_tag(&mut backend, reopened, 1 << 7)
            .unwrap();
        jwm.view(&mut backend, &WMArgEnum::UInt(1)).unwrap();
        let unpinned = manage_window(&mut jwm, &mut backend, 0x9c34);
        assert_eq!(jwm.state.clients[unpinned].state.tags, 1);
    }

    #[test]
    fn spawn_pin_overrides_close_history_but_leaves_transients_with_their_parent() {
        use crate::jwm::WMArgEnum;

        let mut backend = ClientSpyBackend::new();
        let (mut jwm, first, second) =
            jwm_that_remembers_a_browser_on_the_second_monitor(&mut backend);
        jwm.closed_placements.set_enabled_for_test(false);
        set_class(&backend, "firefox", "Navigator");
        let browser = manage_window(&mut jwm, &mut backend, 0x9c10);
        jwm.toggle_spawn_placement(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        jwm.unmanage(&mut backend, Some(browser), true).unwrap();
        jwm.closed_placements.set_enabled_for_test(true);
        jwm.switch_to_monitor(&mut backend, second).unwrap();
        let reopened = manage_window(&mut jwm, &mut backend, 0x9c11);
        assert_eq!(jwm.state.clients[reopened].mon, Some(first));
        assert_eq!(jwm.state.clients[reopened].state.tags, 1);
        set_class(&backend, "ParentProbe", "parent");
        let parent = manage_window(&mut jwm, &mut backend, 0x9c12);
        let parent_mon = jwm.state.clients[parent].mon;
        let parent_tags = jwm.state.clients[parent].state.tags;
        set_class(&backend, "firefox", "Navigator");
        backend
            .property_ops
            .popup_properties
            .lock()
            .unwrap()
            .insert(
                WindowId::from_raw(0x9c13),
                (WindowType::Dialog, Some(jwm.state.clients[parent].win)),
            );
        let dialog = manage_window(&mut jwm, &mut backend, 0x9c13);
        assert_eq!(jwm.state.clients[dialog].mon, parent_mon);
        assert_eq!(jwm.state.clients[dialog].state.tags, parent_tags);
    }

    #[test]
    fn a_window_opened_from_outside_jwm_returns_to_where_its_class_was_closed() {
        let mut backend = ClientSpyBackend::new();
        let (mut jwm, first, second) =
            jwm_that_remembers_a_browser_on_the_second_monitor(&mut backend);
        let terminal = focused_terminal(&mut jwm, &mut backend, 0x9100);

        let again = manage_window(&mut jwm, &mut backend, 0x9102);

        let client = &jwm.state.clients[again];
        assert_eq!(
            client.mon,
            Some(second),
            "back on the monitor it was closed on"
        );
        assert_eq!(client.state.tags, 0b100, "back on the tag it was closed on");
        assert_eq!(
            active_tags(&jwm, second),
            0b1,
            "the other monitor's view is not switched behind the user's back"
        );
        assert_eq!(
            active_tags(&jwm, first),
            0b1,
            "the user's own view kept its tag"
        );
        assert_eq!(
            jwm.state.sel_mon,
            Some(first),
            "the selected monitor did not move"
        );
        assert_eq!(
            jwm.get_selected_client_key(),
            Some(terminal),
            "the window the user was working in keeps focus"
        );
        assert!(!jwm.is_client_visible_by_key(again));
        assert!(
            jwm.state.clients[again].state.is_urgent,
            "the bar's tag highlight says where the window went"
        );
        assert_eq!(
            jwm.state.monitors[second]
                .pertag
                .as_ref()
                .and_then(|pertag| pertag.sel[3]),
            Some(again),
            "its own tag opens on it"
        );
    }

    #[test]
    fn viewing_the_remembered_tag_opens_on_the_returned_window() {
        let mut backend = ClientSpyBackend::new();
        let (mut jwm, _first, second) =
            jwm_that_remembers_a_browser_on_the_second_monitor(&mut backend);
        let _terminal = focused_terminal(&mut jwm, &mut backend, 0x9100);
        let again = manage_window(&mut jwm, &mut backend, 0x9102);

        jwm.switch_to_monitor(&mut backend, second).unwrap();
        jwm.view(&mut backend, &crate::jwm::types::WMArgEnum::UInt(0b100))
            .unwrap();

        assert!(jwm.is_client_visible_by_key(again));
        assert_eq!(jwm.get_selected_client_key(), Some(again));
        assert!(
            !jwm.state.clients[again].state.is_urgent,
            "focusing it clears the cue"
        );
    }

    #[test]
    fn a_window_jwm_launched_itself_keeps_the_pointer_placement() {
        let mut backend = ClientSpyBackend::new();
        let (mut jwm, first, second) =
            jwm_that_remembers_a_browser_on_the_second_monitor(&mut backend);
        // A keybinding `spawn` of the same browser: its PID is on record.
        jwm.note_jwm_launch(external_pid(), std::time::Instant::now());

        let again = manage_window(&mut jwm, &mut backend, 0x9103);

        let client = &jwm.state.clients[again];
        assert_eq!(client.mon, Some(first), "stays on the selected monitor");
        assert_eq!(client.state.tags, 0b1, "stays on the active tag");
        assert_eq!(
            active_tags(&jwm, second),
            0b1,
            "nothing was revealed elsewhere"
        );
        assert!(
            client.state.remembers_closed_placement,
            "its own closing is still worth remembering"
        );
    }

    #[test]
    fn a_window_from_a_managed_process_gets_the_memory_even_if_jwm_spawned_that_process() {
        let mut backend = ClientSpyBackend::new();
        let (mut jwm, _first, second) =
            jwm_that_remembers_a_browser_on_the_second_monitor(&mut backend);
        // JWM spawned a terminal (this very PID); its window is managed on
        // the first monitor; something inside it opens the browser.
        jwm.note_jwm_launch(external_pid(), std::time::Instant::now());
        set_class(&backend, "kitty", "kitty");
        let terminal = manage_window(&mut jwm, &mut backend, 0x9104);
        assert_eq!(jwm.state.clients[terminal].pid, Some(external_pid()));

        set_class(&backend, "firefox", "Navigator");
        let again = manage_window(&mut jwm, &mut backend, 0x9105);

        assert_eq!(jwm.state.clients[again].mon, Some(second));
        assert_eq!(jwm.state.clients[again].state.tags, 0b100);
    }

    #[test]
    fn a_window_returning_to_another_tag_of_the_selected_monitor_leaves_focus_alone() {
        let mut backend = ClientSpyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        jwm.closed_placements.set_enabled_for_test(true);
        let monitor = jwm.state.monitor_order[0];
        backend
            .property_ops
            .window_pid
            .store(external_pid(), Ordering::Relaxed);

        set_class(&backend, "Alacritty", "Alacritty");
        jwm.view(&mut backend, &crate::jwm::types::WMArgEnum::UInt(0b1000))
            .unwrap();
        let closed_on_four = manage_window(&mut jwm, &mut backend, 0x9201);
        jwm.unmanage(&mut backend, Some(closed_on_four), true)
            .unwrap();
        jwm.view(&mut backend, &crate::jwm::types::WMArgEnum::UInt(0b1))
            .unwrap();
        let terminal = focused_terminal(&mut jwm, &mut backend, 0x9200);

        set_class(&backend, "Alacritty", "Alacritty");
        let again = manage_window(&mut jwm, &mut backend, 0x9202);

        assert_eq!(jwm.state.clients[again].state.tags, 0b1000);
        assert_eq!(
            active_tags(&jwm, monitor),
            0b1,
            "the view stays on the user's tag"
        );
        assert_eq!(
            jwm.get_selected_client_key(),
            Some(terminal),
            "focus stays in the terminal"
        );
        assert!(jwm.state.clients[again].state.is_urgent);

        jwm.view(&mut backend, &crate::jwm::types::WMArgEnum::UInt(0b1000))
            .unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(again));
    }

    #[test]
    fn a_window_returning_into_the_current_view_takes_focus_as_usual() {
        let mut backend = ClientSpyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        jwm.closed_placements.set_enabled_for_test(true);
        backend
            .property_ops
            .window_pid
            .store(external_pid(), Ordering::Relaxed);

        set_class(&backend, "Alacritty", "Alacritty");
        let closed_here = manage_window(&mut jwm, &mut backend, 0x9211);
        jwm.unmanage(&mut backend, Some(closed_here), true).unwrap();
        let _terminal = focused_terminal(&mut jwm, &mut backend, 0x9210);

        set_class(&backend, "Alacritty", "Alacritty");
        let again = manage_window(&mut jwm, &mut backend, 0x9212);

        assert!(jwm.is_client_visible_by_key(again));
        assert_eq!(jwm.get_selected_client_key(), Some(again));
        assert!(!jwm.state.clients[again].state.is_urgent);
    }

    #[test]
    fn a_newer_close_replaces_the_remembered_placement() {
        let mut backend = ClientSpyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        jwm.closed_placements.set_enabled_for_test(true);
        set_class(&backend, "Alacritty", "Alacritty");
        backend
            .property_ops
            .window_pid
            .store(external_pid(), Ordering::Relaxed);

        jwm.view(&mut backend, &crate::jwm::types::WMArgEnum::UInt(0b1000))
            .unwrap();
        let on_four = manage_window(&mut jwm, &mut backend, 0x9301);
        jwm.unmanage(&mut backend, Some(on_four), true).unwrap();
        jwm.view(&mut backend, &crate::jwm::types::WMArgEnum::UInt(0b10))
            .unwrap();
        // Comes back on tag 4, is closed there? No: the user moves on and
        // closes the next one on tag 2, which is the newest word.
        let on_two = manage_window(&mut jwm, &mut backend, 0x9302);
        jwm.state.clients[on_two].state.tags = 0b10;
        jwm.unmanage(&mut backend, Some(on_two), true).unwrap();
        jwm.view(&mut backend, &crate::jwm::types::WMArgEnum::UInt(0b1))
            .unwrap();

        let again = manage_window(&mut jwm, &mut backend, 0x9303);
        assert_eq!(jwm.state.clients[again].state.tags, 0b10);
    }

    #[test]
    fn a_dock_window_is_never_remembered() {
        let mut backend = ClientSpyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        jwm.closed_placements.set_enabled_for_test(true);
        set_class(&backend, "Polybar", "polybar");
        backend
            .property_ops
            .dock_type
            .store(true, Ordering::Relaxed);
        backend
            .property_ops
            .window_pid
            .store(external_pid(), Ordering::Relaxed);

        let dock = manage_window(&mut jwm, &mut backend, 0x9401);
        assert!(!jwm.state.clients[dock].state.remembers_closed_placement);
        jwm.unmanage(&mut backend, Some(dock), true).unwrap();
        assert!(jwm.closed_placements.is_empty());
    }

    #[test]
    fn an_anonymous_window_is_never_remembered() {
        let mut backend = ClientSpyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        jwm.closed_placements.set_enabled_for_test(true);
        backend
            .property_ops
            .window_pid
            .store(external_pid(), Ordering::Relaxed);

        let anonymous = manage_window(&mut jwm, &mut backend, 0x9501);
        assert!(
            !jwm.state.clients[anonymous]
                .state
                .remembers_closed_placement
        );
        jwm.unmanage(&mut backend, Some(anonymous), true).unwrap();
        assert!(jwm.closed_placements.is_empty());
    }

    #[test]
    fn switching_the_feature_off_forgets_what_was_learned() {
        let mut backend = ClientSpyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        jwm.closed_placements.set_enabled_for_test(true);
        set_class(&backend, "Alacritty", "Alacritty");
        backend
            .property_ops
            .window_pid
            .store(external_pid(), Ordering::Relaxed);
        let window = manage_window(&mut jwm, &mut backend, 0x9601);
        jwm.unmanage(&mut backend, Some(window), true).unwrap();
        assert!(!jwm.closed_placements.is_empty());

        jwm.reconcile_closed_placement_config(true);
        assert!(
            !jwm.closed_placements.is_empty(),
            "still on: nothing forgotten"
        );
        jwm.closed_placements.set_enabled_for_test(false);
        jwm.reconcile_closed_placement_config(false);
        assert!(jwm.closed_placements.is_empty());

        let while_disabled = manage_window(&mut jwm, &mut backend, 0x9602);
        jwm.unmanage(&mut backend, Some(while_disabled), true)
            .unwrap();
        assert!(
            jwm.closed_placements.is_empty(),
            "disabled: nothing learned"
        );

        jwm.closed_placements.set_enabled_for_test(true);
        jwm.reconcile_closed_placement_config(true);
        assert!(
            jwm.closed_placements.is_empty(),
            "re-enabled: no stale history"
        );
        let after_reenable = manage_window(&mut jwm, &mut backend, 0x9603);
        jwm.unmanage(&mut backend, Some(after_reenable), true)
            .unwrap();
        assert!(!jwm.closed_placements.is_empty());
    }
    fn restart_fixture() -> (Jwm, ClientSpyBackend, ClientKey) {
        let mut backend = ClientSpyBackend::new();
        backend.restart_identity = true;
        // An ordinary identified client must exercise the tiled/hand-float
        // paths, rather than the separate anonymous auto-float policy.
        set_class(&backend, "RestartFixture", "restart-fixture");
        let mut old = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        old.suppress_layout_animation = true;
        let key = manage_window(&mut old, &mut backend, 0xab01);
        old.state.clients[key].state.tags = 0b10;
        let mon = old.state.clients[key].mon.unwrap();
        old.state.monitors[mon].tag_set = [1, 1];
        old.state.monitors[mon].sel_tags = 0;
        (old, backend, key)
    }

    fn insert_restart_fixture_client(
        jwm: &mut Jwm,
        raw: u64,
        monitor: MonitorKey,
        tags: u32,
    ) -> ClientKey {
        let mut client = WMClient::new(WindowId::from_raw(raw));
        client.class = "RestartFixture".into();
        client.instance = "restart-fixture".into();
        client.mon = Some(monitor);
        client.state.tags = tags;
        client.state.client_fact = 1.0;
        client.geometry.w = 640;
        client.geometry.h = 480;
        let key = jwm.insert_client(client);
        jwm.attach_to_monitor(key, monitor);
        key
    }

    #[test]
    fn x11_restart_off_view_clients_never_configure_onscreen() {
        for (floating, fullscreen, maximized) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (true, false, true),
        ] {
            for composited in [false, true] {
                let (old, mut backend, _) = restart_fixture();
                backend.has_compositor = composited;
                let intent = old.prepare_restart_state(&backend).unwrap().unwrap();
                if floating {
                    *backend.property_ops.floating_restore.lock().unwrap() =
                        Some(FloatingRestoreState {
                            floating_rect: MinimizedRestoreRect {
                                x: 140,
                                y: 90,
                                w: 700,
                                h: 500,
                            },
                        });
                }
                backend
                    .property_ops
                    .fullscreen
                    .store(fullscreen, Ordering::Relaxed);
                backend
                    .property_ops
                    .maximized_vert
                    .store(maximized, Ordering::Relaxed);
                backend
                    .property_ops
                    .maximized_horz
                    .store(maximized, Ordering::Relaxed);
                let mut fresh = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
                fresh.suppress_layout_animation = true;
                fresh.install_restart_state(&backend, &intent).unwrap();
                fresh.restore_restart_monitors(&mut backend);
                backend.window_ops.placements.lock().unwrap().clear();
                let left = fresh.desktop_left_edge();
                let window = WindowId::from_raw(0xab01);
                let geometry = Geometry {
                    x: left - 1280,
                    y: 90,
                    w: 640,
                    h: 480,
                    border: 0,
                };
                fresh.manage(&mut backend, window, &geometry).unwrap();
                let key = fresh.wintoclient(window).unwrap();
                let state = &fresh.state.clients[key].state;
                assert_eq!(state.is_floating, floating || fullscreen);
                assert_eq!(state.is_fullscreen, fullscreen);
                assert_eq!(state.is_maximized_vert, maximized);
                assert_eq!(state.is_maximized_horz, maximized);
                assert!(!state.is_drag_floating);
                assert_eq!(fresh.state.clients[key].state.tags, 0b10);
                assert!(!fresh.state.clients[key].state.is_hidden);
                assert!(!backend.property_ops.hidden.load(Ordering::Relaxed));
                let calls = backend.window_ops.placements.lock().unwrap();
                assert!(!calls.is_empty());
                let (mut x, mut width, mut border) = (geometry.x, geometry.w, geometry.border);
                for call in calls.iter().filter(|call| call.window == window) {
                    x = call.x.unwrap_or(x);
                    width = call.width.unwrap_or(width);
                    border = call.border.unwrap_or(border);
                    assert!(
                        i64::from(x) + i64::from(width) + 2 * i64::from(border) <= i64::from(left),
                        "off-view native placement leaked: float={floating} full={fullscreen} max={maximized} compositor={composited} step={call:?} x={x} width={width} border={border}"
                    );
                }
            }
        }
    }

    #[test]
    fn x11_restart_anonymous_auto_float_preserves_policy_and_restores_tags() {
        let (old, mut backend, _) = restart_fixture();
        let intent = old.prepare_restart_state(&backend).unwrap().unwrap();
        set_class(&backend, "", "");
        *backend.property_ops.floating_restore.lock().unwrap() = Some(FloatingRestoreState {
            floating_rect: MinimizedRestoreRect {
                x: 140,
                y: 90,
                w: 700,
                h: 500,
            },
        });
        let mut fresh = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        fresh.suppress_layout_animation = true;
        fresh.install_restart_state(&backend, &intent).unwrap();
        fresh.restore_restart_monitors(&mut backend);
        let key = manage_window(&mut fresh, &mut backend, 0xab01);
        let client = &fresh.state.clients[key];
        assert!(client.state.is_floating);
        assert!(!client.state.is_drag_floating);
        assert_eq!(client.state.tags, 0b10);
        assert!(!client.state.is_hidden);
        let mon = client.mon.unwrap();
        assert_eq!(fresh.state.monitors[mon].tag_set, [1, 1]);
        let work_top = fresh.monitor_work_area(mon).unwrap().y;
        assert_eq!(
            client.geometry.hidden_restore_rect,
            Some(Rect::new(10, work_top.max(20), 640, 480)),
            "anonymous auto-float retains ordinary placement instead of adopting a hand-float property"
        );
    }

    #[test]
    fn x11_restart_off_view_hand_float_keeps_exact_restore_rectangle() {
        let (old, mut backend, _) = restart_fixture();
        let intent = old.prepare_restart_state(&backend).unwrap().unwrap();
        let rect = MinimizedRestoreRect {
            x: 140,
            y: 90,
            w: 700,
            h: 500,
        };
        *backend.property_ops.floating_restore.lock().unwrap() = Some(FloatingRestoreState {
            floating_rect: rect,
        });
        let mut fresh = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        fresh.suppress_layout_animation = true;
        fresh.install_restart_state(&backend, &intent).unwrap();
        fresh.restore_restart_monitors(&mut backend);
        let key = manage_window(&mut fresh, &mut backend, 0xab01);
        assert_eq!(
            fresh.state.clients[key].geometry.hidden_restore_rect,
            Some(Rect::new(140, 90, 700, 500))
        );
        fresh.finish_restart_adoption(&mut backend);
        fresh.consume_restart_state(&backend, &intent);
        let mon = fresh.state.clients[key].mon.unwrap();
        fresh.state.monitors[mon].tag_set = [0b10, 1];
        fresh.show_client(&mut backend, key);
        let geometry = &fresh.state.clients[key].geometry;
        assert_eq!(
            (geometry.x, geometry.y, geometry.w, geometry.h),
            (140, 90, 700, 500)
        );
        assert!(
            backend
                .property_ops
                .restart_properties
                .lock()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn x11_restart_hand_float_follows_changed_output_geometry() {
        // Removed right output, moved output with negative origins, moved
        // negative-origin output, and a smaller mode with an oversized float.
        for (source_x, source_y, destination, oversized) in [
            (1920, 0, None, false),
            (1920, 0, Some((-1920, -1080, 1920, 1080)), false),
            (-1920, -1080, Some((1920, 0, 1920, 1080)), false),
            (1920, 0, Some((1920, 0, 800, 600)), true),
        ] {
            for off_view in [false, true] {
                for composited in [false, true] {
                    let mut backend = ClientSpyBackend::new();
                    backend.restart_identity = true;
                    backend.has_compositor = composited;
                    set_class(&backend, "RestartFixture", "restart-fixture");
                    let first = backend.output_ops.enumerate_outputs()[0].clone();
                    let mut source = second_output();
                    source.x = source_x;
                    source.y = source_y;
                    backend.output_ops.overrides = Some(vec![first.clone(), source.clone()]);
                    let mut old = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
                    old.suppress_layout_animation = true;
                    let key = manage_window(&mut old, &mut backend, 0xab01);
                    let source_monitor = old
                        .state
                        .monitor_order
                        .iter()
                        .copied()
                        .find(|key| {
                            old.output_key_for_monitor(&backend, *key).as_deref()
                                == Some("Virtual-2")
                        })
                        .unwrap();
                    old.sendmon(&mut backend, Some(key), Some(source_monitor));
                    old.state.clients[key].state.tags = if off_view { 2 } else { 1 };
                    for monitor in old.state.monitors.values_mut() {
                        monitor.tag_set = [1, 1];
                    }
                    let intent = old.prepare_restart_state(&backend).unwrap().unwrap();
                    let rect = MinimizedRestoreRect {
                        x: source_x + 140,
                        y: source_y + 90,
                        w: if oversized { 2400 } else { 700 },
                        h: if oversized { 1500 } else { 500 },
                    };
                    *backend.property_ops.floating_restore.lock().unwrap() =
                        Some(FloatingRestoreState {
                            floating_rect: rect,
                        });
                    backend.output_ops.overrides = Some(if let Some((x, y, w, h)) = destination {
                        source.x = x;
                        source.y = y;
                        source.width = w;
                        source.height = h;
                        vec![first, source]
                    } else {
                        vec![first]
                    });
                    let mut fresh = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
                    fresh.suppress_layout_animation = true;
                    fresh.install_restart_state(&backend, &intent).unwrap();
                    fresh.restore_restart_monitors(&mut backend);
                    let key = manage_window(&mut fresh, &mut backend, 0xab01);
                    let monitor = fresh.state.clients[key].mon.unwrap();
                    assert_eq!(
                        fresh.output_key_for_monitor(&backend, monitor).as_deref(),
                        Some(if destination.is_some() {
                            "Virtual-2"
                        } else {
                            "Virtual-1"
                        }),
                    );
                    let (output, work) = fresh.monitor_migration_areas(monitor).unwrap();
                    let border = fresh.state.clients[key].geometry.border_w.max(0) * 2;
                    let expected = if oversized {
                        Rect::new(work.x, work.y, work.w - border, work.h - border)
                    } else {
                        Rect::new(output.x + 140, output.y + 90, 700, 500)
                    };
                    let geometry = &fresh.state.clients[key].geometry;
                    assert_eq!(
                        Rect::new(
                            geometry.floating_x,
                            geometry.floating_y,
                            geometry.floating_w,
                            geometry.floating_h,
                        ),
                        expected,
                    );
                    if off_view {
                        assert_eq!(geometry.hidden_restore_rect, Some(expected));
                        assert!(
                            geometry.x + fresh.state.clients[key].total_width()
                                <= fresh.desktop_left_edge()
                        );
                    }
                    fresh.finish_restart_adoption(&mut backend);
                    fresh.consume_restart_state(&backend, &intent);
                    fresh.state.monitors[monitor].tag_set = [if off_view { 2 } else { 1 }; 2];
                    fresh.show_client(&mut backend, key);
                    let geometry = &fresh.state.clients[key].geometry;
                    assert_eq!(
                        Rect::new(geometry.x, geometry.y, geometry.w, geometry.h),
                        expected,
                    );
                }
            }
        }
    }

    #[test]
    fn x11_restart_unchanged_output_preserves_partial_offscreen_hand_float() {
        let (old, mut backend, _) = restart_fixture();
        let intent = old.prepare_restart_state(&backend).unwrap().unwrap();
        let rect = MinimizedRestoreRect {
            x: -100,
            y: -50,
            w: 700,
            h: 500,
        };
        *backend.property_ops.floating_restore.lock().unwrap() = Some(FloatingRestoreState {
            floating_rect: rect,
        });
        let mut fresh = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        fresh.suppress_layout_animation = true;
        fresh.install_restart_state(&backend, &intent).unwrap();
        fresh.restore_restart_monitors(&mut backend);
        let key = manage_window(&mut fresh, &mut backend, 0xab01);
        assert_eq!(
            fresh.state.clients[key].geometry.hidden_restore_rect,
            Some(Rect::new(-100, -50, 700, 500)),
        );
        fresh.finish_restart_adoption(&mut backend);
        fresh.consume_restart_state(&backend, &intent);
        let monitor = fresh.state.clients[key].mon.unwrap();
        fresh.state.monitors[monitor].tag_set = [2, 1];
        fresh.show_client(&mut backend, key);
        assert_eq!(fresh.state.clients[key].rect(), (-100, -50, 700, 500));
    }

    #[test]
    fn x11_restart_write_or_readback_failure_rolls_back_client_markers() {
        for corrupt_read in [false, true] {
            let (old, backend, _) = restart_fixture();
            backend
                .property_ops
                .fail_restart_snapshot_write
                .store(!corrupt_read, Ordering::Relaxed);
            backend
                .property_ops
                .corrupt_restart_snapshot_read
                .store(corrupt_read, Ordering::Relaxed);
            assert!(old.prepare_restart_state(&backend).is_err());
            assert!(
                !backend
                    .property_ops
                    .restart_properties
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(_, kind, _)| *kind == RestartProperty::ClientGeneration)
            );
            assert_eq!(old.state.clients.len(), 1);
        }
    }

    #[test]
    fn x11_restart_missing_monitor_fails_before_any_property_write() {
        let (mut old, backend, key) = restart_fixture();
        old.state.clients[key].mon = None;
        assert!(old.prepare_restart_state(&backend).is_err());
        assert!(
            backend
                .property_ops
                .restart_properties
                .lock()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn x11_restart_invalid_weight_fails_before_any_property_write() {
        for factor in [0.0, -1.0, 4.01, f32::NAN, f32::INFINITY] {
            let (mut old, backend, key) = restart_fixture();
            old.state.clients[key].state.client_fact = factor;
            assert!(old.prepare_restart_state(&backend).is_err());
            assert!(
                backend
                    .property_ops
                    .restart_properties
                    .lock()
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn x11_restart_wrong_window_generation_does_not_restore_recycled_xid() {
        let (mut old, mut backend, old_key) = restart_fixture();
        old.state.clients[old_key].state.client_fact = 2.5;
        let intent = old.prepare_restart_state(&backend).unwrap().unwrap();
        backend
            .property_ops
            .set_restart_property(
                WindowId::from_raw(0xab01),
                RestartProperty::ClientGeneration,
                b"ffffffffffffffffffffffffffffffff",
            )
            .unwrap();
        let mut fresh = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        fresh.install_restart_state(&backend, &intent).unwrap();
        fresh.restore_restart_monitors(&mut backend);
        let key = manage_window(&mut fresh, &mut backend, 0xab01);
        assert_eq!(fresh.state.clients[key].state.tags, 1);
        assert_eq!(fresh.state.clients[key].state.client_fact, 1.0);
    }
    #[test]
    fn x11_restart_exact_tags_override_legacy_minimized_tags_and_keep_sticky() {
        for minimized in [false, true] {
            let (old, mut backend, _) = restart_fixture();
            let intent = old.prepare_restart_state(&backend).unwrap().unwrap();
            backend.property_ops.sticky.store(true, Ordering::Relaxed);
            if minimized {
                backend.property_ops.hidden.store(true, Ordering::Relaxed);
                backend.property_ops.wm_state.store(
                    i64::from(crate::jwm::types::ICONIC_STATE),
                    Ordering::Relaxed,
                );
                *backend.property_ops.minimized_restore.lock().unwrap() =
                    Some(MinimizedRestoreState {
                        tags: 0b100,
                        monitor_num: 99,
                        visible_rect: MinimizedRestoreRect {
                            x: 140,
                            y: 90,
                            w: 700,
                            h: 500,
                        },
                        is_floating: true,
                        is_drag_floating: false,
                        floating_rect: None,
                        is_pip: false,
                        pip_restore_sticky: false,
                        old_state: false,
                        fullscreen_restore_rect: None,
                        minimized_order: 1,
                    });
            }
            let mut fresh = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
            fresh.install_restart_state(&backend, &intent).unwrap();
            fresh.restore_restart_monitors(&mut backend);
            let key = manage_window(&mut fresh, &mut backend, 0xab01);
            assert_eq!(fresh.state.clients[key].state.tags, 0b10);
            assert_eq!(fresh.state.clients[key].state.is_hidden, minimized);
            assert!(fresh.state.clients[key].state.is_sticky);
            assert_eq!(
                fresh.state.clients[key].mon,
                fresh.state.monitor_order.first().copied()
            );
        }
    }

    #[test]
    fn x11_restart_layout_snapshot_overrides_stale_config_seed_without_writing_it() {
        let (mut old, mut backend, _) = restart_fixture();
        let mon = old.state.monitor_order[0];
        let saved = old.state.monitors[mon].pertag.as_mut().unwrap();
        saved.lts[2] = std::rc::Rc::new(crate::core::layout::LayoutEnum::TILE);
        saved.prev_lts[2] = std::rc::Rc::new(crate::core::layout::LayoutEnum::FLOAT);
        saved.n_masters[2] = 3;
        saved.m_facts[2] = 0.7;
        saved.gaps[2] = 17;
        saved.show_bars[2] = false;
        let intent = old.prepare_restart_state(&backend).unwrap().unwrap();
        let mut fresh = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        fresh.install_restart_state(&backend, &intent).unwrap();
        fresh.restore_restart_monitors(&mut backend);
        let restored = fresh.state.monitors[fresh.state.monitor_order[0]]
            .pertag
            .as_ref()
            .unwrap();
        assert_eq!(*restored.lts[2], crate::core::layout::LayoutEnum::TILE);
        assert_eq!(
            *restored.prev_lts[2],
            crate::core::layout::LayoutEnum::FLOAT
        );
        assert_eq!(
            (
                restored.n_masters[2],
                restored.m_facts[2],
                restored.gaps[2],
                restored.show_bars[2]
            ),
            (3, 0.7, 17, false)
        );
    }
    #[test]
    fn x11_restart_client_write_or_readback_failure_rolls_back_before_root_publish() {
        for corrupt_read in [false, true] {
            let (old, backend, _) = restart_fixture();
            backend
                .property_ops
                .fail_restart_client_write
                .store(!corrupt_read, Ordering::Relaxed);
            backend
                .property_ops
                .corrupt_restart_client_read
                .store(corrupt_read, Ordering::Relaxed);
            assert!(old.prepare_restart_state(&backend).is_err());
            assert!(
                backend
                    .property_ops
                    .restart_properties
                    .lock()
                    .unwrap()
                    .is_empty()
            );
        }
    }

    fn unmanaged_panel_fixture() -> (Jwm, ClientSpyBackend, WindowId) {
        let mut backend = ClientSpyBackend::new();
        backend.supports_client_list = true;
        let panel = WindowId::from_raw(0xa902);
        backend
            .window_ops
            .scanned_windows
            .lock()
            .unwrap()
            .push(panel);
        backend
            .window_ops
            .override_redirect_windows
            .lock()
            .unwrap()
            .push(panel);
        let jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        (jwm, backend, panel)
    }

    fn set_test_panel_strut(backend: &ClientSpyBackend, panel: WindowId, top: u32) {
        backend.property_ops.test_struts.lock().unwrap().insert(
            panel,
            crate::backend::api::StrutPartial {
                top,
                ..Default::default()
            },
        );
    }

    #[test]
    fn unmanaged_x11_strut_lifecycle_unmap_remap_property_and_destroy() {
        use crate::backend::api::{BackendEvent, EventHandler, PropertyKind};
        let (mut jwm, mut backend, panel) = unmanaged_panel_fixture();
        set_test_panel_strut(&backend, panel, 96);
        jwm.setup_initial_windows(&mut backend).unwrap();
        let mon = jwm.state.monitor_order[0];
        assert_eq!(jwm.get_strut_reserved(mon).0, 96);
        set_test_panel_strut(&backend, panel, 128);
        jwm.handle_event(
            &mut backend,
            BackendEvent::PropertyChanged {
                window: panel,
                kind: PropertyKind::Strut,
            },
        )
        .unwrap();
        assert_eq!(jwm.get_strut_reserved(mon).0, 128);
        backend
            .window_ops
            .force_unmapped
            .store(true, Ordering::Relaxed);
        jwm.handle_event(
            &mut backend,
            BackendEvent::WindowUnmapped {
                window: panel,
                from_configure: false,
            },
        )
        .unwrap();
        assert_eq!(jwm.get_strut_reserved(mon).0, 0);
        set_test_panel_strut(&backend, panel, 160);
        jwm.handle_event(
            &mut backend,
            BackendEvent::PropertyChanged {
                window: panel,
                kind: PropertyKind::Strut,
            },
        )
        .unwrap();
        assert_eq!(
            jwm.get_strut_reserved(mon).0,
            0,
            "hidden property changes stay inactive"
        );
        backend
            .window_ops
            .force_unmapped
            .store(false, Ordering::Relaxed);
        jwm.handle_event(&mut backend, BackendEvent::WindowMapped(panel))
            .unwrap();
        assert_eq!(jwm.get_strut_reserved(mon).0, 160);
        jwm.handle_event(&mut backend, BackendEvent::WindowDestroyed(panel))
            .unwrap();
        assert_eq!(jwm.get_strut_reserved(mon).0, 0);
        assert!(jwm.wintoclient(panel).is_none());
        assert!(backend.window_ops.maps.lock().unwrap().is_empty());
        assert!(backend.focus_changes.is_empty());
    }

    #[test]
    fn unmanaged_x11_typed_dock_observes_late_strut_and_preserves_existing_mask() {
        use crate::backend::api::{BackendEvent, EventHandler, PropertyKind};
        let (mut jwm, mut backend, panel) = unmanaged_panel_fixture();
        backend
            .property_ops
            .popup_properties
            .lock()
            .unwrap()
            .insert(panel, (WindowType::Dock, None));
        let old_mask = EventMaskBits::ENTER_WINDOW.bits() | (1 << 31);
        backend
            .window_ops
            .additive_masks
            .lock()
            .unwrap()
            .insert(panel, old_mask);
        jwm.setup_initial_windows(&mut backend).unwrap();
        let mon = jwm.state.monitor_order[0];
        assert_eq!(jwm.get_strut_reserved(mon).0, 0);
        let observed = backend.window_ops.additive_masks.lock().unwrap()[&panel];
        assert_eq!(
            observed,
            old_mask
                | EventMaskBits::PROPERTY_CHANGE.bits()
                | EventMaskBits::STRUCTURE_NOTIFY.bits()
        );
        assert!(
            backend.window_ops.event_masks.lock().unwrap().is_empty(),
            "must not use replacement mask API"
        );
        set_test_panel_strut(&backend, panel, 72);
        jwm.handle_event(
            &mut backend,
            BackendEvent::PropertyChanged {
                window: panel,
                kind: PropertyKind::Strut,
            },
        )
        .unwrap();
        assert_eq!(jwm.get_strut_reserved(mon).0, 72);
        backend
            .property_ops
            .test_struts
            .lock()
            .unwrap()
            .remove(&panel);
        jwm.handle_event(
            &mut backend,
            BackendEvent::PropertyChanged {
                window: panel,
                kind: PropertyKind::Strut,
            },
        )
        .unwrap();
        assert_eq!(jwm.get_strut_reserved(mon).0, 0);
        assert!(jwm.wintoclient(panel).is_none());
    }

    #[test]
    fn unmanaged_x11_strut_observation_ignores_empty_hidden_overlay_and_wayland() {
        for case in 0..4 {
            let (mut jwm, mut backend, panel) = unmanaged_panel_fixture();
            if case > 0 {
                set_test_panel_strut(&backend, panel, 96);
            }
            if case == 1 {
                backend
                    .window_ops
                    .force_unmapped
                    .store(true, Ordering::Relaxed);
            }
            if case == 2 {
                backend.test_overlay = Some(panel);
            }
            if case == 3 {
                backend.supports_client_list = false;
            }
            jwm.setup_initial_windows(&mut backend).unwrap();
            let mon = jwm.state.monitor_order[0];
            assert_eq!(jwm.get_strut_reserved(mon).0, 0, "case={case}");
            assert!(
                backend.window_ops.additive_calls.lock().unwrap().is_empty(),
                "case={case}"
            );
            assert!(jwm.wintoclient(panel).is_none());
        }
    }

    #[test]
    fn unmanaged_x11_strut_query_and_subscription_failures_clear_existing_reservation() {
        for failure in 0..4 {
            let (mut jwm, mut backend, panel) = unmanaged_panel_fixture();
            set_test_panel_strut(&backend, panel, 96);
            jwm.setup_initial_windows(&mut backend).unwrap();
            let mon = jwm.state.monitor_order[0];
            assert_eq!(jwm.get_strut_reserved(mon).0, 96);
            match failure {
                0 => backend
                    .window_ops
                    .fail_next_attributes
                    .store(true, Ordering::Relaxed),
                1 => backend
                    .window_ops
                    .fail_additive_mask
                    .store(true, Ordering::Relaxed),
                2 => backend.window_ops.fail_geometry_on_call.store(
                    backend.window_ops.geometry_calls.load(Ordering::Relaxed) + 1,
                    Ordering::Relaxed,
                ),
                _ => {
                    backend
                        .property_ops
                        .test_struts
                        .lock()
                        .unwrap()
                        .remove(&panel);
                }
            }
            assert!(jwm.refresh_unmanaged_x11_strut(&mut backend, panel));
            assert_eq!(jwm.get_strut_reserved(mon).0, 0, "failure={failure}");
        }
        use crate::backend::wayland_dummy_ops::DummyWindowOps;
        assert!(matches!(
            DummyWindowOps.add_event_mask(WindowId::from_raw(1), 1),
            Err(BackendError::Unsupported(_))
        ));
    }

    #[test]
    fn unmanaged_x11_restart_strut_follows_physical_output_after_reordering() {
        let mut backend = ClientSpyBackend::new();
        backend.supports_client_list = true;
        backend.restart_identity = true;
        let first = DummyOutputOps.enumerate_outputs().remove(0);
        let second = second_output();
        backend.output_ops.overrides = Some(vec![first.clone(), second.clone()]);
        let mut old = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        for (index, mon) in old.state.monitor_order.clone().into_iter().enumerate() {
            let m = &mut old.state.monitors[mon];
            m.tag_set = [1 << (index + 1); 2];
            m.sel_tags = 0;
            let t = m.pertag.as_mut().unwrap();
            t.cur_tag = index + 2;
            t.lts[t.cur_tag] = std::rc::Rc::new(if index == 0 {
                crate::core::layout::LayoutEnum::GRID
            } else {
                crate::core::layout::LayoutEnum::TILE
            });
            m.reload_current_tag_context();
        }
        let intent = old.prepare_restart_state(&backend).unwrap().unwrap();
        backend.output_ops.overrides = Some(vec![second.clone(), first]);
        let panel = WindowId::from_raw(0xa903);
        backend
            .window_ops
            .scanned_windows
            .lock()
            .unwrap()
            .push(panel);
        backend
            .window_ops
            .override_redirect_windows
            .lock()
            .unwrap()
            .push(panel);
        *backend.window_ops.reported_geometry.lock().unwrap() = Some(Geometry {
            x: second.x + 20,
            y: second.y,
            w: 100,
            h: 40,
            border: 0,
        });
        set_test_panel_strut(&backend, panel, 96);
        let mut fresh = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        fresh.install_restart_state(&backend, &intent).unwrap();
        fresh.setup_initial_windows(&mut backend).unwrap();
        for mon in fresh.state.monitor_order.clone() {
            let second =
                fresh.output_key_for_monitor(&backend, mon).as_deref() == Some("Virtual-2");
            assert_eq!(fresh.get_strut_reserved(mon).0, if second { 96 } else { 0 });
            assert_eq!(
                fresh.state.monitors[mon].get_active_tags(),
                if second { 4 } else { 2 }
            );
            assert_eq!(
                *fresh.state.monitors[mon].lt,
                if second {
                    crate::core::layout::LayoutEnum::TILE
                } else {
                    crate::core::layout::LayoutEnum::GRID
                }
            );
        }
        assert!(fresh.wintoclient(panel).is_none());
    }

    #[test]
    fn unmanaged_x11_malformed_strut_never_reserves_and_managed_policy_is_unchanged() {
        let (mut jwm, mut backend, panel) = unmanaged_panel_fixture();
        let malformed = crate::backend::api::StrutPartial {
            top: 96,
            top_start_x: 100,
            top_end_x: 50,
            ..Default::default()
        };
        backend
            .property_ops
            .test_struts
            .lock()
            .unwrap()
            .insert(panel, malformed);
        jwm.setup_initial_windows(&mut backend).unwrap();
        let mon = jwm.state.monitor_order[0];
        assert_eq!(jwm.get_strut_reserved(mon).0, 0);
        assert!(backend.window_ops.additive_calls.lock().unwrap().is_empty());
        // Existing managed handling is intentionally not redefined here.
        jwm.check_strut_on_manage(&mut backend, panel);
        assert_eq!(jwm.get_strut_reserved(mon).0, 96);
        assert!(jwm.refresh_unmanaged_x11_strut(&mut backend, panel));
        assert_eq!(jwm.get_strut_reserved(mon).0, 0);
    }

    #[test]
    fn unmanaged_x11_topology_refresh_fails_closed_without_per_panel_arrange() {
        for managed in [false, true] {
            let (mut jwm, mut backend, panel) = unmanaged_panel_fixture();
            set_test_panel_strut(&backend, panel, 96);
            jwm.setup_initial_windows(&mut backend).unwrap();
            let mon = jwm.state.monitor_order[0];
            if managed {
                let mut client = WMClient::new(panel);
                client.mon = Some(mon);
                client.state.tags = 1;
                let key = jwm.insert_client(client);
                jwm.attach_to_monitor(key, mon);
            }
            let configures = backend.window_ops.configures.lock().unwrap().len();
            backend.window_ops.fail_geometry_on_call.store(
                backend.window_ops.geometry_calls.load(Ordering::Relaxed) + 1,
                Ordering::Relaxed,
            );
            assert!(jwm.refresh_external_strut_hosts(&mut backend));
            assert_eq!(
                backend.window_ops.configures.lock().unwrap().len(),
                configures,
                "cache refresh must not arrange"
            );
            if managed {
                assert_eq!(
                    jwm.external_struts.get(&panel).unwrap().1,
                    None,
                    "existing managed fallback is preserved"
                );
                assert_eq!(jwm.get_strut_reserved(mon).0, 96);
            } else {
                assert!(!jwm.external_struts.contains_key(&panel));
                assert_eq!(jwm.get_strut_reserved(mon).0, 0);
            }
        }
    }

    #[test]
    fn unmanaged_x11_strut_subscription_boundary_rereads_publish_delete_and_unmap() {
        for change in 0..3 {
            let (mut jwm, mut backend, panel) = unmanaged_panel_fixture();
            backend
                .property_ops
                .popup_properties
                .lock()
                .unwrap()
                .insert(panel, (WindowType::Dock, None));
            if change != 0 {
                set_test_panel_strut(&backend, panel, 96);
            }
            let properties = Arc::clone(&backend.property_ops.test_struts);
            *backend.window_ops.subscribe_hook.lock().unwrap() = Some(Box::new(move || {
                if change == 0 {
                    properties.lock().unwrap().insert(
                        panel,
                        crate::backend::api::StrutPartial {
                            top: 144,
                            ..Default::default()
                        },
                    );
                } else if change == 1 {
                    properties.lock().unwrap().remove(&panel);
                }
            }));
            backend
                .window_ops
                .hide_on_subscribe
                .store(change == 2, Ordering::Relaxed);
            jwm.setup_initial_windows(&mut backend).unwrap();
            let mon = jwm.state.monitor_order[0];
            assert_eq!(
                jwm.get_strut_reserved(mon).0,
                if change == 0 { 144 } else { 0 },
                "change={change}"
            );
            assert!(jwm.wintoclient(panel).is_none());
            assert_eq!(backend.window_ops.additive_calls.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn unmanaged_x11_additive_observation_adapters_preserve_native_masks_and_check_writes() {
        let xcb = include_str!("../backend/xcb/backend.rs");
        let x11rb = include_str!("../backend/x11rb/backend.rs");
        fn body(source: &str) -> &str {
            let source = source.split_once("fn add_event_mask(").unwrap().1;
            let start = source.find('{').unwrap();
            let mut depth = 0;
            for (index, ch) in source[start..].char_indices() {
                if ch == '{' {
                    depth += 1;
                }
                if ch == '}' {
                    depth -= 1;
                    if depth == 0 {
                        return &source[start..start + index + 1];
                    }
                }
            }
            panic!("unterminated method")
        }
        let xcb = body(xcb);
        assert!(xcb.contains("attributes.your_event_mask() | event_mask_from_bits(mask)"));
        assert!(xcb.contains("send_and_check_request"));
        let x11rb = body(x11rb);
        assert!(x11rb.contains("attributes.your_event_mask | event_mask_from_generic(mask)"));
        assert!(x11rb.contains(".check()?"));
    }

    #[test]
    fn x11_restart_scan_recovers_an_existing_override_redirect_dock_strut() {
        use crate::backend::api::StrutPartial;
        let mut backend = ClientSpyBackend::new();
        backend.restart_identity = true;
        backend.supports_client_list = true;
        let dock = WindowId::from_raw(0xa901);
        backend
            .window_ops
            .scanned_windows
            .lock()
            .unwrap()
            .push(dock);
        backend
            .window_ops
            .override_redirect_windows
            .lock()
            .unwrap()
            .push(dock);
        backend.property_ops.test_struts.lock().unwrap().insert(
            dock,
            StrutPartial {
                top: 96,
                top_start_x: 0,
                top_end_x: 1919,
                ..Default::default()
            },
        );
        let mut old = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let old_mon = old.state.monitor_order[0];
        old.check_strut_on_manage(&mut backend, dock);
        assert_eq!(old.get_strut_reserved(old_mon).0, 96);
        let intent = old.prepare_restart_state(&backend).unwrap().unwrap();
        let mut fresh = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        fresh.install_restart_state(&backend, &intent).unwrap();
        fresh.setup_initial_windows(&mut backend).unwrap();
        assert!(
            fresh.wintoclient(dock).is_none(),
            "an OR dock must remain unmanaged"
        );
        let mon = fresh.state.monitor_order[0];
        assert_eq!(
            fresh.get_strut_reserved(mon).0,
            96,
            "startup must rediscover an existing dock without waiting for another property event"
        );
        assert!(fresh.monitor_work_area(mon).unwrap().y >= 96);
    }

    fn restart_shape_fixture(
        layout: crate::core::layout::LayoutEnum,
    ) -> (Jwm, ClientSpyBackend, Vec<ClientKey>) {
        let mut backend = ClientSpyBackend::new();
        backend.restart_identity = true;
        backend.supports_client_list = true;
        set_class(&backend, "RestartShapeFixture", "restart-shape-fixture");
        let mut old = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        old.suppress_layout_animation = true;
        let keys: Vec<_> = [301, 302, 303, 304]
            .into_iter()
            .map(|id| manage_window(&mut old, &mut backend, id))
            .collect();
        let mon = old.state.monitor_order[0];
        let monitor = &mut old.state.monitors[mon];
        let pertag = monitor.pertag.as_mut().unwrap();
        pertag.lts[pertag.cur_tag] = std::rc::Rc::new(layout.clone());
        pertag.n_masters[pertag.cur_tag] = 1;
        monitor.reload_current_tag_context();
        monitor.set_selected_client_for_current_tag(Some(keys[0]));
        if layout == crate::core::layout::LayoutEnum::SCROLLING {
            let scrolling = old.scrolling_state_for_monitor_mut_or_default(mon).unwrap();
            scrolling.columns = vec![vec![keys[0], keys[1]], vec![keys[2], keys[3]]];
            scrolling.column_width_factors = vec![0.75, 1.25];
            scrolling.focused_clients = vec![Some(keys[0]), Some(keys[3])];
            scrolling.focused_column = Some(0);
            scrolling.attach_new_windows_to_focused_column = true;
        }
        old.arrange(&mut backend, None);
        old.resize_horizontal(&mut backend, &crate::jwm::types::WMArgEnum::Float(-0.1))
            .unwrap();
        old.resize_vertical(&mut backend, &crate::jwm::types::WMArgEnum::Float(-0.1))
            .unwrap();
        *backend.window_ops.scanned_windows.lock().unwrap() =
            [304, 303, 302, 301].map(WindowId::from_raw).to_vec();
        (old, backend, keys)
    }

    fn restart_shape_rectangles(wm: &Jwm) -> [Rect; 4] {
        [301, 302, 303, 304].map(|id| {
            let key = wm.wintoclient(WindowId::from_raw(id)).unwrap();
            let g = &wm.state.clients[key].geometry;
            Rect::new(g.x, g.y, g.w, g.h)
        })
    }

    #[test]
    fn x11_restart_shapes_restore_on_first_completed_adoption_arrange() {
        use crate::core::layout::LayoutEnum;
        for layout in [LayoutEnum::TILE, LayoutEnum::SCROLLING, LayoutEnum::MONOCLE] {
            let (old, mut backend, _) = restart_shape_fixture(layout.clone());
            let before = restart_shape_rectangles(&old);
            let intent = old.prepare_restart_state(&backend).unwrap().unwrap();
            let mut fresh = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
            fresh.suppress_layout_animation = true;
            fresh.install_restart_state(&backend, &intent).unwrap();
            assert!(fresh.restart_has_shapes());
            fresh.setup_initial_windows(&mut backend).unwrap();
            assert!(!fresh.restart_adoption_in_progress());
            assert_eq!(restart_shape_rectangles(&fresh), before);
            let mon = fresh.state.monitor_order[0];
            let scope = fresh.layout_resize_scope(mon).unwrap();
            let anchor = fresh.wintoclient(WindowId::from_raw(301)).unwrap();
            assert_eq!(
                fresh.state.monitors[mon].layout_resizes[&scope]
                    .intent
                    .unwrap()
                    .client,
                anchor
            );
            if layout == LayoutEnum::SCROLLING {
                let state = fresh.scrolling_state_for_monitor(mon).unwrap();
                let columns: Vec<Vec<_>> = state
                    .columns
                    .iter()
                    .map(|column| {
                        column
                            .iter()
                            .map(|key| fresh.state.clients[*key].win)
                            .collect()
                    })
                    .collect();
                assert_eq!(
                    columns,
                    vec![
                        vec![WindowId::from_raw(301), WindowId::from_raw(302)],
                        vec![WindowId::from_raw(303), WindowId::from_raw(304)]
                    ]
                );
                assert_eq!(state.column_width_factors, vec![0.75, 1.25]);
                assert!(state.attach_new_windows_to_focused_column);
            }
            for _ in 0..4 {
                fresh.arrange(&mut backend, None);
                assert_eq!(restart_shape_rectangles(&fresh), before);
            }
        }
    }

    #[test]
    fn x11_restart_shape_scan_error_releases_barrier_without_consuming_handoff() {
        let (old, mut backend, _) =
            restart_shape_fixture(crate::core::layout::LayoutEnum::SCROLLING);
        let before = restart_shape_rectangles(&old);
        let intent = old.prepare_restart_state(&backend).unwrap().unwrap();
        let mut fresh = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        fresh.suppress_layout_animation = true;
        fresh.install_restart_state(&backend, &intent).unwrap();
        *backend
            .window_ops
            .fail_attributes_for_window
            .lock()
            .unwrap() = Some(WindowId::from_raw(303));
        assert!(fresh.setup_initial_windows(&mut backend).is_err());
        assert!(!fresh.restart_adoption_in_progress());
        assert!(fresh.wintoclient(WindowId::from_raw(304)).is_some());
        assert!(fresh.restart_has_shapes());
        assert!(
            backend
                .property_ops
                .get_restart_property(
                    backend.root_window().unwrap(),
                    crate::backend::api::RestartProperty::Snapshot
                )
                .unwrap()
                .is_some()
        );
        *backend
            .window_ops
            .fail_attributes_for_window
            .lock()
            .unwrap() = None;
        fresh.setup_initial_windows(&mut backend).unwrap();
        assert!(!fresh.restart_adoption_in_progress());
        assert_eq!(restart_shape_rectangles(&fresh), before);
    }

    #[test]
    fn x11_restart_shape_manage_failure_releases_barrier_for_fresh_startup_retry() {
        let (old, mut backend, _) =
            restart_shape_fixture(crate::core::layout::LayoutEnum::SCROLLING);
        let before = restart_shape_rectangles(&old);
        let intent = old.prepare_restart_state(&backend).unwrap().unwrap();
        let mut failed = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        failed.install_restart_state(&backend, &intent).unwrap();
        backend
            .window_ops
            .fail_next_configure
            .store(true, Ordering::Relaxed);
        assert!(failed.setup_initial_windows(&mut backend).is_err());
        assert!(!failed.restart_adoption_in_progress());
        // Configure failure occurs after insertion, unlike the inspection failure
        // above. Production startup retries with a new Jwm, not this object.
        assert!(failed.wintoclient(WindowId::from_raw(304)).is_some());
        assert!(
            backend
                .property_ops
                .get_restart_property(
                    backend.root_window().unwrap(),
                    crate::backend::api::RestartProperty::Snapshot,
                )
                .unwrap()
                .is_some()
        );
        drop(failed);
        let mut retry = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        retry.suppress_layout_animation = true;
        retry.install_restart_state(&backend, &intent).unwrap();
        retry.setup_initial_windows(&mut backend).unwrap();
        assert!(!retry.restart_adoption_in_progress());
        assert_eq!(restart_shape_rectangles(&retry), before);
    }

    #[test]
    fn x11_restart_shape_cannot_transfer_to_recycled_xid_after_verified_adoption() {
        use crate::backend::api::RestartProperty;
        let (old, mut backend, _) =
            restart_shape_fixture(crate::core::layout::LayoutEnum::SCROLLING);
        let intent = old.prepare_restart_state(&backend).unwrap().unwrap();
        let mut fresh = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        fresh.install_restart_state(&backend, &intent).unwrap();
        fresh.restore_restart_monitors(&mut backend);
        for id in [301, 302, 303, 304] {
            manage_window(&mut fresh, &mut backend, id);
        }
        let window = WindowId::from_raw(301);
        let retired = fresh.wintoclient(window).unwrap();
        fresh.unmanage(&mut backend, Some(retired), true).unwrap();
        backend
            .property_ops
            .set_restart_property(
                window,
                RestartProperty::ClientGeneration,
                b"unrelated-generation",
            )
            .unwrap();
        let replacement = manage_window(&mut fresh, &mut backend, 301);
        assert_ne!(retired, replacement);
        fresh.finish_restart_adoption(&mut backend);
        let mon = fresh.state.clients[replacement].mon.unwrap();
        let scope = fresh.layout_resize_scope(mon).unwrap();
        assert!(
            fresh.state.monitors[mon]
                .layout_resizes
                .get(&scope)
                .is_none_or(|context| context.intent.is_none())
        );
        let scrolling = fresh.scrolling_state_for_monitor(mon).unwrap();
        assert!(
            !scrolling
                .columns
                .iter()
                .flatten()
                .any(|key| *key == replacement)
        );
        assert!(
            scrolling
                .columns
                .iter()
                .flatten()
                .any(|key| fresh.state.clients[*key].win == WindowId::from_raw(302))
        );
    }

    #[test]
    fn x11_restart_order_and_selection_require_verified_runtime_identity() {
        use crate::backend::api::RestartProperty;
        use crate::core::layout::LayoutEnum;

        for case in ["verified", "removed", "recycled", "unmarked", "moved"] {
            let (mut old, mut backend, keys) = restart_shape_fixture(LayoutEnum::SCROLLING);
            let old_mon = old.state.monitor_order[0];
            old.state.clients[keys[0]].state.tags |= 2;
            old.state.monitors[old_mon].pertag.as_mut().unwrap().sel[2] = Some(keys[0]);
            let saved_order: Vec<_> = old.state.monitor_clients[old_mon]
                .iter()
                .map(|key| old.state.clients[*key].win)
                .collect();
            let intent = old.prepare_restart_state(&backend).unwrap().unwrap();
            let first = DummyOutputOps.enumerate_outputs().remove(0);
            backend.output_ops.overrides = Some(vec![first, second_output()]);
            let mut fresh = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
            fresh.suppress_layout_animation = true;
            fresh.install_restart_state(&backend, &intent).unwrap();
            fresh.restore_restart_monitors(&mut backend);
            for id in [304, 303, 302, 301] {
                manage_window(&mut fresh, &mut backend, id);
            }
            let window = WindowId::from_raw(301);
            let original = fresh.wintoclient(window).unwrap();
            let mon = fresh.state.clients[original].mon.unwrap();
            let other = fresh
                .state
                .monitor_order
                .iter()
                .copied()
                .find(|key| *key != mon)
                .unwrap();
            let fallback = fresh.wintoclient(WindowId::from_raw(302)).unwrap();
            let mut replacement = None;
            if matches!(case, "removed" | "recycled" | "unmarked") {
                fresh.unmanage(&mut backend, Some(original), true).unwrap();
                if case == "recycled" {
                    backend
                        .property_ops
                        .set_restart_property(
                            window,
                            RestartProperty::ClientGeneration,
                            b"unrelated-generation",
                        )
                        .unwrap();
                } else if case == "unmarked" {
                    backend
                        .property_ops
                        .clear_restart_property(window, RestartProperty::ClientGeneration)
                        .unwrap();
                }
                if case != "removed" {
                    let key = manage_window(&mut fresh, &mut backend, 301);
                    assert_ne!(key, original);
                    assert_eq!(fresh.state.clients[key].mon, Some(mon));
                    replacement = Some(key);
                }
            } else if case == "moved" {
                fresh.sendmon(&mut backend, Some(original), Some(other));
                assert_eq!(fresh.state.clients[original].mon, Some(other));
            }
            // A new client's ordinary focus policy can select the replacement.
            // Choose a verified survivor so that an inherited selection cannot
            // hide behind that unrelated, legitimate new-window behavior.
            fresh.state.monitors[mon].set_selected_client_for_current_tag(Some(fallback));
            fresh.finish_restart_adoption(&mut backend);

            let expected_selection = if case == "verified" {
                original
            } else {
                fallback
            };
            assert_eq!(
                fresh.state.monitors[mon].sel,
                Some(expected_selection),
                "{case}"
            );
            assert_eq!(
                fresh.state.monitors[mon].pertag.as_ref().unwrap().sel[2],
                (case == "verified").then_some(original),
                "inactive-tag history also requires the original runtime identity: {case}"
            );
            let mut expected_order: Vec<_> = saved_order
                .into_iter()
                .filter(|id| case == "verified" || *id != window)
                .collect();
            if replacement.is_some() {
                expected_order.push(window);
            }
            let actual_order: Vec<_> = fresh.state.monitor_clients[mon]
                .iter()
                .map(|key| fresh.state.clients[*key].win)
                .collect();
            assert_eq!(actual_order, expected_order, "{case}");
            if case == "moved" {
                assert_eq!(fresh.state.monitor_clients[other], vec![original]);
                assert_eq!(fresh.state.clients[original].mon, Some(other));
            } else {
                assert!(fresh.state.monitor_clients[other].is_empty());
            }
            if let Some(replacement) = replacement {
                let scrolling = fresh.scrolling_state_for_monitor(mon).unwrap();
                assert!(
                    !scrolling
                        .columns
                        .iter()
                        .flatten()
                        .any(|key| *key == replacement)
                );
            }

            fresh.consume_restart_state(&backend, &intent);
            fresh.state.monitors[mon].set_selected_client_for_current_tag(Some(fallback));
            fresh.finish_restart_adoption(&mut backend);
            assert_eq!(fresh.state.monitors[mon].sel, Some(fallback));
            assert!(!fresh.restart_has_shapes());
        }
    }

    #[test]
    fn x11_restart_restores_weighted_arranged_rectangles() {
        let mut backend = ClientSpyBackend::new();
        backend.restart_identity = true;
        set_class(&backend, "RestartFixture", "restart-fixture");
        let mut old = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        old.suppress_layout_animation = true;
        for (id, weight) in [(201, 0.5), (202, 1.5), (203, 3.0)] {
            let key = manage_window(&mut old, &mut backend, id);
            old.state.clients[key].state.client_fact = weight;
        }
        let mon = old.state.monitor_order[0];
        let monitor = &mut old.state.monitors[mon];
        let pertag = monitor.pertag.as_mut().unwrap();
        pertag.lts[pertag.cur_tag] = std::rc::Rc::new(crate::core::layout::LayoutEnum::TILE);
        pertag.n_masters[pertag.cur_tag] = 0;
        monitor.reload_current_tag_context();
        old.arrange(&mut backend, None);
        let rectangles = |wm: &Jwm| {
            [201, 202, 203].map(|id| {
                let key = wm.wintoclient(WindowId::from_raw(id)).unwrap();
                let g = &wm.state.clients[key].geometry;
                Rect::new(g.x, g.y, g.w, g.h)
            })
        };
        let before = rectangles(&old);
        assert!(before[0].h < before[1].h && before[1].h < before[2].h);
        let intent = old.prepare_restart_state(&backend).unwrap().unwrap();
        let mut fresh = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        fresh.suppress_layout_animation = true;
        fresh.install_restart_state(&backend, &intent).unwrap();
        fresh.restore_restart_monitors(&mut backend);
        for id in [203, 202, 201] {
            manage_window(&mut fresh, &mut backend, id);
        }
        fresh.finish_restart_adoption(&mut backend);
        fresh.arrange(&mut backend, None);
        assert_eq!(rectangles(&fresh), before);
    }

    #[test]
    fn x11_restart_legacy_xcb_empty_identities_restore_tag3_and_tag7() {
        let mut backend = ClientSpyBackend::new();
        backend.restart_identity = true;
        set_class(&backend, "RestartFixture", "restart-fixture");
        let named = vec![
            DummyOutputOps.enumerate_outputs().remove(0),
            second_output(),
        ];
        let mut anonymous = named.clone();
        for output in &mut anonymous {
            output.identity = crate::backend::api::OutputIdentity::connector_only("");
        }
        backend.output_ops.overrides = Some(anonymous);
        let mut old = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        for (index, monitor) in old.state.monitor_order.clone().into_iter().enumerate() {
            let tag = 3 + index * 4;
            let key = insert_restart_fixture_client(
                &mut old,
                901 + index as u64,
                monitor,
                1 << (tag - 1),
            );
            let mon = &mut old.state.monitors[monitor];
            mon.tag_set = [1 << (tag - 1), 1 << (tag - 2)];
            mon.sel_tags = 0;
            let pertag = mon.pertag.as_mut().unwrap();
            pertag.cur_tag = tag;
            pertag.prev_tag = tag - 1;
            pertag.gaps[tag] = 10 + index as i32;
            mon.set_selected_client_for_current_tag(Some(key));
        }
        old.state.sel_mon = Some(old.state.monitor_order[1]);
        let intent = old.prepare_restart_state(&backend).unwrap().unwrap();
        // A real old binary had neither the identity fix nor these newly
        // optional history fields. Exercise that exact upgrade shape.
        let root = backend.root_window().unwrap();
        let bytes = backend
            .property_ops
            .get_restart_property(root, RestartProperty::Snapshot)
            .unwrap()
            .unwrap();
        let mut legacy: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        for monitor in legacy["monitors"].as_array_mut().unwrap() {
            monitor.as_object_mut().unwrap().remove("mru");
            monitor.as_object_mut().unwrap().remove("tag_selected");
        }
        for client in legacy["clients"].as_array_mut().unwrap() {
            client.as_object_mut().unwrap().remove("maximize_anchor");
        }
        backend
            .property_ops
            .set_restart_property(
                root,
                RestartProperty::Snapshot,
                &serde_json::to_vec(&legacy).unwrap(),
            )
            .unwrap();
        backend.output_ops.overrides = Some(named.into_iter().rev().collect());
        let mut fresh = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        fresh.suppress_layout_animation = true;
        fresh.install_restart_state(&backend, &intent).unwrap();
        fresh.restore_restart_monitors(&mut backend);
        for raw in [902, 901] {
            manage_window(&mut fresh, &mut backend, raw);
        }
        fresh.finish_restart_adoption(&mut backend);
        for (index, name) in ["Virtual-1", "Virtual-2"].into_iter().enumerate() {
            let key = fresh
                .wintoclient(WindowId::from_raw(901 + index as u64))
                .unwrap();
            let monitor = fresh.state.clients[key].mon.unwrap();
            assert_eq!(
                fresh.output_key_for_monitor(&backend, monitor).as_deref(),
                Some(name)
            );
            let mon = &fresh.state.monitors[monitor];
            assert_eq!(mon.get_active_tags(), 1 << (2 + index * 4));
            assert_eq!(mon.pertag.as_ref().unwrap().cur_tag, 3 + index * 4);
            assert_eq!(mon.pertag.as_ref().unwrap().prev_tag, 2 + index * 4);
            assert_eq!(mon.layout.gap, 10 + index as i32);
            assert_eq!(mon.sel, Some(key));
        }
        fresh.focus(&mut backend, None).unwrap();
        assert_eq!(
            backend.focus_changes.last(),
            Some(&Some(WindowId::from_raw(902)))
        );
        assert_eq!(
            fresh
                .output_key_for_monitor(&backend, fresh.state.sel_mon.unwrap())
                .as_deref(),
            Some("Virtual-2")
        );
    }

    #[test]
    fn x11_restart_restores_mru_and_inactive_tag_focus_before_new_windows() {
        let mut backend = ClientSpyBackend::new();
        backend.restart_identity = true;
        set_class(&backend, "RestartFixture", "restart-fixture");
        let mut old = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let mon = old.state.monitor_order[0];
        let keys: Vec<_> = [(911, 1), (912, 1), (913, 2), (914, 2)]
            .into_iter()
            .map(|(raw, tags)| insert_restart_fixture_client(&mut old, raw, mon, tags))
            .collect();
        old.state
            .monitor_stack
            .insert(mon, vec![keys[0], keys[2], keys[3], keys[1]]);
        let pertag = old.state.monitors[mon].pertag.as_mut().unwrap();
        pertag.sel[0] = Some(keys[3]);
        pertag.sel[2] = Some(keys[2]);
        // A stale selection on an unrelated tag must not be revived.
        pertag.sel[3] = Some(keys[1]);
        old.state.monitors[mon].set_selected_client_for_current_tag(Some(keys[0]));
        let intent = old.prepare_restart_state(&backend).unwrap().unwrap();
        let mut fresh = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        fresh.suppress_layout_animation = true;
        fresh.install_restart_state(&backend, &intent).unwrap();
        fresh.restore_restart_monitors(&mut backend);
        for raw in [912, 913, 911, 914, 915] {
            manage_window(&mut fresh, &mut backend, raw);
        }
        fresh.finish_restart_adoption(&mut backend);
        let mon = fresh.state.monitor_order[0];
        let stack: Vec<_> = fresh.state.monitor_stack[mon]
            .iter()
            .map(|key| fresh.state.clients[*key].win.raw())
            .collect();
        assert_eq!(stack, vec![911, 913, 914, 912, 915]);
        assert!(fresh.state.monitors[mon].pertag.as_ref().unwrap().sel[3].is_none());
        fresh.consume_restart_state(&backend, &intent);
        for (mask, expected) in [(2, 913), (CONFIG.load().tagmask(), 914), (1, 911)] {
            fresh
                .view(&mut backend, &crate::jwm::types::WMArgEnum::UInt(mask))
                .unwrap();
            let selected = fresh.state.monitors[mon].sel.unwrap();
            assert_eq!(fresh.state.clients[selected].win.raw(), expected);
        }
    }

    #[test]
    fn x11_restart_maximized_tiles_return_to_their_original_slots() {
        use crate::core::layout::LayoutEnum;
        use crate::core::maximize::MaximizeOrigin;
        for (unmaximize, invalid_reference) in [
            (vec![0], ""),
            (vec![0, 1], ""),
            (vec![1, 0], ""),
            (vec![0], "owner"),
            (vec![0], "anchor"),
            (vec![0], "recycled-anchor"),
        ] {
            let (mut old, mut backend, keys) = restart_shape_fixture(LayoutEnum::TILE);
            // New windows normally attach at the master position. Establish
            // the order explicitly so 301 is the master whose slot we restore.
            let mon = old.state.clients[keys[0]].mon.unwrap();
            old.state.monitor_clients.insert(mon, keys.clone());
            old.arrange(&mut backend, None);
            for key in keys.iter().take(unmaximize.len()) {
                old.set_client_maximized(
                    &mut backend,
                    *key,
                    MaximizeAxes::BOTH,
                    MaximizeOrigin::User,
                )
                .unwrap();
            }
            assert_eq!(
                old.state.clients[keys[0]].state.maximize_restore_anchor,
                Some(keys[1])
            );
            let intent = old.prepare_restart_state(&backend).unwrap().unwrap();
            if matches!(invalid_reference, "owner" | "anchor") {
                let raw = if invalid_reference == "owner" {
                    301
                } else {
                    302
                };
                backend
                    .property_ops
                    .set_restart_property(
                        WindowId::from_raw(raw),
                        RestartProperty::ClientGeneration,
                        b"unrelated-generation",
                    )
                    .unwrap();
            }
            let mut fresh = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
            fresh.suppress_layout_animation = true;
            fresh.install_restart_state(&backend, &intent).unwrap();
            fresh.restore_restart_monitors(&mut backend);
            for raw in [304, 301, 303, 302] {
                let previous =
                    &old.state.clients[old.wintoclient(WindowId::from_raw(raw)).unwrap()];
                let axes = previous.state.maximized_axes();
                backend
                    .property_ops
                    .maximized_vert
                    .store(axes.vert, Ordering::Relaxed);
                backend
                    .property_ops
                    .maximized_horz
                    .store(axes.horz, Ordering::Relaxed);
                *backend.property_ops.maximize_restore.lock().unwrap() = previous
                    .geometry
                    .maximize_restore_rect
                    .map(|rect| MaximizeRestoreState {
                        restore_rect: MinimizedRestoreRect {
                            x: rect.x,
                            y: rect.y,
                            w: rect.w,
                            h: rect.h,
                        },
                        promoted: previous.state.maximize_restore_tiled,
                    });
                manage_window(&mut fresh, &mut backend, raw);
            }
            if invalid_reference == "recycled-anchor" {
                let original = fresh.wintoclient(WindowId::from_raw(302)).unwrap();
                fresh.unmanage(&mut backend, Some(original), true).unwrap();
                backend
                    .property_ops
                    .set_restart_property(
                        WindowId::from_raw(302),
                        RestartProperty::ClientGeneration,
                        b"unrelated-generation",
                    )
                    .unwrap();
                backend
                    .property_ops
                    .maximized_vert
                    .store(false, Ordering::Relaxed);
                backend
                    .property_ops
                    .maximized_horz
                    .store(false, Ordering::Relaxed);
                *backend.property_ops.maximize_restore.lock().unwrap() = None;
                let replacement = manage_window(&mut fresh, &mut backend, 302);
                assert_ne!(replacement, original);
            }
            fresh.finish_restart_adoption(&mut backend);
            let first = fresh.wintoclient(WindowId::from_raw(301)).unwrap();
            let second = fresh.wintoclient(WindowId::from_raw(302)).unwrap();
            assert_eq!(
                fresh.state.clients[first].state.maximize_restore_anchor,
                invalid_reference.is_empty().then_some(second),
                "{invalid_reference}"
            );
            if !invalid_reference.is_empty() {
                continue;
            }
            fresh.consume_restart_state(&backend, &intent);
            for index in unmaximize {
                let key = fresh.wintoclient(WindowId::from_raw(301 + index)).unwrap();
                fresh
                    .set_client_maximized(
                        &mut backend,
                        key,
                        MaximizeAxes::NONE,
                        MaximizeOrigin::User,
                    )
                    .unwrap();
            }
            let mon = fresh.state.clients[first].mon.unwrap();
            let order: Vec<_> = fresh.state.monitor_clients[mon]
                .iter()
                .map(|key| fresh.state.clients[*key].win.raw())
                .collect();
            assert_eq!(order, vec![301, 302, 303, 304]);
        }
    }

    #[test]
    fn x11_restart_rearms_pointer_focus_guard_after_empty_or_slow_adoption() {
        use std::time::{Duration, Instant};
        for has_client in [false, true] {
            let mut backend = ClientSpyBackend::new();
            backend.restart_identity = true;
            set_class(&backend, "RestartFixture", "restart-fixture");
            backend.output_ops.overrides = Some(vec![
                DummyOutputOps.enumerate_outputs().remove(0),
                second_output(),
            ]);
            let mut old = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
            let selected = old.state.monitor_order[1];
            for (index, key) in old.state.monitor_order.clone().into_iter().enumerate() {
                let mon = &mut old.state.monitors[key];
                mon.tag_set = [1 << (2 + index * 4), 1];
                mon.pertag.as_mut().unwrap().cur_tag = 3 + index * 4;
            }
            if has_client {
                let client = insert_restart_fixture_client(&mut old, 921, selected, 1 << 6);
                old.state.monitors[selected].set_selected_client_for_current_tag(Some(client));
            }
            old.state.sel_mon = Some(selected);
            let intent = old.prepare_restart_state(&backend).unwrap().unwrap();
            let mut fresh = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
            fresh.suppress_layout_animation = true;
            fresh.install_restart_state(&backend, &intent).unwrap();
            fresh.restore_restart_monitors(&mut backend);
            if has_client {
                manage_window(&mut fresh, &mut backend, 921);
            }
            fresh.suppress_mouse_focus_until = Some(Instant::now() - Duration::from_secs(1));
            let finished = Instant::now();
            fresh.finish_restart_adoption(&mut backend);
            let left = fresh.state.monitor_order[0];
            let right = fresh.state.monitor_order[1];
            assert_eq!(fresh.state.sel_mon, Some(right));
            assert_eq!(fresh.state.motion_mon, Some(left));
            assert_eq!(fresh.last_mouse_root, (0.0, 0.0));
            assert!(
                fresh.suppress_mouse_focus_until.unwrap() >= finished + Duration::from_millis(300)
            );

            // Setup may spend more time arranging bars or loading wallpaper
            // after adoption. Its final handoff must restart the guard too.
            fresh.suppress_mouse_focus_until = Some(Instant::now() - Duration::from_secs(1));
            let completed = Instant::now();
            fresh.protect_restart_focus(&mut backend);
            assert!(
                fresh.suppress_mouse_focus_until.unwrap() >= completed + Duration::from_millis(300)
            );
            fresh.suppress_mouse_focus_until = Some(Instant::now() - Duration::from_secs(1));
            fresh
                .on_motion_notify_internal(&mut backend, None, 1, 1, 0)
                .unwrap();
            assert_eq!(
                fresh.state.sel_mon,
                Some(right),
                "stationary pointer must retain the restored screen"
            );
            fresh
                .on_motion_notify_internal(&mut backend, None, 1921, 1, 0)
                .unwrap();
            fresh.suppress_mouse_focus_until = Some(Instant::now() - Duration::from_secs(1));
            fresh
                .on_motion_notify_internal(&mut backend, None, 1, 1, 0)
                .unwrap();
            assert_eq!(
                fresh.state.sel_mon,
                Some(left),
                "crossing screens must resume ordinary pointer focus"
            );
        }
    }

    #[test]
    fn x11_restart_missing_selected_output_follows_focus_without_replacing_survivor_tag() {
        use crate::core::layout::LayoutEnum;
        for survivor_tag in [3, 7] {
            let mut backend = ClientSpyBackend::new();
            backend.restart_identity = true;
            set_class(&backend, "RestartFixture", "restart-fixture");
            let first = DummyOutputOps.enumerate_outputs().remove(0);
            let second = second_output();
            let mut third = second.clone();
            third.id = crate::backend::common_define::OutputId(2);
            third.name = "Virtual-3".into();
            third.identity = crate::backend::api::OutputIdentity::connector_only("Virtual-3");
            third.x = 3840;
            backend.output_ops.overrides = Some(vec![first.clone(), second.clone(), third]);
            let mut old = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
            for (index, tag) in [(1, survivor_tag), (2, 3)] {
                let key = old.state.monitor_order[index];
                let client = insert_restart_fixture_client(
                    &mut old,
                    930 + index as u64,
                    key,
                    1 << (tag - 1),
                );
                let mon = &mut old.state.monitors[key];
                mon.tag_set = [1 << (tag - 1), 2];
                let pertag = mon.pertag.as_mut().unwrap();
                pertag.cur_tag = tag;
                pertag.prev_tag = 2;
                pertag.lts[tag] = std::rc::Rc::new(LayoutEnum::TILE);
                pertag.m_facts[tag] = 0.63;
                pertag.gaps[tag] = 9;
                mon.set_selected_client_for_current_tag(Some(client));
            }
            old.state.sel_mon = Some(old.state.monitor_order[2]);
            let intent = old.prepare_restart_state(&backend).unwrap().unwrap();
            backend.output_ops.overrides = Some(vec![second, first]);
            let mut fresh = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
            fresh.suppress_layout_animation = true;
            fresh.install_restart_state(&backend, &intent).unwrap();
            fresh.restore_restart_monitors(&mut backend);
            for raw in [932, 931] {
                manage_window(&mut fresh, &mut backend, raw);
            }
            fresh.state.sel_mon = fresh.state.monitor_order.iter().copied().find(|key| {
                fresh.output_key_for_monitor(&backend, *key).as_deref() == Some("Virtual-1")
            });
            fresh.finish_restart_adoption(&mut backend);
            let migrated = fresh.wintoclient(WindowId::from_raw(932)).unwrap();
            let survivor = fresh.wintoclient(WindowId::from_raw(931)).unwrap();
            let mon = fresh.state.clients[survivor].mon.unwrap();
            assert_eq!(fresh.state.clients[migrated].mon, Some(mon));
            assert_eq!(fresh.state.clients[migrated].state.tags, 1 << 2);
            assert_eq!(fresh.state.sel_mon, Some(mon));
            assert_eq!(
                fresh.output_key_for_monitor(&backend, mon).as_deref(),
                Some("Virtual-2")
            );
            let monitor = &fresh.state.monitors[mon];
            assert_eq!(monitor.get_active_tags(), 1 << (survivor_tag - 1));
            assert_eq!(monitor.pertag.as_ref().unwrap().cur_tag, survivor_tag);
            assert_eq!(monitor.pertag.as_ref().unwrap().prev_tag, 2);
            assert_eq!(monitor.layout.m_fact, 0.63);
            assert_eq!(monitor.layout.gap, 9);
            assert_eq!(*monitor.lt, LayoutEnum::TILE);
            let expected = if survivor_tag == 3 {
                migrated
            } else {
                survivor
            };
            assert_eq!(monitor.sel, Some(expected));
            fresh.focus(&mut backend, None).unwrap();
            assert_eq!(
                backend.focus_changes.last(),
                Some(&Some(fresh.state.clients[expected].win))
            );
        }
    }

    #[test]
    fn x11_restart_two_monitor_state_roundtrips_after_reversed_enumeration() {
        let mut backend = ClientSpyBackend::new();
        backend.restart_identity = true;
        set_class(&backend, "RestartFixture", "restart-fixture");
        let first = DummyOutputOps.enumerate_outputs().remove(0);
        backend.output_ops.overrides = Some(vec![first.clone(), second_output()]);
        let mut old = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        for (index, mon) in old.state.monitor_order.clone().into_iter().enumerate() {
            let mut keys = Vec::new();
            for offset in [2, 1] {
                let mut client = crate::core::models::WMClient::new(WindowId::from_raw(
                    100 + index as u64 * 10 + offset,
                ));
                client.mon = Some(mon);
                client.state.tags = 1 << (2 + index * 4);
                client.state.client_fact = offset as f32 + index as f32 * 0.25;
                client.class = "RestartFixture".into();
                let key = old.insert_client(client);
                keys.push(key);
            }
            old.state.monitor_clients.insert(mon, keys.clone());
            old.state.monitor_stack.insert(mon, keys.clone());
            let monitor = &mut old.state.monitors[mon];
            monitor.sel_tags = index;
            monitor.tag_set[index] = 1 << (2 + index * 4);
            monitor.tag_set[1 - index] = 1 << (1 + index * 4);
            let pertag = monitor.pertag.as_mut().unwrap();
            pertag.cur_tag = 3 + index * 4;
            pertag.prev_tag = 2 + index * 4;
            pertag.lts[pertag.cur_tag] = std::rc::Rc::new(crate::core::layout::LayoutEnum::TILE);
            pertag.prev_lts[pertag.cur_tag] =
                std::rc::Rc::new(crate::core::layout::LayoutEnum::FLOAT);
            pertag.m_facts[pertag.cur_tag] = 0.6 + index as f32 * 0.1;
            pertag.n_masters[pertag.cur_tag] = 2 + index as u32;
            pertag.gaps[pertag.cur_tag] = 11 + index as i32;
            pertag.show_bars[pertag.cur_tag] = index == 0;
            monitor.set_selected_client_for_current_tag(Some(keys[0]));
        }
        old.state.sel_mon = Some(old.state.monitor_order[1]);
        let intent = old.prepare_restart_state(&backend).unwrap().unwrap();
        backend.output_ops.overrides = Some(vec![second_output(), first]);
        let mut fresh = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        fresh.suppress_layout_animation = true;
        fresh.install_restart_state(&backend, &intent).unwrap();
        fresh.restore_restart_monitors(&mut backend);
        for raw in [101, 111, 102, 112] {
            manage_window(&mut fresh, &mut backend, raw);
        }
        fresh.finish_restart_adoption(&mut backend);
        for (index, name) in ["Virtual-1", "Virtual-2"].into_iter().enumerate() {
            let mon = fresh
                .state
                .monitor_order
                .iter()
                .copied()
                .find(|key| fresh.output_key_for_monitor(&backend, *key).as_deref() == Some(name))
                .unwrap();
            let monitor = &fresh.state.monitors[mon];
            assert_eq!(monitor.sel_tags, index);
            assert_eq!(monitor.tag_set[index], 1 << (2 + index * 4));
            assert_eq!(monitor.tag_set[1 - index], 1 << (1 + index * 4));
            let pertag = monitor.pertag.as_ref().unwrap();
            assert_eq!(
                (pertag.cur_tag, pertag.prev_tag),
                (3 + index * 4, 2 + index * 4)
            );
            assert_eq!(monitor.layout.n_master, 2 + index as u32);
            assert_eq!(monitor.layout.m_fact, 0.6 + index as f32 * 0.1);
            assert_eq!(monitor.layout.gap, 11 + index as i32);
            assert_eq!(pertag.show_bars[pertag.cur_tag], index == 0);
            assert_eq!(*monitor.lt, crate::core::layout::LayoutEnum::TILE);
            assert_eq!(*monitor.prev_lt, crate::core::layout::LayoutEnum::FLOAT);
            let ids: Vec<_> = fresh.state.monitor_clients[mon]
                .iter()
                .map(|key| fresh.state.clients[*key].win.raw())
                .collect();
            assert_eq!(ids, vec![102 + index as u64 * 10, 101 + index as u64 * 10]);
            let weights: Vec<_> = fresh.state.monitor_clients[mon]
                .iter()
                .map(|key| fresh.state.clients[*key].state.client_fact)
                .collect();
            assert_eq!(
                weights,
                vec![2.0 + index as f32 * 0.25, 1.0 + index as f32 * 0.25]
            );
            assert_eq!(
                fresh.state.clients[monitor.sel.unwrap()].win.raw(),
                102 + index as u64 * 10
            );
        }
        assert_eq!(
            fresh
                .output_key_for_monitor(&backend, fresh.state.sel_mon.unwrap())
                .as_deref(),
            Some("Virtual-2")
        );
        fresh.consume_restart_state(&backend, &intent);
        let next = fresh.prepare_restart_state(&backend).unwrap().unwrap();
        assert!(
            backend
                .property_ops
                .get_restart_property(WindowId::from_raw(0), RestartProperty::Snapshot)
                .unwrap()
                .is_some()
        );
        fresh.clear_restart_state(&backend, &next);
    }
}

#[cfg(test)]
mod monitor_focus_notification_tests {
    use super::missing_monitor_focus_updates;

    #[test]
    fn monitor_focus_supplement_follows_successful_focus_and_bar_notifications() {
        let body = include_str!("client.rs")
            .split_once("pub(crate) fn handle_monitor_switch_by_key(")
            .unwrap()
            .1
            .split_once("pub(crate) fn unmanage(")
            .unwrap()
            .0;
        let capture = body.find("let previous_target =").unwrap();
        let switch = body.find("self.state.sel_mon = new_monitor_key").unwrap();
        let focus = body.find("self.focus(backend, target)?").unwrap();
        let bar = body
            .find("self.broadcast_monitor_bar_ipc(backend, monitor_key)")
            .unwrap();
        let supplement = body
            .find("for client_key in missing_monitor_focus_updates(")
            .unwrap();
        let dispatch = body
            .find("self.broadcast_window_state_ipc(backend, client_key)")
            .unwrap();
        assert!(capture < switch && switch < focus && focus < bar);
        assert!(bar < supplement && supplement < dispatch);
    }

    #[test]
    fn monitor_focus_updates_complete_global_changes_without_duplicates() {
        let choices = [None, Some(1), Some(2), Some(3)];
        for previous_global in choices {
            for previous_target in choices {
                for current in choices {
                    let already_sent: Vec<_> = if previous_target != current {
                        [previous_target, current].into_iter().flatten().collect()
                    } else {
                        Vec::new()
                    };
                    let additional: Vec<_> =
                        missing_monitor_focus_updates(previous_global, previous_target, current)
                            .into_iter()
                            .flatten()
                            .collect();
                    assert!(additional.iter().all(|key| !already_sent.contains(key)));
                    assert!(additional.len() < 2 || additional[0] != additional[1]);
                    if previous_global == current {
                        assert!(additional.is_empty());
                    } else {
                        for changed in [previous_global, current].into_iter().flatten() {
                            assert!(
                                already_sent.contains(&changed) || additional.contains(&changed)
                            );
                        }
                    }
                }
            }
        }
    }
}
