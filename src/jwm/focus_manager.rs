//! 焦点管理模块
//!
//! 这个模块包含所有窗口焦点管理相关的功能

use crate::backend::api::{Backend, MaximizeAxes};
use crate::backend::common_define::WindowId;
use crate::config::CONFIG;
use crate::core::animation::AnimationKind;
use crate::core::directional_focus::Direction;
use crate::core::layout::LayoutEnum;
use crate::core::maximize::MaximizeOrigin;
use crate::core::models::{ClientKey, MonitorKey, ScrollingState, WMMonitor};
use crate::core::types::Rect;
use crate::jwm::Jwm;
use crate::jwm::statusbar::StatusBarBuilder;
use crate::jwm::types::WMArgEnum;
use crate::jwm::visibility::hidden_x_left_of_desktop;
use log::{debug, info};
use std::collections::HashMap;
use std::time::{Duration, Instant};

const EXPLICIT_FOCUS_MOUSE_SUPPRESSION: Duration = Duration::from_millis(300);

#[derive(Clone)]
struct RevealNavigationSnapshot {
    selected_monitor: Option<MonitorKey>,
    selected_client: Option<ClientKey>,
    target_monitor: MonitorKey,
    target_state: WMMonitor,
    target_stack: Option<Vec<ClientKey>>,
    sticky_tags: Vec<(ClientKey, u32)>,
    scrolling_states: Vec<((MonitorKey, u32), ScrollingState)>,
}

impl Jwm {
    fn remember_scrolling_focus_for_client(&mut self, client_key: ClientKey) {
        let mon_key = match self.state.clients.get(client_key).and_then(|c| c.mon) {
            Some(mon_key) => mon_key,
            None => return,
        };
        let is_scrolling = self
            .state
            .monitors
            .get(mon_key)
            .map(|monitor| *monitor.lt == LayoutEnum::SCROLLING)
            .unwrap_or(false);
        if !is_scrolling || !self.is_client_visible_on_monitor(client_key, mon_key) {
            return;
        }
        if let Some(state) = self.scrolling_state_for_monitor_mut(mon_key) {
            state.remember_focus(client_key);
        }
    }

    /// 处理 FocusIn 事件：当焦点被其他窗口抢占时，重新设置焦点
    pub(crate) fn focusin(
        &mut self,
        backend: &mut dyn Backend,
        event_window: WindowId,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let sel_client_key = self.get_selected_client_key();
        if let Some(client_key) = sel_client_key {
            if !self.is_application_focus_eligible(client_key) {
                return self.focus(backend, None);
            }
            if let Some(client) = self.state.clients.get(client_key) {
                if event_window != client.win {
                    if self.wintoclient(event_window).is_some() {
                        self.setfocus(backend, client_key)?;
                    } else {
                        // 是未知窗口（可能是输入法、系统弹窗等），允许它持有焦点
                        // 不要调用 setfocus
                        // debug!("Focus stolen by unmanaged window, ignoring allow...");
                    }
                }
            }
        }
        Ok(())
    }

    /// 切换焦点到不同的显示器
    ///
    /// 参数 arg 应为 `Int(i)`，表示方向：+1 下一个，-1 上一个
    pub fn focusmon(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if self.state.monitor_order.len() <= 1 {
            return Ok(());
        }

        if let WMArgEnum::Int(i) = arg {
            if let Some(target_mon_key) = self.dirtomon(i) {
                if Some(target_mon_key) == self.state.sel_mon {
                    return Ok(());
                }
                // The switch focuses the target monitor and publishes
                // `monitor/focus`, `monitor/bar` and the window states once;
                // repeating them here sent every event twice.
                self.switch_to_monitor(backend, target_mon_key)?;
            }
        }
        Ok(())
    }

    /// Focus the next monitor and open its numbered tag.
    pub fn focusmon_tag(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let WMArgEnum::Int(tag) = *arg else {
            return Ok(());
        };
        if tag < 1 || tag as usize > CONFIG.load().tags_length() {
            return Ok(());
        }
        let Some(target) = self
            .dirtomon(&1)
            .filter(|&key| Some(key) != self.state.sel_mon)
        else {
            return Ok(());
        };
        // Prepare the destination view before handing it the keyboard.
        // Otherwise the current window on that monitor briefly gets focus
        // (and loses its urgent hint), even though we are opening another tag.
        self.view_on_monitor(backend, target, 1 << (tag - 1))?;
        self.switch_to_monitor(backend, target)
    }

    /// 在窗口栈中切换焦点（Alt+j/k）
    ///
    /// 参数 arg 应为 `Int(i)`：正数向下，负数向上
    pub fn focusstack(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let direction = match *arg {
            WMArgEnum::Int(i) => i,
            _ => return Ok(()),
        };

        if direction == 0 {
            return Ok(());
        }

        // The zero-direction no-op is shared by every layout. Only delegate
        // after validating it; scrolling treats non-positive steps as "up".
        if self.is_scrolling_layout() {
            return self.scrolling_focus_window(backend, arg);
        }

        if let Some(client_key) = self.adjacent_visible_client(direction)? {
            self.focus_navigation_target(backend, client_key)?;
        }
        Ok(())
    }

    /// A monitor remains navigable when its active workspace is empty.
    fn directional_context(
        &self,
        backend: &dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<Option<(MonitorKey, Direction)>, Box<dyn std::error::Error>> {
        let WMArgEnum::StringVec(names) = arg else {
            return Err("directional action requires a direction".into());
        };
        let [name] = names.as_slice() else {
            return Err("directional action requires exactly one direction".into());
        };
        let direction = Direction::parse(name).ok_or("invalid window direction")?;
        let Some(mon) = self.state.sel_mon else {
            return Ok(None);
        };
        if !self.state.monitors.contains_key(mon)
            || backend.compositor_session_locked()
            || self.monitor_key_is_locked(mon)
            || self.features.system_ui.is_active()
            || self.features.screenshot.active
            || self.features.overview.active
            || self.features.expose_active
            || self.features.peek_active
            || self.drag_ctl.is_some()
            || self.tab_drag.is_some()
            || self.wallpaper_drag.is_some()
        {
            return Ok(None);
        }
        Ok(Some((mon, direction)))
    }

    pub(super) fn directional_request(
        &self,
        backend: &dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<Option<(MonitorKey, ClientKey, Direction)>, Box<dyn std::error::Error>> {
        let Some((mon, direction)) = self.directional_context(backend, arg)? else {
            return Ok(None);
        };
        Ok(self.state.monitors[mon]
            .sel
            .map(|current| (mon, current, direction)))
    }

    fn neighboring_monitor(&self, source: MonitorKey, direction: Direction) -> Option<MonitorKey> {
        let bounds = |key| {
            let g = &self.state.monitors.get(key)?.geometry;
            Some(Rect::new(g.m_x, g.m_y, g.m_w, g.m_h))
        };
        let candidates = self
            .state
            .monitor_order
            .iter()
            .copied()
            .filter(|&key| key != source && !self.monitor_key_is_locked(key))
            .filter_map(|key| bounds(key).map(|rect| (key, rect)));
        direction.monitor_neighbor(bounds(source)?, candidates)
    }

    pub(crate) fn focus_monitor_direction(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if let Some((source, direction)) = self.directional_context(backend, arg)?
            && let Some(target) = self.neighboring_monitor(source, direction)
        {
            self.switch_to_monitor(backend, target)?;
        }
        Ok(())
    }

    pub(crate) fn send_monitor_direction(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some((source, key, direction)) = self.directional_request(backend, arg)? else {
            return Ok(());
        };
        if !self.is_application_focus_eligible(key)
            || !self.is_client_visible_on_monitor(key, source)
            || self.state.clients[key].mon != Some(source)
            || self.state.clients[key].state.is_sticky
        {
            return Ok(());
        }
        if let Some(target) = self.neighboring_monitor(source, direction) {
            let tags = self.state.monitors[target].get_active_tags();
            self.move_client_to_monitor_tag(backend, key, target, tags)?;
        }
        Ok(())
    }

    pub(super) fn directional_neighbor(
        &self,
        mon: MonitorKey,
        current: ClientKey,
        direction: Direction,
        eligible: impl Fn(ClientKey) -> bool,
    ) -> Option<ClientKey> {
        let monitor = self.state.monitors.get(mon)?;
        let bounds = |key| {
            let client = self.state.clients.get(key)?;
            let g = &client.geometry;
            if client.mon != Some(mon)
                || !self.is_application_focus_eligible(key)
                || !self.is_client_visible_on_monitor(key, mon)
                || g.w <= 0
                || g.h <= 0
            {
                return None;
            }
            let border = g.border_w.max(0).saturating_mul(2);
            Some(Rect::new(
                g.x,
                g.y,
                g.w.saturating_add(border),
                g.h.saturating_add(border),
            ))
        };
        let origin = bounds(current)?;
        if self.state.clients[current].state.is_fullscreen
            && CONFIG.load().behavior().lock_fullscreen
        {
            return None;
        }
        let g = &monitor.geometry;
        let screen = Rect::new(g.m_x, g.m_y, g.m_w, g.m_h);
        let candidates = self
            .get_monitor_stack(mon)
            .iter()
            .copied()
            .filter(|&key| key != current && eligible(key))
            .filter_map(|key| bounds(key).map(|rect| (key, rect)));
        direction.neighbor(screen, origin, candidates)
    }

    /// Scrolling has logical columns, including intentionally offscreen windows.
    pub(crate) fn focus_direction(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some((mon, current, direction)) = self.directional_request(backend, arg)? else {
            return Ok(());
        };
        if self.is_scrolling_layout() {
            return match direction {
                Direction::Left => self.scrolling_focus_column(backend, &WMArgEnum::Int(-1)),
                Direction::Right => self.scrolling_focus_column(backend, &WMArgEnum::Int(1)),
                Direction::Up => self.scrolling_focus_window(backend, &WMArgEnum::Int(-1)),
                Direction::Down => self.scrolling_focus_window(backend, &WMArgEnum::Int(1)),
            };
        }
        if let Some(target) = self.directional_neighbor(mon, current, direction, |_| true) {
            self.focus_navigation_target(backend, target)?;
        }
        Ok(())
    }

    /// Stack cycling and directional focus both retarget the V-stack animation
    /// and publish the same focus, stacking and bar updates.
    fn focus_navigation_target(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.focus(backend, Some(client_key))?;
        self.restack(backend, self.state.sel_mon)?;

        // V-stack: re-arrange so new focus moves to center
        if self.is_vstack_layout() {
            if let Some(mk) = self.state.sel_mon {
                // Save each visible tiled client's current visual rect BEFORE
                // arrangemon overwrites client.geometry.  When the compositor
                // is active, resizeclient moves the real X11 window to the
                // target instantly, so the old geometry values that resizeclient
                // stores in old_x/old_y can already equal the target from a
                // previous identical layout pass, causing the animation to be
                // skipped (current_visual == target).  By snapshotting the
                // visual rect here we can inject the correct "from" rect.
                let pre_rects: HashMap<ClientKey, Rect> = {
                    let now = Instant::now();
                    self.tileable_clients(mk)
                        .map(|tile| {
                            let k = tile.key;
                            let visual = self
                                .animations
                                .current_visual_rect(k, now)
                                .or_else(|| {
                                    self.state.clients.get(k).map(|c| {
                                        Rect::new(
                                            c.geometry.x,
                                            c.geometry.y,
                                            c.geometry.w,
                                            c.geometry.h,
                                        )
                                    })
                                })
                                .unwrap_or_default();
                            (k, visual)
                        })
                        .collect()
                };

                self.arrangemon(backend, mk);

                // Patch animations: always retarget changed clients from the
                // pre-snapshot visual rect to the new layout target so vstack
                // focus cycling (Alt+j/k) consistently shows move animation.
                for (ck, pre_rect) in &pre_rects {
                    if let Some(client) = self.state.clients.get(*ck) {
                        let target = Rect::new(
                            client.geometry.x,
                            client.geometry.y,
                            client.geometry.w,
                            client.geometry.h,
                        );
                        if *pre_rect != target {
                            let cfg = CONFIG.load();
                            if cfg.animation_enabled() {
                                let duration = cfg.animation_duration();
                                let easing = cfg.animation_easing();
                                self.animations.start(
                                    *ck,
                                    *pre_rect,
                                    target,
                                    duration,
                                    easing,
                                    AnimationKind::Layout,
                                );
                            }
                        }
                    }
                }

                let _ = self.restack(backend, Some(mk));
                // V-stack focus cycling rearranges sibling geometries;
                // focus() only emits focus flips, so broadcast here.
                self.broadcast_visible_window_states_on_monitor(backend, mk);
            }
        }

        self.suppress_mouse_focus_until =
            Some(std::time::Instant::now() + std::time::Duration::from_millis(200));
        if let Some(mk) = self.state.sel_mon {
            self.broadcast_monitor_bar_ipc(backend, mk);
        }
        Ok(())
    }

    /// IPC: focus_none — 取消所有窗口焦点，聚焦到 root window
    pub fn focus_none(
        &mut self,
        backend: &mut dyn Backend,
        _arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        info!("[focus_none]");
        // `focus(None)` means "pick the best client", which just re-focused
        // the current window. Drop focus to the root instead, the way
        // `refocus` does before focusing back.
        let previous_focus = self.get_selected_client_key();
        let monitor_num = self
            .state
            .sel_mon
            .and_then(|mon_key| self.state.monitors.get(mon_key))
            .map(|monitor| monitor.num);
        if let Some(client_key) = previous_focus {
            self.unfocus_client(backend, client_key, true)?;
        }
        self.set_root_focus(backend)?;
        self.update_monitor_selection_by_key(None);
        // Bars publish only monitors marked pending; without this the bar
        // kept showing the window that no longer has focus.
        self.mark_bar_update_needed_if_visible(monitor_num);
        self.flush_pending_bar_updates();
        if let Some(mk) = self.state.sel_mon {
            self.broadcast_monitor_bar_ipc(backend, mk);
        }
        // Publish after selection is authoritative and the existing bar
        // notifications are complete. Missing clients are ignored by the helper.
        if let Some(client_key) = previous_focus {
            self.broadcast_window_state_ipc(backend, client_key);
        }
        Ok(())
    }

    /// IPC: focus_window — 按窗口 ID 聚焦指定窗口
    pub fn focus_window(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let win_id = match arg {
            WMArgEnum::UInt64(id) => *id,
            _ => return Err("focus_window requires a window id".into()),
        };
        info!("[focus_window] id={}", win_id);
        if !self.reveal_and_focus(backend, WindowId::from_raw(win_id))? {
            return Err(format!("window {win_id} not found").into());
        }
        if let Some(mk) = self.state.sel_mon {
            self.broadcast_monitor_bar_ipc(backend, mk);
        }
        Ok(())
    }

    fn capture_reveal_navigation(
        &self,
        target_monitor: MonitorKey,
    ) -> Option<RevealNavigationSnapshot> {
        let target_state = self.state.monitors.get(target_monitor)?.clone();
        let sticky_tags = self
            .state
            .monitor_clients
            .get(target_monitor)
            .into_iter()
            .flatten()
            .filter_map(|client_key| {
                self.state
                    .clients
                    .get(*client_key)
                    .filter(|client| client.state.is_sticky)
                    .map(|client| (*client_key, client.state.tags))
            })
            .collect();
        let scrolling_states = self
            .scrolling_states
            .iter()
            .filter(|((monitor, _), _)| *monitor == target_monitor)
            .map(|(key, state)| (*key, state.clone()))
            .collect();
        Some(RevealNavigationSnapshot {
            selected_monitor: self.state.sel_mon,
            selected_client: self.get_selected_client_key(),
            target_monitor,
            target_state,
            target_stack: self.state.monitor_stack.get(target_monitor).cloned(),
            sticky_tags,
            scrolling_states,
        })
    }

    /// Restore only the navigation context around a failed hidden-window
    /// reveal. Scratchpad placement is intentionally captured after its
    /// ownership migration, so this never sends a retryable Dock item back to
    /// the source monitor; it only undoes monitor/tag/focus changes made while
    /// attempting the reveal.
    fn rollback_failed_reveal_navigation(
        &mut self,
        backend: &mut dyn Backend,
        snapshot: &RevealNavigationSnapshot,
        win: WindowId,
    ) {
        let current_target_selection =
            self.state
                .monitors
                .get(snapshot.target_monitor)
                .and_then(|monitor| {
                    monitor
                        .get_selected_client_for_current_tag()
                        .or(monitor.sel)
                });
        if let Some(current) = current_target_selection
            && Some(current) != snapshot.selected_client
            && let Err(error) = self.unfocus_client(backend, current, false)
        {
            log::warn!(
                "could not clear temporary target focus while rolling back reveal for {win:?}: {error}"
            );
        }

        if let Some(target) = self.state.monitors.get_mut(snapshot.target_monitor) {
            *target = snapshot.target_state.clone();
        }
        match &snapshot.target_stack {
            Some(stack) => {
                self.state
                    .monitor_stack
                    .insert(snapshot.target_monitor, stack.clone());
            }
            None => {
                self.state.monitor_stack.remove(snapshot.target_monitor);
            }
        }
        for &(client_key, tags) in &snapshot.sticky_tags {
            if let Some(client) = self.state.clients.get_mut(client_key) {
                client.state.tags = tags;
            }
        }
        self.scrolling_states
            .retain(|(monitor, _), _| *monitor != snapshot.target_monitor);
        self.scrolling_states
            .extend(snapshot.scrolling_states.iter().cloned());
        self.state.sel_mon = snapshot.selected_monitor;

        // Never trust the pre-failure stacking cache: both `view` and focus
        // may already have changed the real server stack before reporting an
        // error. Force an authoritative arrange/restack of the restored view.
        self.last_stacking.remove(snapshot.target_monitor);
        self.arrange(backend, Some(snapshot.target_monitor));

        let selected_client = snapshot
            .selected_client
            .filter(|client_key| self.is_client_visible_by_key(*client_key));
        let focus_result = if selected_client.is_some() {
            self.focus(backend, selected_client)
        } else {
            let result = self.set_root_focus(backend);
            self.update_monitor_selection_by_key(None);
            result
        };
        if let Err(error) = focus_result {
            log::warn!("could not restore focus after failed reveal for {win:?}: {error}");
        }

        // `focus` promotes its client in the logical stack. Put the exact
        // pre-navigation order back, then force the physical stack to match;
        // selected-window promotion remains an explicit restack policy.
        if let Some(stack) = &snapshot.target_stack {
            self.state
                .monitor_stack
                .insert(snapshot.target_monitor, stack.clone());
        }
        self.last_stacking.remove(snapshot.target_monitor);
        if let Err(error) = self.restack(backend, Some(snapshot.target_monitor)) {
            log::warn!(
                "could not restore target stacking after failed reveal for {win:?}: {error}"
            );
        }
        if let Some(selected_monitor) = snapshot.selected_monitor
            && selected_monitor != snapshot.target_monitor
        {
            self.last_stacking.remove(selected_monitor);
            if let Err(error) = self.restack(backend, Some(selected_monitor)) {
                log::warn!(
                    "could not restore source stacking after failed reveal for {win:?}: {error}"
                );
            }
        }
        if let Err(error) = self.update_ewmh_desktop(backend) {
            log::warn!("could not restore EWMH desktop after failed reveal for {win:?}: {error}");
        }
        self.refresh_compositor_monitors(backend);
        let target_num = self
            .state
            .monitors
            .get(snapshot.target_monitor)
            .map(|monitor| monitor.num);
        let source_num = snapshot
            .selected_monitor
            .and_then(|monitor| self.state.monitors.get(monitor))
            .map(|monitor| monitor.num);
        self.mark_bar_update_needed_if_visible(target_num);
        self.mark_bar_update_needed_if_visible(source_num);
    }

    /// Bring a window to the front of the session and focus it: its monitor,
    /// then its tag, then un-minimised, then focused and restacked.
    ///
    /// `focus()` on its own cannot do this. When the requested client is not
    /// visible it silently redirects to whichever one is, so "focus that
    /// window" quietly focused a *different* window whenever the target sat
    /// on a hidden tag or another monitor. Every caller that means "show me
    /// that window" goes through here, so the keybinding, the launcher and
    /// the IPC command cannot drift apart.
    ///
    /// Returns false when the window is gone — a launcher row can outlive the
    /// window it names, and that is a no-op rather than an error.
    pub(crate) fn reveal_and_focus(
        &mut self,
        backend: &mut dyn Backend,
        win: WindowId,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let Some(client_key) = self.wintoclient(win) else {
            log::debug!("[reveal_and_focus] window {win:?} is gone");
            return Ok(false);
        };
        self.reveal_client(backend, client_key, None)
    }

    /// Workspace search names an exact tag even when a client belongs to
    /// several. Navigate inside the restore transaction so failure restores
    /// the original view and focus. Ordinary activation infers the tag.
    pub(super) fn reveal_client(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
        workspace: Option<u32>,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let Some(client) = self.state.clients.get(client_key) else {
            return Ok(false);
        };
        let win = client.win;
        if let Some(mask) = workspace
            && (!mask.is_power_of_two()
                || client.state.tags & mask & CONFIG.load().tagmask() == 0
                || client.state.is_sticky
                || client.state.is_swallowed
                || self.wintoclient(win) != Some(client_key))
        {
            return Ok(false);
        }
        self.trace_terminal_focus("reveal-begin", Some(win), 0);
        // Reject shell activation before restoring it or navigating tags:
        // focus() would fall back to an application after those side effects.
        if !self.is_application_focus_eligible(client_key) {
            return Err(format!("window {win:?} is a shell surface and cannot be focused").into());
        }

        // A parked scratchpad deliberately has no tag, so the generic
        // visibility path cannot infer where to reveal it and `focus()` would
        // silently fall back to another client. A minimized scratchpad has the
        // same problem when the selected monitor changed while it was in the
        // Dock. Give both a concrete placement first, while a minimized client
        // is still hidden, so the shared restore transition remains the only
        // path that exposes it.
        // A workspace match already has a placement. Do not pull a minimized
        // scratchpad from that workspace onto the currently selected output.
        if workspace.is_none() {
            self.prepare_scratchpad_reveal_placement(backend, client_key)?;
        }

        // A client behind a monitor-lock shade cannot be revealed: the
        // selection never moves onto a locked monitor, so the monitor switch
        // below would be refused while `view` still applied this client's tag
        // to the *selected* (unlocked) monitor, and a minimized client would
        // be restored behind the shade and leave the Dock. Refuse before any
        // of that navigation starts. This runs after the scratchpad placement
        // on purpose: a parked or minimized scratchpad has just been moved to
        // the selected monitor and stays revealable.
        if self.client_is_on_locked_monitor(client_key) {
            return Err(format!("window {win:?} is on a locked monitor").into());
        }

        // Refuse an invalid placement before calling `focus()`, whose normal
        // contract is to substitute another visible client. Scratchpads above
        // have just been assigned a concrete monitor/tag; any remaining
        // monitor-less or tag-less client cannot be revealed by this path.
        let has_revealable_placement = self
            .state
            .clients
            .get(client_key)
            .and_then(|client| {
                self.state.monitors.get(client.mon?).map(|_| {
                    client.state.is_sticky || client.state.tags & CONFIG.load().tagmask() != 0
                })
            })
            .unwrap_or(false);
        if !has_revealable_placement {
            return Err(format!("window {win:?} has no visible monitor/tag placement").into());
        }

        // Keep the client hidden while selecting its monitor and tag. This
        // prevents an intermediate arrange from exposing it before the
        // reverse Genie owns the restore transition.
        let was_hidden = self
            .state
            .clients
            .get(client_key)
            .is_some_and(|client| client.state.is_hidden);

        // The monitor has to move before the tag does: `view` acts on the
        // selected monitor.
        let client_monitor = self
            .state
            .clients
            .get(client_key)
            .and_then(|client| client.mon);
        let reveal_navigation = if was_hidden {
            client_monitor.and_then(|monitor| self.capture_reveal_navigation(monitor))
        } else {
            None
        };
        if let Some(monitor_key) = client_monitor
            && Some(monitor_key) != self.state.sel_mon
        {
            self.switch_to_monitor(backend, monitor_key)?;
            // `switch_to_monitor` may decline without an error. `view` acts on
            // the selected monitor, so continuing would switch the tag of a
            // monitor this client is not on.
            if self.state.sel_mon != Some(monitor_key) {
                return Err(
                    format!("window {win:?}: the selection could not move to its monitor").into(),
                );
            }
        }

        if let Some(target) = workspace.or_else(|| self.tags_to_reveal(client_key)) {
            self.view(backend, &WMArgEnum::UInt(target))?;
        }

        if was_hidden {
            // The shared transition writes ICCCM/EWMH state, arranges the now
            // visible client, starts the reverse Genie, then focuses it.
            if let Err(error) = self.set_client_minimized(backend, client_key, false) {
                if let Some(snapshot) = &reveal_navigation {
                    self.rollback_failed_reveal_navigation(backend, snapshot, win);
                }
                return Err(error);
            }
        } else {
            self.focus(backend, Some(client_key))?;
            if let Some(mon_key) = self.state.sel_mon {
                self.restack(backend, Some(mon_key))?;
            }
        }

        // `focus()` intentionally substitutes a visible fallback for an
        // invalid target. Activation/reveal must never report success after
        // doing that, otherwise callers close their launcher or acknowledge a
        // taskbar action even though a different window received focus.
        if !self.is_client_visible_by_key(client_key)
            || self.get_selected_client_key() != Some(client_key)
        {
            return Err(format!("window {win:?} could not be made visible and focused").into());
        }
        // Monitor/tag selection, arrange and deiconification can enqueue
        // EnterNotify events for a peer that was under the stationary pointer
        // before this explicit activation completed. Those events are stale:
        // letting focus-follows-mouse consume them immediately can undo a
        // successful taskbar/launcher/IPC focus request. A later real pointer
        // event is accepted once the same short guard used by keyboard focus
        // operations expires.
        self.guard_explicit_focus();
        self.trace_terminal_focus("reveal-focused", Some(win), 0);
        Ok(true)
    }

    /// Geometry or stacking changes can generate enters for windows that
    /// were only briefly underneath the pointer. Keep explicit focus stable.
    pub(super) fn guard_explicit_focus(&mut self) {
        let deadline = Instant::now() + EXPLICIT_FOCUS_MOUSE_SUPPRESSION;
        self.suppress_mouse_focus_until = Some(
            self.suppress_mouse_focus_until
                .map_or(deadline, |current| current.max(deadline)),
        );
    }

    /// Moving windows under a stationary pointer can enqueue stale enters.
    /// After the focus guard, recheck the destination on real motion even
    /// if the pointer never crosses another window boundary.
    pub(super) fn guard_monitor_transfer_focus(&mut self, destination: MonitorKey) {
        self.guard_explicit_focus();
        if self.state.motion_mon == Some(destination) {
            self.state.motion_mon = None;
        }
    }

    /// The screen a parked or minimized scratchpad will open on, independent
    /// of its current Dock or saved placement.
    pub(crate) fn scratchpad_reveal_monitor(
        &self,
        source: Option<MonitorKey>,
    ) -> Option<MonitorKey> {
        self.state
            .sel_mon
            .filter(|&monitor| self.state.monitors.contains_key(monitor))
            .or_else(|| source.filter(|&monitor| self.state.monitors.contains_key(monitor)))
    }

    /// Put a parked or minimized scratchpad on the selected monitor/tag before
    /// it is revealed. Returns whether a scratchpad placement was applied.
    ///
    /// Hidden geometry is staged in the dedicated restore slot plus the
    /// floating rectangle while the real surface remains off-screen.
    /// `set_client_minimized(false)` will then arrange it at that target before
    /// starting the compositor restore; configuring it here would briefly
    /// expose an input-active window before the reverse Genie owns the
    /// transition.
    fn prepare_scratchpad_reveal_placement(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        if !self.scratchpads.values().any(|&key| key == client_key) {
            return Ok(false);
        }

        let Some((source_monitor, is_hidden, parked, dock_eligible)) =
            self.state.clients.get(client_key).map(|client| {
                (
                    client.mon,
                    client.state.is_hidden,
                    client.state.tags & CONFIG.load().tagmask() == 0,
                    StatusBarBuilder::is_minimized_dock_eligible(client),
                )
            })
        else {
            return Ok(false);
        };
        if !is_hidden && !parked {
            return Ok(false);
        }
        // Revealing a scratchpad returns it to its centered floating mode.
        // Finish fullscreen through its transaction while the client remains
        // parked, before placement can overwrite fullscreen's return slot.
        if self
            .state
            .clients
            .get(client_key)
            .is_some_and(|client| client.state.is_fullscreen)
        {
            self.setfullscreen(backend, client_key, false)?;
        }
        // A scratchpad reveals at its own centered placement, not maximized:
        // drop maximize through its transaction first so the published atoms
        // and the restore slot agree with the geometry staged below. The
        // client is still hidden or parked, so the unmaximize only re-stages
        // its off-screen rectangle and never configures it on-screen.
        if self
            .state
            .clients
            .get(client_key)
            .is_some_and(|client| client.state.maximized_axes().any())
        {
            self.set_client_maximized(
                backend,
                client_key,
                MaximizeAxes::NONE,
                MaximizeOrigin::User,
            )?;
        }

        let target_monitor = self
            .scratchpad_reveal_monitor(source_monitor)
            .ok_or("scratchpad has no monitor available for reveal")?;
        if source_monitor.is_some() && source_monitor != Some(target_monitor) {
            // This is only the placement phase of a reveal transaction. Do
            // the ownership transfer without `sendmon`, because `sendmon`
            // focuses a fallback and arranges immediately; both would be
            // externally visible before the shared restore focuses the
            // scratchpad. Hidden Dock state still has to migrate before the
            // client monitor changes so stale source-bar messages cannot own
            // its preview or Genie target.
            let source_monitor = source_monitor.expect("checked above");
            let win = self.state.clients[client_key].win;
            let source_monitor_num = self
                .state
                .monitors
                .get(source_monitor)
                .map(|monitor| monitor.num);
            let target_monitor_num = self
                .state
                .monitors
                .get(target_monitor)
                .map(|monitor| monitor.num);
            let target_dock_shelf = target_monitor_num
                .and_then(|monitor_num| self.minimized_dock_shelves.get(&monitor_num))
                .copied();

            if is_hidden {
                if let Some(source_monitor_num) = source_monitor_num {
                    self.clear_minimized_preview_for(backend, source_monitor_num, Some(win));
                }
                backend.compositor_set_window_dock_geometry(win, None);
            }

            self.detach(client_key);
            self.detachstack(client_key);
            if let Some(monitor) = self.state.monitors.get_mut(source_monitor) {
                monitor.clear_selection_of(client_key);
            }
            if let Some(client) = self.state.clients.get_mut(client_key) {
                client.mon = Some(target_monitor);
            }
            self.attach_back(client_key);
            self.attachstack(client_key);

            if is_hidden {
                if dock_eligible && let Some(target) = target_dock_shelf {
                    backend.compositor_set_window_dock_geometry(win, Some(target));
                }
                self.mark_bar_update_needed_if_visible(source_monitor_num);
                self.mark_bar_update_needed_if_visible(target_monitor_num);
            }
        } else if source_monitor.is_none() {
            if let Some(client) = self.state.clients.get_mut(client_key) {
                client.mon = Some(target_monitor);
            }
            self.attach_to_monitor(client_key, target_monitor);
        }

        let target_tags = self
            .state
            .monitors
            .get(target_monitor)
            .map(|monitor| monitor.get_active_tags())
            .unwrap_or(1);
        if let Some(client) = self.state.clients.get_mut(client_key) {
            client.mon = Some(target_monitor);
            client.state.tags = target_tags;
            client.state.is_floating = true;
        }
        self.reorder_client_in_monitor_groups(client_key);
        self.setclienttagprop(backend, client_key)?;

        if let Some(area) = self.monitor_work_area(target_monitor) {
            let rect = self.scratchpad_reveal_rect(client_key, area);
            let (x, y, width, height) = (rect.x, rect.y, rect.w, rect.h);

            if is_hidden {
                let desktop_left = self.desktop_left_edge();
                if let Some(client) = self.state.clients.get_mut(client_key) {
                    // Keep x at a hidden coordinate sized for the new target.
                    // show_client() atomically restores the complete staged
                    // rectangle without touching layout/fullscreen `old_*`.
                    let hidden_width =
                        width.saturating_add(client.geometry.border_w.saturating_mul(2));
                    let hidden_x = hidden_x_left_of_desktop(desktop_left, hidden_width);
                    client.geometry.x = hidden_x;
                    client.geometry.hidden_x = Some(hidden_x);
                    client.geometry.hidden_restore_rect = Some(Rect::new(x, y, width, height));
                    client.geometry.y = y;
                    client.geometry.w = width;
                    client.geometry.h = height;
                    client.geometry.floating_x = x;
                    client.geometry.floating_y = y;
                    client.geometry.floating_w = width;
                    client.geometry.floating_h = height;
                }
            } else {
                if let Some(client) = self.state.clients.get_mut(client_key) {
                    // Fullscreen exit staged the old visible rectangle while
                    // parked. Placement now replaces it; show_client must not
                    // restore that stale rectangle over the centered target.
                    client.geometry.hidden_x = None;
                    client.geometry.hidden_restore_rect = None;
                }
                let suppress = self.suppress_layout_animation;
                self.suppress_layout_animation = true;
                self.resize_client(backend, client_key, x, y, width, height, false);
                self.suppress_layout_animation = suppress;
                if let Some(client) = self.state.clients.get_mut(client_key) {
                    client.geometry.floating_x = client.geometry.x;
                    client.geometry.floating_y = client.geometry.y;
                    client.geometry.floating_w = client.geometry.w;
                    client.geometry.floating_h = client.geometry.h;
                }
                self.arrange(backend, Some(target_monitor));
            }
        } else if !is_hidden {
            self.arrange(backend, Some(target_monitor));
        }

        Ok(true)
    }

    /// The tag mask to switch to so `client_key` becomes visible, or `None`
    /// when it already is. A sticky window is on every tag and never needs
    /// one.
    fn tags_to_reveal(&self, client_key: ClientKey) -> Option<u32> {
        let client = self.state.clients.get(client_key)?;
        if client.state.is_sticky {
            return None;
        }
        let monitor = self.state.monitors.get(client.mon?)?;
        if client.state.tags & monitor.get_active_tags() != 0 {
            return None;
        }
        let wanted = client.state.tags & CONFIG.load().tagmask();
        (wanted != 0).then_some(wanted)
    }

    /// Focus the tab cell `tab_index` on the monitor whose number is
    /// `group_id`. Pointer clicks go through [`Jwm::click_window_tab`]; this
    /// is the IPC/keybinding twin.
    ///
    /// `group_id` is the monitor `num` that `get_monitors`, `sendmon` and the
    /// monitor/focus events use, not a position in `monitor_order`: a
    /// replugged Wayland output takes the lowest free number but is appended
    /// to the order, so the two diverge after a hotplug.
    pub fn focus_tab(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let args = match arg {
            WMArgEnum::StringVec(v) if v.len() >= 2 => v,
            _ => return Err("focus_tab requires group_id and tab_index".into()),
        };

        let group_id: i32 = args[0].parse()?;
        let tab_index: usize = args[1].parse()?;
        info!("[focus_tab] group_id={}, tab_index={}", group_id, tab_index);

        let mon_key = self
            .get_monitor_by_id(group_id)
            .ok_or_else(|| format!("tab group {group_id}/{tab_index} not found"))?;
        let group = self.tab_group_clients(mon_key);
        let Some(&client_key) = group.get(tab_index) else {
            return Err(format!("tab group {group_id}/{tab_index} not found").into());
        };
        if self.get_selected_client_key() == Some(client_key) {
            return Ok(());
        }
        self.focus(backend, Some(client_key))?;
        if let Some(mon_key) = self.state.sel_mon {
            self.last_stacking.remove(mon_key);
        }
        let _ = self.restack(backend, self.state.sel_mon);
        // focus() only emits focus flips; selected_id in occupancy needs bar.
        if let Some(mk) = self.state.sel_mon {
            self.broadcast_monitor_bar_ipc(backend, mk);
        }
        Ok(())
    }

    /// IPC: refocus — unfocus 当前窗口再 focus 回来（用于刷新焦点状态）
    pub fn refocus(
        &mut self,
        backend: &mut dyn Backend,
        _arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        info!("[refocus]");
        let sel_client_key = match self.get_selected_client_key() {
            Some(k) => k,
            None => return Ok(()),
        };
        // 1. unfocus → root
        self.unfocus_client(backend, sel_client_key, true)?;
        self.set_root_focus(backend)?;
        self.update_monitor_selection_by_key(None);
        // 2. focus 回来
        self.focus(backend, Some(sel_client_key))?;
        if let Some(mon_key) = self.state.sel_mon {
            self.restack(backend, Some(mon_key))?;
        }
        Ok(())
    }

    /// 检查鼠标焦点是否被临时阻止
    ///
    /// 在键盘操作后的短时间内阻止鼠标焦点切换，避免意外跳焦点
    pub(crate) fn mouse_focus_blocked(&mut self) -> bool {
        if let Some(deadline) = self.suppress_mouse_focus_until {
            if std::time::Instant::now() < deadline {
                return true;
            }
            self.suppress_mouse_focus_until = None;
        }
        false
    }

    /// 判断是否应该切换焦点到指定窗口
    ///
    /// 返回 true 表示需要切换焦点
    pub(crate) fn should_focus_client(
        &self,
        client_key_opt: Option<ClientKey>,
        is_on_selected_monitor: bool,
    ) -> bool {
        if !is_on_selected_monitor {
            return true;
        }

        if client_key_opt.is_none() {
            return true;
        }

        let current_selected = self.get_selected_client_key();
        current_selected != client_key_opt
    }

    /// 核心焦点管理函数：设置焦点到指定窗口
    ///
    /// - 如果 client_key_opt 为 None，焦点设置到 root window
    /// - 如果指定窗口不可见，自动查找可见窗口
    /// - 广播焦点变化的 IPC 事件
    pub(crate) fn focus(
        &mut self,
        backend: &mut dyn Backend,
        mut client_key_opt: Option<ClientKey>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // A marker, not a diagnostic: every pointer crossing, every tag
        // switch and every arrange lands here, and the release default filter
        // is `info`. Keep it out of the session log.
        debug!("[focus]");

        // A client on a locked monitor is behind an opaque shade: focusing it
        // would send keystrokes to a window nobody can see. Every caller that
        // can name one — an activation request, a window mapping there, a
        // click that raced the shade — is answered with the best visible
        // client on an unlocked monitor instead, which is what the `None`
        // path below already finds.
        if client_key_opt.is_some_and(|key| self.client_is_on_locked_monitor(key)) {
            client_key_opt = None;
        }

        let previous_focus = self.get_selected_client_key();

        let is_visible = match client_key_opt {
            Some(client_key) => {
                self.is_application_focus_eligible(client_key)
                    && self.is_client_visible_by_key(client_key)
            }
            None => false,
        };

        if !is_visible {
            client_key_opt = self.find_visible_client();
        }

        self.handle_focus_change_by_key(backend, &client_key_opt)?;

        if let Some(client_key) = client_key_opt {
            self.set_client_focus_by_key(backend, client_key)?;
            self.remember_scrolling_focus_for_client(client_key);
        } else {
            self.set_root_focus(backend)?;
            self.update_monitor_selection_by_key(None);
        }

        self.mark_bar_update_needed_if_visible(None);
        // Focus is the latency-critical part of tab switching. Deferring this
        // snapshot to the backend's periodic update source makes the bar
        // compete with a busy X11/compositor event queue and can leave the old
        // title/fill state visible for several frames. Publish while the new
        // monitor selection is already authoritative; the regular update pass
        // remains the retry path when a bar is not ready yet.
        self.flush_pending_bar_updates();

        // Build the focus payload only when a registered observer can receive it.
        if self.has_ipc_subscribers("window/focus")
            && let Some(ck) = client_key_opt
        {
            let event_data = self
                .state
                .clients
                .get(ck)
                .map(|c| (c.win.raw(), c.name.clone()));
            if let Some((id, name)) = event_data {
                self.broadcast_ipc_event(
                    "window/focus",
                    serde_json::json!({
                        "id": id, "name": name,
                    }),
                );
            }
        }
        // WindowInfo.is_focused flipped for the previous and/or new client.
        // Re-focusing the same window is a no-op for this payload (window/focus
        // still fires for callers that only watch that topic).
        if previous_focus != client_key_opt {
            // Re-rank once with both sides of the focus change, including
            // when a retag moves the old selection out of the active view.
            self.refresh_launcher_locations();
            if let Some(prev) = previous_focus {
                self.broadcast_window_state_ipc(backend, prev);
            }
            if let Some(ck) = client_key_opt {
                self.broadcast_window_state_ipc(backend, ck);
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod scratchpad_reveal_tests {
    use super::*;
    use crate::backend::api::{
        BackendDiagnostics, Capabilities, ColorAllocator, CompositorAnnotation,
        CompositorBenchmark, CompositorControl, CompositorMedia, CompositorWindowEffects,
        CompositorWorkspaceEffects, CursorProvider, DisplayControl, InputOps, KeyOps, OutputInfo,
        OutputOps, PropertyOps, RenderScheduler, WindowOps,
    };
    use crate::backend::common_define::OutputId;
    use crate::backend::error::BackendError;
    use crate::backend::wayland_dummy_ops::{
        DummyColorAllocator, DummyCursorProvider, DummyInputOps, DummyKeyOps, DummyOutputOps,
        DummyWindowOps,
    };
    use crate::core::animation::{AnimationKind, AnimationManager};
    use crate::core::models::WMClient;
    use crate::core::state::WMState;
    use crate::jwm::features::FeatureStates;
    use crate::jwm::types::{SecondaryBarInstance, WMArgEnum};
    use slotmap::SecondaryMap;
    use std::any::Any;
    use std::collections::{HashMap, HashSet};
    use std::process::Command;
    use std::sync::atomic::AtomicBool;
    use std::time::{SystemTime, UNIX_EPOCH};
    use xbar_core::shared_structures::{SharedMessage, SharedRingBufferOptions};

    #[derive(Default)]
    struct ScratchpadPropertyOps {
        fullscreen: std::cell::RefCell<Vec<(WindowId, bool)>>,
        fail_fullscreen: std::cell::Cell<bool>,
    }

    impl PropertyOps for ScratchpadPropertyOps {
        fn get_title(&self, _win: WindowId) -> String {
            "Wayland Window".to_string()
        }
        fn get_class(&self, _win: WindowId) -> (String, String) {
            ("app".into(), "App".into())
        }
        fn get_window_types(&self, _win: WindowId) -> Vec<crate::backend::api::WindowType> {
            vec![crate::backend::api::WindowType::Normal]
        }
        fn is_fullscreen(&self, _win: WindowId) -> bool {
            false
        }
        fn set_fullscreen_state(&self, win: WindowId, on: bool) -> Result<(), BackendError> {
            if self.fail_fullscreen.replace(false) {
                return Err(BackendError::Message("injected fullscreen failure".into()));
            }
            self.fullscreen.borrow_mut().push((win, on));
            Ok(())
        }
        fn transient_for(&self, _win: WindowId) -> Option<WindowId> {
            None
        }
        fn get_wm_hints(&self, _win: WindowId) -> Option<crate::backend::api::WmHints> {
            None
        }
        fn set_urgent_hint(&self, _win: WindowId, _urgent: bool) -> Result<(), BackendError> {
            Ok(())
        }
        fn fetch_normal_hints(
            &self,
            _win: WindowId,
        ) -> Result<Option<crate::backend::api::NormalHints>, BackendError> {
            Ok(None)
        }
        fn set_window_strut_top(
            &self,
            _win: WindowId,
            _top: u32,
            _sx: u32,
            _ex: u32,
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
    }

    type CapturedScene = Vec<(u64, i32, i32, u32, u32)>;

    struct ScratchpadBackend {
        window_ops: DummyWindowOps,
        input_ops: DummyInputOps,
        property_ops: ScratchpadPropertyOps,
        output_ops: DummyOutputOps,
        key_ops: DummyKeyOps,
        cursor_provider: DummyCursorProvider,
        color_allocator: DummyColorAllocator,
        focused: Vec<Option<WindowId>>,
        minimized: Vec<(WindowId, bool)>,
        dock_targets: Vec<(WindowId, Option<crate::backend::api::CompositorRect>)>,
        fail_focus_for: Option<WindowId>,
        rendered_scenes: Vec<CapturedScene>,
        focus_at_render: Vec<Option<WindowId>>,
        composited: bool,
        nested_visual_supported: bool,
        nested_present_focus: Vec<Option<WindowId>>,
        terminal_visual: Option<(WindowId, crate::backend::api::Geometry)>,
    }

    impl ScratchpadBackend {
        fn new() -> Self {
            Self {
                window_ops: DummyWindowOps,
                input_ops: DummyInputOps,
                property_ops: ScratchpadPropertyOps::default(),
                output_ops: DummyOutputOps,
                key_ops: DummyKeyOps,
                cursor_provider: DummyCursorProvider,
                color_allocator: DummyColorAllocator,
                focused: Vec::new(),
                minimized: Vec::new(),
                dock_targets: Vec::new(),
                fail_focus_for: None,
                rendered_scenes: Vec::new(),
                focus_at_render: Vec::new(),
                composited: true,
                nested_visual_supported: false,
                nested_present_focus: Vec::new(),
                terminal_visual: None,
            }
        }
    }

    impl CompositorBenchmark for ScratchpadBackend {}
    impl BackendDiagnostics for ScratchpadBackend {}
    impl CompositorControl for ScratchpadBackend {}
    impl CompositorMedia for ScratchpadBackend {}
    impl CompositorWorkspaceEffects for ScratchpadBackend {}
    impl CompositorWindowEffects for ScratchpadBackend {
        fn compositor_set_window_minimized(&mut self, window: WindowId, minimized: bool) {
            self.minimized.push((window, minimized));
        }

        fn compositor_set_window_dock_geometry(
            &mut self,
            window: WindowId,
            target: Option<crate::backend::api::CompositorRect>,
        ) {
            self.dock_targets.push((window, target));
        }
    }
    impl CompositorAnnotation for ScratchpadBackend {}
    impl DisplayControl for ScratchpadBackend {}
    impl RenderScheduler for ScratchpadBackend {
        fn has_compositor(&self) -> bool {
            self.composited
        }
    }

    impl Backend for ScratchpadBackend {
        fn set_terminal_exit_visual(
            &mut self,
            visual: Option<(WindowId, crate::backend::api::Geometry)>,
        ) -> bool {
            if !self.nested_visual_supported {
                return false;
            }
            self.terminal_visual = visual;
            true
        }

        fn present_terminal_exit_visual(&mut self) -> Result<(), BackendError> {
            assert!(self.nested_visual_supported);
            assert!(self.terminal_visual.is_some());
            self.nested_present_focus
                .push(self.focused.last().copied().flatten());
            Ok(())
        }

        fn compositor_render_frame(
            &mut self,
            scene: &[(u64, i32, i32, u32, u32)],
            _focused_window: Option<u64>,
        ) -> Result<bool, BackendError> {
            self.rendered_scenes.push(scene.to_vec());
            self.focus_at_render
                .push(self.focused.last().copied().flatten());
            Ok(true)
        }

        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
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

        fn on_focused_client_changed(
            &mut self,
            window: Option<WindowId>,
        ) -> Result<(), BackendError> {
            if window.is_some() && window == self.fail_focus_for {
                self.fail_focus_for = None;
                return Err(BackendError::Message("injected focus failure".into()));
            }
            self.focused.push(window);
            Ok(())
        }

        fn run(
            &mut self,
            _handler: &mut dyn crate::backend::api::EventHandler,
        ) -> Result<(), BackendError> {
            Ok(())
        }
    }

    // Tests built on this helper observe the global `CONFIG`, which unit-test
    // builds pin to `Config::default()` (see the `CONFIG` static in
    // src/config.rs): the developer's own ~/.config/jwm file must not change
    // test behavior. Do not read the host config here; if a test needs a
    // non-default value, set it up explicitly in the test itself.
    //
    // Wave 171 pin: empty_jwm fixtures stay XDG-isolated via that static
    // `#[cfg(test)] Config::default()` gate — never require
    // `XDG_CONFIG_HOME=/tmp/...` for lib tests that use this helper.
    fn empty_jwm() -> Jwm {
        Jwm {
            state: WMState::new(),
            runtime_backend: "test".into(),
            started_at: std::time::Instant::now(),
            eva: crate::jwm::eva::EvaRuntime::default(),
            s_w: 2400,
            s_h: 900,
            running: AtomicBool::new(true),
            is_restarting: AtomicBool::new(false),
            restart_state: crate::jwm::restart_state::PendingRestartState::default(),
            remote_resize_grants: Default::default(),
            snap_restore_guards: Default::default(),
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

    fn output(id: u64, x: i32) -> OutputInfo {
        OutputInfo {
            id: OutputId(id),
            name: format!("test-{id}"),
            x,
            y: 0,
            width: 1200,
            height: 900,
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

    #[test]
    fn focus_publishes_the_new_client_to_a_ready_bar_immediately() {
        let mut jwm = empty_jwm();
        jwm.add_monitor(output(1, 0));
        let monitor_key = jwm.state.monitor_order[0];
        let monitor_id = jwm.state.monitors[monitor_key].num;

        let mut first = WMClient::new(WindowId::from_raw(0x801));
        first.mon = Some(monitor_key);
        first.state.tags = 1;
        first.name = "first".into();
        let first_key = jwm.insert_client(first);
        jwm.attach_to_monitor(first_key, monitor_key);

        let mut second = WMClient::new(WindowId::from_raw(0x802));
        second.mon = Some(monitor_key);
        second.state.tags = 1;
        second.name = "second".into();
        let second_key = jwm.insert_client(second);
        jwm.attach_to_monitor(second_key, monitor_key);
        jwm.state.monitors[monitor_key].set_selected_client_for_current_tag(Some(first_key));

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = format!("/tmp/jwm-focus-bar-{}-{nonce}", std::process::id());
        let producer = SharedRingBufferOptions::new()
            .create(&path)
            .expect("create test status-bar ring");
        let consumer = SharedRingBufferOptions::new()
            .open(&path)
            .expect("open test status-bar ring");
        let mut child = Command::new("/bin/true")
            .spawn()
            .expect("spawn inert child");
        child.wait().expect("reap inert child");
        jwm.secondary_bars.insert(
            monitor_id,
            SecondaryBarInstance {
                monitor_id,
                launch_config: crate::jwm::types::BarLaunchConfig::for_monitor(
                    &crate::config::CONFIG.load(),
                    monitor_id,
                ),
                last_strut: None,
                tag_targets: Default::default(),
                shmem: std::sync::Arc::new(producer),
                command_notifier: None,
                pid: child.id(),
                child,
                client_key: None,
                window: None,
                has_focus: false,
                last_spawn: Instant::now(),
                next_health_check: Instant::now() + std::time::Duration::from_secs(1),
            },
        );

        jwm.focus(&mut ScratchpadBackend::new(), Some(second_key))
            .expect("focus second tab");

        let published = consumer
            .try_read_latest_message()
            .expect("read status-bar ring")
            .expect("focus must publish without a periodic update");
        assert_eq!(published.monitor_info.client_name_lossy(), "second");
        assert!(jwm.pending_bar_updates.is_empty());
    }

    fn jwm_with_two_tiled_windows() -> (Jwm, ClientKey, ClientKey) {
        let mut jwm = empty_jwm();
        jwm.add_monitor(output(1, 0));
        let monitor_key = jwm.state.monitor_order[0];
        if let Some(monitor) = jwm.state.monitors.get_mut(monitor_key) {
            monitor.geometry.m_w = 1920;
            monitor.geometry.m_h = 1080;
            monitor.geometry.w_w = 1920;
            monitor.geometry.w_h = 1080;
        }
        jwm.state.sel_mon = Some(monitor_key);

        let mut keys = Vec::new();
        for raw in [0x901, 0x902] {
            let mut client = WMClient::new(WindowId::from_raw(raw));
            client.mon = Some(monitor_key);
            client.state.tags = 1;
            client.geometry.w = 800;
            client.geometry.h = 600;
            let client_key = jwm.insert_client(client);
            jwm.attach_to_monitor(client_key, monitor_key);
            keys.push(client_key);
        }
        jwm.state.monitors[monitor_key].set_selected_client_for_current_tag(Some(keys[0]));
        (jwm, keys[0], keys[1])
    }

    fn add_shell_focus_candidates(jwm: &mut Jwm) -> [ClientKey; 2] {
        let monitor = jwm.state.sel_mon.unwrap();
        [true, false].map(|dock| {
            let mut client = WMClient::new(WindowId::from_raw(if dock { 0x903 } else { 0x904 }));
            client.mon = Some(monitor);
            client.state.tags = 1;
            client.state.is_floating = true;
            client.state.is_dock = dock;
            client.state.is_desktop = !dock;
            client.state.never_focus = true;
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, monitor);
            key
        })
    }

    #[test]
    fn rejected_focus_preserves_selection_and_mru_order() {
        let (mut jwm, first, second) = jwm_with_two_tiled_windows();
        let monitor = jwm.state.sel_mon.unwrap();
        let mut backend = ScratchpadBackend::new();
        jwm.focus(&mut backend, Some(first)).unwrap();
        for target in [second, first] {
            backend.fail_focus_for = Some(jwm.state.clients[target].win);
            assert!(jwm.focus(&mut backend, Some(target)).is_err());
            assert_eq!(backend.fail_focus_for, None);
            assert_eq!(jwm.get_monitor_stack(monitor), [first, second]);
            assert_eq!(jwm.get_selected_client_key(), Some(first));
            assert_eq!(
                jwm.state.monitors[monitor].get_selected_client_for_current_tag(),
                Some(first)
            );
            jwm.focus(&mut backend, None).unwrap();
            assert_eq!(
                backend.focused.last(),
                Some(&Some(jwm.state.clients[first].win))
            );
        }
    }

    #[test]
    fn focus_promotes_only_the_requested_window_even_if_missing_from_history() {
        let (mut jwm, first, second) = jwm_with_two_tiled_windows();
        let monitor = jwm.state.sel_mon.unwrap();
        let [dock, desktop] = add_shell_focus_candidates(&mut jwm);
        let mut backend = ScratchpadBackend::new();
        for _ in 0..2 {
            jwm.focus(&mut backend, Some(second)).unwrap();
            assert_eq!(
                jwm.get_monitor_stack(monitor),
                [second, desktop, dock, first]
            );
        }
        jwm.detachstack(second);
        assert_eq!(jwm.get_selected_client_key(), Some(first));
        jwm.focus(&mut backend, Some(second)).unwrap();
        assert_eq!(
            jwm.get_monitor_stack(monitor),
            [second, desktop, dock, first]
        );
    }

    #[test]
    fn directional_focus_uses_live_geometry_and_never_reveals_hidden_windows() {
        let (mut jwm, first, second) = jwm_with_two_tiled_windows();
        let mut backend = ScratchpadBackend::new();
        let monitor = jwm.state.sel_mon.unwrap();
        let shells = add_shell_focus_candidates(&mut jwm);
        for key in shells {
            let g = &mut jwm.state.clients[key].geometry;
            g.x = 805;
            g.w = 30;
            g.h = 200;
        }
        jwm.state.clients[second].geometry.x = 900;
        jwm.focus(&mut backend, Some(first)).unwrap();
        let right = WMArgEnum::StringVec(vec!["right".into()]);
        let original_stack = jwm.get_monitor_stack(monitor).to_vec();
        let before = backend.focused.len();
        for mode in 0..6 {
            jwm.state.clients[first].state.is_fullscreen = mode == 0;
            let candidate = &mut jwm.state.clients[second];
            candidate.state.tags = if mode == 1 { 2 } else { 1 };
            candidate.state.is_hidden = mode == 2;
            candidate.state.is_swallowed = mode == 3;
            candidate.mon = (mode != 4).then_some(monitor);
            candidate.geometry.x = if mode == 5 { 2000 } else { 900 };
            jwm.focus_direction(&mut backend, &right).unwrap();
            assert_eq!(jwm.get_selected_client_key(), Some(first));
            assert_eq!(jwm.get_monitor_stack(monitor), original_stack);
            assert_eq!(backend.focused.len(), before);
        }
        let candidate = &mut jwm.state.clients[second];
        candidate.geometry.x = 900;
        candidate.state.is_floating = true;
        candidate.state.is_sticky = true;
        candidate.state.tags = 2;
        let geometry = candidate.geometry.clone();
        backend.fail_focus_for = Some(candidate.win);
        assert!(jwm.focus_direction(&mut backend, &right).is_err());
        assert_eq!(jwm.get_selected_client_key(), Some(first));
        assert_eq!(jwm.get_monitor_stack(monitor), original_stack);
        jwm.focus_direction(&mut backend, &right).unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(second));
        assert_eq!(jwm.state.clients[second].geometry, geometry);
        assert_eq!(jwm.get_monitor_stack(monitor)[0], second);
        assert!(jwm.mouse_focus_blocked());
        let commits = backend.focused.len();
        jwm.focus_direction(&mut backend, &right).unwrap();
        assert_eq!(backend.focused.len(), commits, "right edge must not wrap");
    }

    #[test]
    fn directional_focus_stays_on_the_selected_output_and_respects_its_lock() {
        let (mut jwm, first, second) = jwm_with_two_tiled_windows();
        let mut backend = ScratchpadBackend::new();
        let mon = jwm.state.sel_mon.unwrap();
        jwm.add_monitor(output(2, 1920));
        let other = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(mon);
        jwm.state.clients[second].geometry.x = 900;
        jwm.state.clients[second].mon = Some(other);
        jwm.focus(&mut backend, Some(first)).unwrap();
        let right = WMArgEnum::StringVec(vec!["right".into()]);
        jwm.focus_direction(&mut backend, &right).unwrap();
        assert_eq!(jwm.state.sel_mon, Some(mon));
        assert_eq!(jwm.get_selected_client_key(), Some(first));
        jwm.state.clients[second].mon = Some(mon);
        assert!(
            jwm.features
                .monitor_lock
                .lock(jwm.state.monitors[mon].num, (0, 0, 1920, 1080))
        );
        jwm.focus_direction(&mut backend, &right).unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(first));
    }

    #[test]
    fn focusstack_skips_shell_surfaces_in_both_directions() {
        let (mut jwm, first, second) = jwm_with_two_tiled_windows();
        add_shell_focus_candidates(&mut jwm);
        let mut backend = ScratchpadBackend::new();
        jwm.focus(&mut backend, Some(first)).unwrap();
        for (direction, expected) in [(1, second), (1, first), (-1, second), (-1, first)] {
            jwm.focusstack(&mut backend, &WMArgEnum::Int(direction))
                .unwrap();
            assert_eq!(jwm.get_selected_client_key(), Some(expected));
        }
        assert!(backend.focused.iter().flatten().all(|win| {
            [jwm.state.clients[first].win, jwm.state.clients[second].win].contains(win)
        }));
    }

    #[test]
    fn explicit_shell_focus_falls_back_without_rejecting_globally_active_apps() {
        let (mut jwm, first, _) = jwm_with_two_tiled_windows();
        let shells = add_shell_focus_candidates(&mut jwm);
        let mut backend = ScratchpadBackend::new();
        // WM_HINTS Input=false alone does not disqualify an application:
        // globally active clients accept WM_TAKE_FOCUS.
        jwm.state.clients[first].state.never_focus = true;
        jwm.focus(&mut backend, Some(first)).unwrap();
        for shell in shells {
            jwm.focus(&mut backend, Some(shell)).unwrap();
            assert_eq!(jwm.get_selected_client_key(), Some(first));
            assert_eq!(
                backend.focused.last(),
                Some(&Some(jwm.state.clients[first].win))
            );
            let focus_calls = backend.focused.len();
            let selected_monitor = jwm.state.sel_mon;
            let shell_window = jwm.state.clients[shell].win;
            assert!(jwm.reveal_and_focus(&mut backend, shell_window).is_err());
            assert_eq!(jwm.state.sel_mon, selected_monitor);
            assert_eq!(jwm.get_selected_client_key(), Some(first));
            assert_eq!(backend.focused.len(), focus_calls);
        }
    }

    #[test]
    fn removing_the_last_application_focuses_root_instead_of_shell() {
        let (mut jwm, first, second) = jwm_with_two_tiled_windows();
        let shells = add_shell_focus_candidates(&mut jwm);
        let mut backend = ScratchpadBackend::new();
        jwm.unmanage_regular_client(&mut backend, first, true)
            .unwrap();
        jwm.unmanage_regular_client(&mut backend, second, true)
            .unwrap();
        assert_eq!(jwm.get_selected_client_key(), None);
        assert_eq!(backend.focused.last(), Some(&None));
        for shell in shells {
            assert!(jwm.is_client_visible_by_key(shell));
        }
    }

    #[test]
    fn minimizing_the_last_application_focuses_root_instead_of_shell() {
        let (mut jwm, first, second) = jwm_with_two_tiled_windows();
        let shells = add_shell_focus_candidates(&mut jwm);
        let mut backend = ScratchpadBackend::new();
        jwm.focus(&mut backend, Some(first)).unwrap();
        jwm.set_client_minimized(&mut backend, first, true).unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(second));
        jwm.set_client_minimized(&mut backend, second, true)
            .unwrap();
        assert_eq!(jwm.get_selected_client_key(), None);
        assert_eq!(backend.focused.last(), Some(&None));
        for shell in shells {
            assert!(jwm.is_client_visible_by_key(shell));
        }
    }

    #[test]
    fn focus_none_clears_selection_and_tolerates_repeated_or_stale_focus() {
        let (mut jwm, first, second) = jwm_with_two_tiled_windows();
        let monitor = jwm.state.sel_mon.unwrap();
        let mut backend = ScratchpadBackend::new();
        assert!(jwm.ipc_server.is_none());
        assert_eq!(jwm.get_selected_client_key(), Some(first));

        jwm.focus_none(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert_eq!(jwm.get_selected_client_key(), None);
        assert_eq!(
            jwm.state.monitors[monitor].get_selected_client_for_current_tag(),
            None
        );
        assert!(jwm.state.clients.contains_key(second));
        assert!(backend.focused.iter().all(Option::is_none));

        jwm.focus_none(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert_eq!(jwm.get_selected_client_key(), None);

        jwm.state.monitors[monitor].set_selected_client_for_current_tag(Some(first));
        jwm.state.clients.remove(first);
        jwm.focus_none(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert_eq!(jwm.get_selected_client_key(), None);
        assert!(jwm.state.clients.contains_key(second));
        assert!(backend.focused.iter().all(Option::is_none));
    }

    #[test]
    fn focus_none_publishes_previous_state_only_after_selection_and_bar_updates() {
        // This pins dispatch and ordering without constructing a socket server;
        // transport delivery is deliberately outside this source-level test.
        let body = include_str!("focus_manager.rs")
            .split_once("pub fn focus_none(")
            .unwrap()
            .1
            .split_once("pub fn focus_window(")
            .unwrap()
            .0;
        let capture = body
            .find("let previous_focus = self.get_selected_client_key()")
            .unwrap();
        let clear = body
            .find("self.update_monitor_selection_by_key(None)")
            .unwrap();
        let bar = body
            .find("self.broadcast_monitor_bar_ipc(backend, mk)")
            .unwrap();
        let guard = body
            .rfind("if let Some(client_key) = previous_focus")
            .unwrap();
        let state = body
            .find("self.broadcast_window_state_ipc(backend, client_key)")
            .unwrap();
        assert!(capture < clear && clear < bar && bar < guard && guard < state);
        assert_eq!(body.matches("self.broadcast_window_state_ipc(").count(), 1);
    }

    #[test]
    fn monitor_direction_follows_geometry_even_from_an_empty_workspace() {
        let (mut jwm, first, _) = jwm_with_two_tiled_windows();
        let mut backend = ScratchpadBackend::new();
        let origin = jwm.state.sel_mon.unwrap();
        // Enumeration order deliberately disagrees with placement.
        jwm.add_monitor(output(2, 3120));
        jwm.add_monitor(output(3, 1920));
        let mut above = output(4, 1920);
        above.y = -900;
        jwm.add_monitor(above);
        let far = jwm.state.monitor_order[1];
        let right = jwm.state.monitor_order[2];
        let upper = jwm.state.monitor_order[3];
        jwm.view_on_monitor(&mut backend, right, 4).unwrap();
        let go = |wm: &mut Jwm, backend: &mut ScratchpadBackend, name: &str| {
            wm.focus_monitor_direction(backend, &WMArgEnum::StringVec(vec![name.into()]))
                .unwrap();
        };
        for (name, expected) in [
            ("left", origin),
            ("right", right),
            ("up", upper),
            ("up", upper),
            ("down", right),
            ("left", origin),
        ] {
            go(&mut jwm, &mut backend, name);
            assert_eq!(jwm.state.sel_mon, Some(expected));
            assert_eq!(jwm.state.monitors[right].get_active_tags(), 4);
            assert_eq!(jwm.state.clients[first].mon, Some(origin));
        }
        let num = jwm.state.monitors[right].num;
        jwm.features.monitor_lock.lock(num, (1920, 0, 1200, 900));
        go(&mut jwm, &mut backend, "right");
        assert_eq!(jwm.state.sel_mon, Some(far));
        go(&mut jwm, &mut backend, "right");
        assert_eq!(jwm.state.sel_mon, Some(far));
    }

    #[test]
    fn send_monitor_direction_uses_the_target_view_and_leaves_focus_at_source() {
        let (mut jwm, first, other) = jwm_with_two_tiled_windows();
        let mut backend = ScratchpadBackend::new();
        let origin = jwm.state.sel_mon.unwrap();
        jwm.add_monitor(output(2, 1920));
        let right = jwm.state.monitor_order[1];
        jwm.view_on_monitor(&mut backend, right, 6).unwrap();
        let send = WMArgEnum::StringVec(vec!["right".into()]);
        for i in 0..4 {
            jwm.state.clients[first].state.is_sticky = i == 0;
            jwm.state.clients[first].state.is_hidden = i == 1;
            jwm.state.clients[first].state.tags = if i == 2 { 4 } else { 1 };
            jwm.features.screenshot.active = i == 3;
            jwm.send_monitor_direction(&mut backend, &send).unwrap();
            assert_eq!(jwm.state.clients[first].mon, Some(origin));
            assert_eq!(jwm.get_selected_client_key(), Some(first));
        }
        jwm.features.screenshot.active = false;
        jwm.send_monitor_direction(&mut backend, &send).unwrap();
        assert_eq!(jwm.state.sel_mon, Some(origin));
        assert_eq!(jwm.get_selected_client_key(), Some(other));
        assert_eq!(jwm.state.clients[first].mon, Some(right));
        assert_eq!(jwm.state.clients[first].state.tags, 6);
        assert_eq!(jwm.state.monitors[right].get_active_tags(), 6);
        assert_eq!(jwm.state.monitors[origin].get_active_tags(), 1);
        let num = jwm.state.monitors[right].num;
        jwm.features.monitor_lock.lock(num, (1920, 0, 1200, 900));
        jwm.send_monitor_direction(&mut backend, &send).unwrap();
        assert_eq!(jwm.state.clients[other].mon, Some(origin));
    }

    #[test]
    fn focusmon_tag_opens_numbered_tags_on_the_next_monitor() {
        let (mut jwm, client, _) = jwm_with_two_tiled_windows();
        let mut backend = ScratchpadBackend::new();
        let original = jwm.state.sel_mon.unwrap();

        jwm.focusmon_tag(&mut backend, &WMArgEnum::Int(2)).unwrap();
        assert_eq!(jwm.state.sel_mon, Some(original));
        assert_eq!(jwm.state.monitors[original].get_active_tags(), 1);

        jwm.add_monitor(output(2, 1920));
        let other = jwm.state.monitor_order[1];
        jwm.focusmon_tag(&mut backend, &WMArgEnum::Int(32)).unwrap();
        assert_eq!(jwm.state.sel_mon, Some(original));

        for tag_index in 0..9 {
            let (source, target) = if tag_index % 2 == 0 {
                (original, other)
            } else {
                (other, original)
            };
            let source_tags = jwm.state.monitors[source].get_active_tags();
            jwm.focusmon_tag(&mut backend, &WMArgEnum::Int(tag_index + 1))
                .unwrap();
            assert_eq!(jwm.state.sel_mon, Some(target));
            assert_eq!(jwm.state.monitors[target].get_active_tags(), 1 << tag_index);
            assert_eq!(jwm.state.monitors[source].get_active_tags(), source_tags);
        }
        assert_eq!(jwm.state.clients[client].mon, Some(original));
        assert_eq!(jwm.state.clients[client].state.tags, 1);

        let locked = &jwm.state.monitors[original];
        let g = &locked.geometry;
        jwm.features
            .monitor_lock
            .lock(locked.num, (g.m_x, g.m_y, g.m_w, g.m_h));
        jwm.focusmon_tag(&mut backend, &WMArgEnum::Int(1)).unwrap();
        assert_eq!(jwm.state.sel_mon, Some(other));
        assert_eq!(jwm.state.monitors[other].get_active_tags(), 1 << 8);
    }

    #[test]
    fn focusmon_tag_never_focuses_the_destination_monitors_previous_tag() {
        let (mut jwm, source_client, _) = jwm_with_two_tiled_windows();
        jwm.add_monitor(output(2, 1920));
        let destination = jwm.state.monitor_order[1];
        let mut backend = ScratchpadBackend::new();

        let mut add = |raw, tags| {
            let mut client = WMClient::new(WindowId::from_raw(raw));
            client.mon = Some(destination);
            client.state.tags = tags;
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, destination);
            key
        };
        let previous = add(0x961, 1);
        let wanted = add(0x962, 2);
        let monitor = &mut jwm.state.monitors[destination];
        monitor.set_selected_client_for_current_tag(Some(previous));
        monitor.view_tag(2, false);
        monitor.set_selected_client_for_current_tag(Some(wanted));
        monitor.view_tag(1, false);
        jwm.focus(&mut backend, Some(source_client)).unwrap();
        backend.focused.clear();

        jwm.focusmon_tag(&mut backend, &WMArgEnum::Int(2)).unwrap();

        assert_eq!(jwm.state.sel_mon, Some(destination));
        assert_eq!(jwm.get_selected_client_key(), Some(wanted));
        let focused_windows: Vec<_> = backend.focused.iter().copied().flatten().collect();
        assert_eq!(focused_windows, vec![WindowId::from_raw(0x962)]);
    }

    #[test]
    fn monitor_switch_keeps_remembered_target_focus_and_handles_empty_target() {
        let (mut jwm, first, _) = jwm_with_two_tiled_windows();
        let original_monitor = jwm.state.sel_mon.unwrap();
        jwm.add_monitor(output(2, 1920));
        let target_monitor = jwm.state.monitor_order[1];
        let mut client = WMClient::new(WindowId::from_raw(0x903));
        client.mon = Some(target_monitor);
        client.state.tags = 1;
        let target = jwm.insert_client(client);
        jwm.attach_to_monitor(target, target_monitor);
        jwm.state.monitors[target_monitor].set_selected_client_for_current_tag(Some(target));
        let mut backend = ScratchpadBackend::new();
        jwm.focus(&mut backend, Some(first)).unwrap();
        assert!(jwm.ipc_server.is_none());
        assert_eq!(jwm.get_selected_client_key(), Some(first));

        jwm.handle_monitor_switch_by_key(&mut backend, Some(target_monitor))
            .unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(target));
        assert_eq!(jwm.state.monitors[original_monitor].sel, Some(first));
        jwm.handle_monitor_switch_by_key(&mut backend, Some(target_monitor))
            .unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(target));

        jwm.handle_monitor_switch_by_key(&mut backend, Some(original_monitor))
            .unwrap();
        backend.fail_focus_for = Some(WindowId::from_raw(0x903));
        let error = jwm
            .handle_monitor_switch_by_key(&mut backend, Some(target_monitor))
            .unwrap_err();
        assert!(error.to_string().contains("injected focus failure"));
        assert_eq!(backend.fail_focus_for, None);
        assert_eq!(backend.focused.last(), Some(&None));

        jwm.state.clients.remove(target);
        jwm.handle_monitor_switch_by_key(&mut backend, Some(original_monitor))
            .unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(first));
        jwm.handle_monitor_switch_by_key(&mut backend, Some(target_monitor))
            .unwrap();
        assert_eq!(jwm.state.sel_mon, Some(target_monitor));
        assert_eq!(jwm.get_selected_client_key(), None);
    }

    #[test]
    fn focus_tab_selects_the_cell_on_the_named_monitor() {
        let (mut jwm, first, second) = jwm_with_two_tiled_windows();
        assert_eq!(jwm.tab_group_clients(jwm.state.monitor_order[0]).len(), 2);
        jwm.focus_tab(
            &mut ScratchpadBackend::new(),
            &WMArgEnum::StringVec(vec!["0".into(), "1".into()]),
        )
        .expect("focus the second cell");
        assert_eq!(jwm.get_selected_client_key(), Some(second));

        jwm.focus_tab(
            &mut ScratchpadBackend::new(),
            &WMArgEnum::StringVec(vec!["0".into(), "0".into()]),
        )
        .expect("focus the first cell");
        assert_eq!(jwm.get_selected_client_key(), Some(first));
    }

    #[test]
    fn focus_tab_reports_a_missing_group_instead_of_succeeding() {
        let (mut jwm, first, _second) = jwm_with_two_tiled_windows();
        let error = jwm
            .focus_tab(
                &mut ScratchpadBackend::new(),
                &WMArgEnum::StringVec(vec!["9".into(), "0".into()]),
            )
            .expect_err("no monitor 9");
        assert!(error.to_string().contains("tab group 9/0 not found"));
        assert_eq!(jwm.get_selected_client_key(), Some(first));
    }

    #[test]
    fn focus_tab_addresses_the_monitor_by_number_after_a_replug() {
        let mut jwm = empty_jwm();
        let mut backend = ScratchpadBackend::new();
        jwm.add_monitor(output(1, 0));
        jwm.add_monitor(output(2, 1200));
        let survivor = jwm.state.monitor_order[1];
        // Unplug the first output and plug it back: it takes the lowest free
        // number again but is appended to `monitor_order`, so its number (0)
        // and its position (1) now disagree.
        jwm.handle_output_removed(&mut backend, OutputId(1))
            .expect("unplug the first output");
        jwm.add_monitor(output(1, 0));
        let replugged = jwm.state.monitor_order[1];
        assert_eq!(jwm.state.monitor_order[0], survivor);
        assert_eq!(jwm.state.monitors[survivor].num, 1);
        assert_eq!(jwm.state.monitors[replugged].num, 0);
        jwm.state.sel_mon = Some(replugged);

        let mut keys = Vec::new();
        for raw in [0x921, 0x922] {
            let mut client = WMClient::new(WindowId::from_raw(raw));
            client.mon = Some(replugged);
            client.state.tags = jwm.state.monitors[replugged].get_active_tags();
            client.geometry.w = 600;
            client.geometry.h = 400;
            let client_key = jwm.insert_client(client);
            jwm.attach_to_monitor(client_key, replugged);
            keys.push(client_key);
        }
        jwm.state.monitors[replugged].set_selected_client_for_current_tag(Some(keys[0]));
        assert!(jwm.tab_group_clients(survivor).is_empty());
        assert_eq!(jwm.tab_group_clients(replugged).len(), 2);

        // Monitor 0 is what `get_monitors` reports for the replugged output.
        jwm.focus_tab(
            &mut backend,
            &WMArgEnum::StringVec(vec!["0".into(), "1".into()]),
        )
        .expect("monitor 0 names the replugged output's tab group");
        assert_eq!(jwm.get_selected_client_key(), Some(keys[1]));

        let error = jwm
            .focus_tab(
                &mut backend,
                &WMArgEnum::StringVec(vec!["1".into(), "0".into()]),
            )
            .expect_err("monitor 1 has no tab group");
        assert!(error.to_string().contains("tab group 1/0 not found"));
        assert_eq!(jwm.get_selected_client_key(), Some(keys[1]));
    }

    /// Two monitors: `source` selected on tag 0b1 with a focused client, and
    /// `locked` behind a monitor-lock shade holding `target` on
    /// `target_tags`, minimized when `hidden`.
    fn jwm_with_a_client_behind_a_monitor_lock(
        target_tags: u32,
        hidden: bool,
    ) -> (Jwm, MonitorKey, MonitorKey, ClientKey, ClientKey, WindowId) {
        let mut jwm = empty_jwm();
        jwm.add_monitor(output(1, 0));
        jwm.add_monitor(output(2, 1200));
        let source = jwm.state.monitor_order[0];
        let locked = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(source);
        assert_eq!(jwm.state.monitors[source].get_active_tags(), 0b1);
        assert_eq!(jwm.state.monitors[locked].get_active_tags(), 0b1);

        let mut current = WMClient::new(WindowId::from_raw(0x731));
        current.mon = Some(source);
        current.state.tags = 0b1;
        current.geometry.x = 100;
        current.geometry.y = 100;
        current.geometry.w = 600;
        current.geometry.h = 420;
        let current = jwm.insert_client(current);
        jwm.attach_to_monitor(current, source);
        jwm.state.monitors[source].set_selected_client_for_current_tag(Some(current));

        let target_window = WindowId::from_raw(0x732);
        let restore_rect = Rect::new(1400, 160, 640, 480);
        let mut target = WMClient::new(target_window);
        target.mon = Some(locked);
        target.state.tags = target_tags;
        target.state.is_floating = true;
        target.geometry.x = restore_rect.x;
        target.geometry.y = restore_rect.y;
        target.geometry.w = restore_rect.w;
        target.geometry.h = restore_rect.h;
        if hidden {
            target.state.is_hidden = true;
            target.state.minimized_order = 23;
            target.geometry.x = -1400;
            target.geometry.hidden_x = Some(-1400);
            target.geometry.hidden_restore_rect = Some(restore_rect);
        }
        let target = jwm.insert_client(target);
        jwm.attach_to_monitor(target, locked);

        let locked_num = jwm.state.monitors[locked].num;
        assert!(
            jwm.features
                .monitor_lock
                .lock(locked_num, (1200, 0, 1200, 900))
        );
        (jwm, source, locked, current, target, target_window)
    }

    #[test]
    fn rejected_direct_focus_keeps_the_selected_monitor() {
        let (mut jwm, source, destination, current, other, win) =
            jwm_with_a_client_behind_a_monitor_lock(1, false);
        jwm.features
            .monitor_lock
            .unlock(jwm.state.monitors[destination].num);
        let mut backend = ScratchpadBackend::new();
        jwm.state.clients[other].state.is_urgent = true;
        jwm.state.clients[other].state.demands_attention = true;
        backend.fail_focus_for = Some(win);
        assert!(jwm.focus(&mut backend, Some(other)).is_err());
        assert!(jwm.state.clients[other].state.is_urgent);
        assert!(jwm.state.clients[other].state.demands_attention);
        assert_eq!(backend.fail_focus_for, None);
        assert_eq!(jwm.state.sel_mon, Some(source));
        assert_eq!(jwm.get_selected_client_key(), Some(current));
        jwm.focus(&mut backend, Some(other)).unwrap();
        assert!(!jwm.state.clients[other].state.is_urgent);
        assert!(!jwm.state.clients[other].state.demands_attention);
        assert_eq!(jwm.state.sel_mon, Some(destination));
        assert_eq!(jwm.get_selected_client_key(), Some(other));
    }

    #[test]
    fn fallback_ignores_a_stale_entry_from_another_monitor() {
        let (mut jwm, source, locked, current, moved, _) =
            jwm_with_a_client_behind_a_monitor_lock(1, false);
        // The destination already owns the client, but the old monitor's
        // history still names it. Neither monitor's order should be trusted
        // to establish which output currently owns a window.
        let mut backend = ScratchpadBackend::new();
        for shaded in [true, false] {
            if !shaded {
                jwm.features
                    .monitor_lock
                    .unlock(jwm.state.monitors[locked].num);
            }
            jwm.state.monitor_stack[source] = vec![moved, current];
            jwm.focus(&mut backend, None).unwrap();
            assert_eq!(jwm.state.sel_mon, Some(source));
            assert_eq!(jwm.get_selected_client_key(), Some(current));
            assert_eq!(
                backend.focused.last(),
                Some(&Some(jwm.state.clients[current].win))
            );
        }
    }

    #[test]
    fn workspace_search_validates_membership_and_rolls_back_a_failed_restore() {
        let (mut jwm, source, target, current, client, win) =
            jwm_with_a_client_behind_a_monitor_lock(2 | 8, true);
        jwm.features
            .monitor_lock
            .unlock(jwm.state.monitors[target].num);
        let mut backend = ScratchpadBackend::new();
        for mask in [0, 1, 2 | 8] {
            assert!(!jwm.reveal_client(&mut backend, client, Some(mask)).unwrap());
        }
        assert!(backend.focused.is_empty());
        backend.fail_focus_for = Some(win);
        assert!(jwm.reveal_client(&mut backend, client, Some(8)).is_err());
        assert_eq!(jwm.state.sel_mon, Some(source));
        assert_eq!(jwm.get_selected_client_key(), Some(current));
        assert_eq!(jwm.state.monitors[target].get_active_tags(), 1);
        assert_eq!(jwm.state.clients[client].state.tags, 2 | 8);
        assert!(jwm.state.clients[client].state.is_hidden);
    }

    #[test]
    fn activating_a_window_behind_a_monitor_lock_leaves_the_unlocked_monitor_alone() {
        let (mut jwm, source, locked, current, _target, target_window) =
            jwm_with_a_client_behind_a_monitor_lock(0b10, false);
        let locked_state = jwm.state.monitors[locked].clone();
        let mut backend = ScratchpadBackend::new();

        let result = jwm.reveal_and_focus(&mut backend, target_window);

        assert_eq!(jwm.state.sel_mon, Some(source));
        assert_eq!(
            jwm.state.monitors[source].get_active_tags(),
            0b1,
            "the target's tag must not be applied to the monitor the user is on"
        );
        assert_eq!(jwm.state.monitors[locked], locked_state);
        assert_eq!(jwm.get_selected_client_key(), Some(current));
        assert!(!backend.focused.contains(&Some(target_window)));
        let error = result.expect_err("a window behind a shade cannot be revealed");
        assert!(error.to_string().contains("locked monitor"));
    }

    #[test]
    fn restoring_a_minimized_window_behind_a_monitor_lock_keeps_it_in_the_dock() {
        let (mut jwm, source, _locked, current, target, target_window) =
            jwm_with_a_client_behind_a_monitor_lock(0b1, true);
        let mut backend = ScratchpadBackend::new();

        assert!(jwm.reveal_and_focus(&mut backend, target_window).is_err());

        let client = &jwm.state.clients[target];
        assert!(client.state.is_hidden, "restored behind the shade");
        assert_eq!(client.state.minimized_order, 23);
        assert_eq!(
            client.geometry.hidden_restore_rect,
            Some(Rect::new(1400, 160, 640, 480))
        );
        assert!(
            backend
                .minimized
                .iter()
                .all(|&(window, minimized)| window != target_window || minimized),
            "the Dock item must not be released"
        );
        assert_eq!(jwm.state.sel_mon, Some(source));
        assert_eq!(jwm.get_selected_client_key(), Some(current));
    }

    #[test]
    fn a_minimized_scratchpad_on_a_locked_monitor_still_reveals_on_the_selected_one() {
        // The scratchpad placement moves a parked or minimized scratchpad to
        // the selected monitor before the lock check, so a lock on the
        // monitor it was minimized from does not strand it in the Dock.
        let (mut jwm, scratchpad, window, target) = jwm_with_cross_monitor_scratchpad(true);
        let source = jwm.state.monitor_order[0];
        let source_num = jwm.state.monitors[source].num;
        assert!(
            jwm.features
                .monitor_lock
                .lock(source_num, (0, 0, 1200, 900))
        );
        let mut backend = ScratchpadBackend::new();

        assert!(jwm.reveal_and_focus(&mut backend, window).unwrap());

        let client = &jwm.state.clients[scratchpad];
        assert_eq!(client.mon, Some(target));
        assert!(!client.state.is_hidden);
        assert_eq!(jwm.get_selected_client_key(), Some(scratchpad));
    }

    #[test]
    fn launcher_describes_where_a_minimized_scratchpad_actually_opens() {
        use crate::jwm::features::SystemUiState;

        let (mut jwm, scratchpad, window, target) = jwm_with_cross_monitor_scratchpad(true);
        let source = jwm.state.clients[scratchpad].mon.unwrap();
        assert_ne!(source, target);
        assert!(
            !jwm.launcher_window_snapshot()
                .iter()
                .any(|entry| entry.id == window.raw()),
            "parked scratchpads are not launcher targets"
        );
        jwm.state.clients[scratchpad].name = "Scratchpad term".into();
        jwm.state.clients[scratchpad].state.tags = 1;

        // An ordinary minimized window with the same source placement still
        // sends the user to the other monitor.
        let ordinary = WindowId::from_raw(0x703);
        let mut client = WMClient::new(ordinary);
        client.mon = Some(source);
        client.name = "Ordinary term".into();
        client.state.tags = 1;
        client.state.is_hidden = true;
        let ordinary_key = jwm.insert_client(client);
        jwm.attach_to_monitor(ordinary_key, source);
        let entries = jwm.launcher_window_snapshot();
        let ordinary_row = entries
            .iter()
            .find(|entry| entry.id == ordinary.raw())
            .unwrap();
        assert_eq!(ordinary_row.monitor, jwm.state.monitors[source].num);
        assert!(!ordinary_row.on_selected_monitor);

        let mut launcher = SystemUiState::open_launcher(std::sync::Arc::from([]), entries, false);
        for ch in "/Scratchpad".chars() {
            launcher.push_char(ch);
        }
        assert_eq!(launcher.selected_window(), Some(window.raw()));
        let panel = launcher.overlay_text();
        assert!(panel.contains("Scratchpad term  [minimised]"), "{panel}");
        assert!(!panel.contains("screen "), "{panel}");

        jwm.features.system_ui = launcher;
        let mut backend = ScratchpadBackend::new();
        assert!(jwm.activate_launcher_selection(&mut backend).unwrap());
        assert_eq!(jwm.state.sel_mon, Some(target));
        assert_eq!(jwm.state.clients[scratchpad].mon, Some(target));
        assert_eq!(jwm.get_selected_client_key(), Some(scratchpad));
    }

    fn jwm_with_cross_monitor_scratchpad(
        minimized: bool,
    ) -> (Jwm, ClientKey, WindowId, crate::core::models::MonitorKey) {
        let mut jwm = empty_jwm();
        jwm.add_monitor(output(1, 0));
        jwm.add_monitor(output(2, 1200));
        let source = jwm.state.monitor_order[0];
        let target = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(target);
        if let Some(monitor) = jwm.state.monitors.get_mut(target) {
            monitor.view_tag(0b10, false);
        }

        let current_window = WindowId::from_raw(0x701);
        let mut current = WMClient::new(current_window);
        current.mon = Some(target);
        current.state.tags = 0b10;
        current.geometry.x = 1250;
        current.geometry.y = 80;
        current.geometry.w = 700;
        current.geometry.h = 500;
        let current_key = jwm.insert_client(current);
        jwm.attach_to_monitor(current_key, target);
        if let Some(monitor) = jwm.state.monitors.get_mut(target) {
            monitor.set_selected_client_for_current_tag(Some(current_key));
        }

        let scratchpad_window = WindowId::from_raw(0x702);
        let mut scratchpad = WMClient::new(scratchpad_window);
        scratchpad.mon = Some(source);
        scratchpad.state.tags = 0;
        scratchpad.state.is_floating = true;
        scratchpad.state.is_hidden = minimized;
        scratchpad.state.minimized_order = u64::from(minimized) * 9;
        scratchpad.geometry.x = if minimized { -600 } else { 100 };
        scratchpad.geometry.old_x = 100;
        scratchpad.geometry.y = 100;
        scratchpad.geometry.old_y = 100;
        scratchpad.geometry.w = 300;
        scratchpad.geometry.h = 400;
        let scratchpad_key = jwm.insert_client(scratchpad);
        jwm.attach_to_monitor(scratchpad_key, source);
        jwm.scratchpads.insert("term".into(), scratchpad_key);

        (jwm, scratchpad_key, scratchpad_window, target)
    }

    #[test]
    fn scratchpad_hide_retains_its_upward_visual_after_arrange() {
        let (mut jwm, key, window, monitor) = jwm_with_cross_monitor_scratchpad(false);
        let mut backend = ScratchpadBackend::new();
        jwm.reveal_and_focus(&mut backend, window).unwrap();
        jwm.animations.remove(key);
        let visible = jwm.state.clients[key].rect();
        jwm.togglescratchpad(&mut backend, &WMArgEnum::StringVec(vec!["term".into()]))
            .unwrap();

        let animation = jwm.animations.active[&key].clone();
        assert_eq!(animation.kind, AnimationKind::Hide);
        assert_eq!(
            animation.from,
            Rect::new(visible.0, visible.1, visible.2, visible.3)
        );
        assert_eq!(animation.to.x, visible.0, "the hide must stay vertical");
        assert!(animation.to.y + animation.to.h < jwm.state.monitors[monitor].geometry.m_y);
        assert_eq!(jwm.state.clients[key].state.tags, 0);
        assert_ne!(jwm.get_selected_client_key(), Some(key));
        assert!(!jwm.last_stacking[monitor].contains(&window));

        jwm.arrange(&mut backend, Some(monitor));
        let repeated = &jwm.animations.active[&key];
        assert_eq!(repeated.to, animation.to);
        assert_eq!(repeated.started_at, animation.started_at);

        let halfway = animation
            .sample(animation.started_at + animation.duration / 2)
            .0;
        let overrides = HashMap::from([(key, halfway)]);
        let scene = jwm.build_compositor_scene(&backend, &overrides);
        let visual: Vec<_> = scene
            .iter()
            .filter(|entry| entry.0 == window.raw())
            .collect();
        assert_eq!(visual.len(), 1, "parked slide must still be drawn once");
        assert_eq!((visual[0].1, visual[0].2), (halfway.x, halfway.y));
        jwm.animations.remove(key);
        assert!(
            !jwm.build_compositor_scene(&backend, &overrides)
                .iter()
                .any(|entry| entry.0 == window.raw())
        );
    }

    #[test]
    fn scratchpad_reversal_resumes_the_sampled_rect_and_shortens_the_trip() {
        let (mut jwm, key, window, monitor) = jwm_with_cross_monitor_scratchpad(false);
        let mut backend = ScratchpadBackend::new();
        jwm.reveal_and_focus(&mut backend, window).unwrap();
        let arg = WMArgEnum::StringVec(vec!["term".into()]);
        jwm.togglescratchpad(&mut backend, &arg).unwrap();
        // A long linear test clock fixes the midpoint without sleeps or a
        // tolerance sensitive to machine load.
        let animation = jwm.animations.active.get_mut(&key).unwrap();
        animation.easing = crate::core::animation::Easing::Linear;
        animation.duration = Duration::from_secs(600);
        animation.started_at = Instant::now() - Duration::from_secs(300);
        let midway = animation.sample(Instant::now()).0;
        jwm.togglescratchpad(&mut backend, &arg).unwrap();
        let reveal = jwm.animations.active[&key].clone();
        assert_eq!(reveal.kind, AnimationKind::Appear);
        assert!((reveal.from.y - midway.y).abs() <= 1);
        assert_eq!(reveal.from.x, midway.x);
        assert!(reveal.duration < CONFIG.load().animation_duration());

        jwm.arrange(&mut backend, Some(monitor));
        assert_eq!(jwm.animations.active[&key].kind, AnimationKind::Appear);
        assert_eq!(jwm.animations.active[&key].started_at, reveal.started_at);

        let animation = jwm.animations.active.get_mut(&key).unwrap();
        animation.easing = crate::core::animation::Easing::Linear;
        animation.duration = Duration::from_secs(600);
        animation.started_at = Instant::now() - Duration::from_secs(300);
        let midway = animation.sample(Instant::now()).0;
        jwm.togglescratchpad(&mut backend, &arg).unwrap();
        let hide = &jwm.animations.active[&key];
        assert_eq!(hide.kind, AnimationKind::Hide);
        assert!((hide.from.y - midway.y).abs() <= 1);
        assert!(hide.duration < CONFIG.load().animation_duration());
    }

    #[test]
    fn terminal_reveal_focus_survives_layer_and_animation_event_orderings() {
        // Exercise the production transition with the same covering layers as
        // the private-X11 fixture. A failed native reveal must distinguish an
        // undelivered toggle from a delivered reveal whose focus was displaced.
        // No sleeps: force the animation deadlines before consuming each event.
        for layer in ["above", "pip", "fullscreen"] {
            for composited in [false, true] {
                for exit_phase in ["active", "expired", "completed"] {
                    let (mut jwm, key, window, monitor) = jwm_with_cross_monitor_scratchpad(false);
                    let mut backend = ScratchpadBackend::new();
                    backend.composited = composited;
                    jwm.last_battery_poll = Some(Instant::now());
                    jwm.last_idle_poll = Some(Instant::now());
                    jwm.last_night_light_update = Some(Instant::now());
                    jwm.reveal_and_focus(&mut backend, window).unwrap();
                    jwm.animations.remove(key);

                    let peer_window = WindowId::from_raw(0x701);
                    let peer_key = jwm.wintoclient(peer_window).unwrap();
                    let peer = &mut jwm.state.clients[peer_key];
                    peer.state.is_floating = true;
                    peer.state.is_above = layer == "above";
                    peer.state.is_pip = layer == "pip";
                    peer.state.is_fullscreen = layer == "fullscreen";
                    jwm.focus(&mut backend, Some(peer_key)).unwrap();
                    assert!(jwm.is_client_visible_by_key(key));
                    assert_eq!(jwm.get_selected_client_key(), Some(peer_key));

                    // A visible but unfocused terminal still hides. Its tags,
                    // not keyboard focus, decide which toggle branch executes.
                    let arg = WMArgEnum::StringVec(vec!["term".into()]);
                    jwm.togglescratchpad(&mut backend, &arg).unwrap();
                    assert_eq!(jwm.state.clients[key].state.tags, 0);
                    assert_eq!(jwm.get_selected_client_key(), Some(peer_key));
                    assert_eq!(jwm.animations.active[&key].kind, AnimationKind::Hide);
                    assert!(!jwm.last_stacking[monitor].contains(&window));

                    // A delayed FocusIn for the old terminal cannot make its
                    // still-visible exit animation eligible for keyboard input.
                    jwm.focusin(&mut backend, window).unwrap();
                    assert_eq!(backend.focused.last(), Some(&Some(peer_window)));
                    assert_eq!(jwm.get_selected_client_key(), Some(peer_key));
                    let hide = jwm.animations.active.get_mut(&key).unwrap();
                    if exit_phase == "active" {
                        hide.duration = Duration::from_secs(600);
                        hide.started_at = Instant::now() - Duration::from_secs(300);
                    } else {
                        hide.duration = Duration::ZERO;
                    }
                    if exit_phase == "completed" {
                        jwm.tick_animations(&mut backend);
                        assert!(!jwm.animations.active.contains_key(&key));
                        assert_eq!(jwm.get_selected_client_key(), Some(peer_key));
                    }

                    jwm.togglescratchpad(&mut backend, &arg).unwrap();
                    assert_eq!(jwm.scratchpads.get("term"), Some(&key));
                    assert_eq!(jwm.state.clients[key].win, window);
                    assert!(jwm.is_client_visible_by_key(key));
                    assert_eq!(jwm.get_selected_client_key(), Some(key));
                    assert_eq!(backend.focused.last(), Some(&Some(window)));
                    assert_eq!(jwm.animations.active[&key].kind, AnimationKind::Appear);

                    // Reordered native FocusIn is reasserted at the selected
                    // terminal. The queued peer EnterNotify is guarded by the
                    // explicit reveal, then fresh pointer input is allowed.
                    jwm.focusin(&mut backend, peer_window).unwrap();
                    assert_eq!(backend.focused.last(), Some(&Some(window)));
                    assert!(jwm.suppress_mouse_focus_until.is_some());
                    jwm.suppress_mouse_focus_until = Some(Instant::now() + Duration::from_secs(60));
                    jwm.handle_regular_enter_generic(&mut backend, peer_window)
                        .unwrap();
                    assert_eq!(jwm.get_selected_client_key(), Some(key));
                    jwm.suppress_mouse_focus_until = Some(Instant::now() - Duration::from_secs(1));
                    jwm.handle_regular_enter_generic(&mut backend, peer_window)
                        .unwrap();
                    assert_eq!(jwm.get_selected_client_key(), Some(peer_key));
                    assert_eq!(backend.focused.last(), Some(&Some(peer_window)));

                    // A late completion belongs to the current Appear, never
                    // the replaced Hide, and cannot reclaim that newer focus.
                    jwm.animations.active.get_mut(&key).unwrap().duration = Duration::ZERO;
                    jwm.tick_animations(&mut backend);
                    assert!(!jwm.animations.active.contains_key(&key));
                    assert!(jwm.is_client_visible_by_key(key));
                    assert_eq!(jwm.get_selected_client_key(), Some(peer_key));
                    assert_eq!(backend.focused.last(), Some(&Some(peer_window)));
                    assert_eq!(jwm.state.clients[key].win, window);
                }
            }
        }
    }

    #[test]
    fn dismissing_terminal_stays_above_overlapping_apps_but_below_system_ui() {
        let (mut jwm, key, window, monitor) = jwm_with_cross_monitor_scratchpad(false);
        let mut backend = ScratchpadBackend::new();
        jwm.reveal_and_focus(&mut backend, window).unwrap();
        jwm.animations.remove(key);
        let top = jwm.state.monitors[monitor].geometry.m_y;
        let (x, y, w, h) = jwm.state.clients[key].rect();
        let mut fullscreen_key = None;
        for (id, above, pip, fullscreen) in [
            (0x710, true, false, false),
            (0x713, false, false, true),
            (0x711, false, true, false),
        ] {
            let mut covering = WMClient::new(WindowId::from_raw(id));
            covering.mon = Some(monitor);
            covering.state.tags = jwm.state.monitors[monitor].get_active_tags();
            covering.state.is_floating = true;
            covering.state.is_above = above;
            covering.state.is_pip = pip;
            covering.state.is_fullscreen = fullscreen;
            covering.geometry.x = x;
            covering.geometry.y = top;
            covering.geometry.w = w;
            covering.geometry.h = y + h - top;
            let covering = jwm.insert_client(covering);
            jwm.attach_to_monitor(covering, monitor);
            if fullscreen {
                fullscreen_key = Some(covering);
            }
        }
        let dock_window = WindowId::from_raw(0x714);
        let mut dock = WMClient::new(dock_window);
        dock.mon = Some(monitor);
        dock.state.tags = jwm.state.monitors[monitor].get_active_tags();
        dock.state.is_dock = true;
        dock.state.is_floating = true;
        dock.geometry.x = x + 60;
        dock.geometry.y = top + 20;
        dock.geometry.w = 30;
        dock.geometry.h = 30;
        let dock = jwm.insert_client(dock);
        jwm.attach_to_monitor(dock, monitor);
        // System UI stays above the application-only transition layer.
        let overlay = WindowId::from_raw(0x712);
        jwm.override_redirect_windows.insert(overlay);
        jwm.or_window_geometries
            .insert(overlay, (x + 20, top + 20, 30, 30));
        jwm.togglescratchpad(&mut backend, &WMArgEnum::StringVec(vec!["term".into()]))
            .unwrap();
        jwm.state.monitors[monitor].set_selected_client_for_current_tag(fullscreen_key);
        assert_eq!(
            backend.rendered_scenes.len(),
            1,
            "hide submits before returning, without a timer tick"
        );
        let first_scene = &backend.rendered_scenes[0];
        let term_index = first_scene
            .iter()
            .position(|entry| entry.0 == window.raw())
            .unwrap();
        let pip_index = first_scene
            .iter()
            .position(|entry| entry.0 == 0x711)
            .unwrap();
        assert!(term_index > pip_index);
        assert_ne!(
            backend.focus_at_render[0],
            Some(window),
            "input focus is released before submission"
        );
        let animation = jwm.animations.active[&key].clone();
        let input_stack = jwm.last_stacking[monitor].clone();
        assert!(!input_stack.contains(&window));
        // Raster a probe pixel from the actual bottom-to-top scene using solid
        // synthetic client colors; this tests occlusion for every sampled frame,
        // not merely the order of a separate model of the scene.
        let pixel = |scene: &[(u64, i32, i32, u32, u32)], px: i32, py: i32| {
            scene
                .iter()
                .filter(|entry| {
                    px >= entry.1
                        && py >= entry.2
                        && i64::from(px) < i64::from(entry.1) + i64::from(entry.3)
                        && i64::from(py) < i64::from(entry.2) + i64::from(entry.4)
                })
                .map(|entry| entry.0)
                .next_back()
        };
        let mut visible_frames = 0;
        for step in 0..=100 {
            let (rect, _) = animation
                .sample(animation.started_at + animation.duration.mul_f64(f64::from(step) / 100.));
            let scene = jwm.build_compositor_scene(&backend, &HashMap::from([(key, rect)]));
            assert_eq!(
                scene.iter().filter(|entry| entry.0 == window.raw()).count(),
                1
            );
            let probe_y = rect.y.max(top) + 2;
            if probe_y < rect.y + rect.h {
                visible_frames += 1;
                assert_eq!(
                    pixel(&scene, x + 2, probe_y),
                    Some(window.raw()),
                    "terminal occluded at frame {step}"
                );
            }
            assert_eq!(pixel(&scene, x + 22, top + 22), Some(overlay.raw()));
            assert_eq!(pixel(&scene, x + 62, top + 22), Some(dock_window.raw()));
            assert_eq!(jwm.last_stacking[monitor], input_stack);
            assert_ne!(jwm.get_selected_client_key(), Some(key));
        }
        assert!(visible_frames > 50);
        // Do not introduce this application-layer privilege on a locked output.
        let monitor_num = jwm.state.monitors[monitor].num;
        jwm.features
            .monitor_lock
            .lock(monitor_num, (x, top, w, y + h - top));
        let scene = jwm.build_compositor_scene(&backend, &HashMap::from([(key, animation.from)]));
        assert_eq!(pixel(&scene, x + 2, y + 2), Some(0x711));
        jwm.features.monitor_lock.unlock(monitor_num);
        // The same visual must not acquire this privilege under another name.
        jwm.scratchpads.remove("term");
        jwm.scratchpads.insert("music".into(), key);
        let scene = jwm.build_compositor_scene(&backend, &HashMap::from([(key, animation.from)]));
        assert_eq!(pixel(&scene, x + 2, y + 2), Some(0x711));
        jwm.scratchpads.remove("music");
        jwm.scratchpads.insert("term".into(), key);
        let animation = jwm.animations.active.get_mut(&key).unwrap();
        animation.started_at = Instant::now() - animation.duration - Duration::from_secs(1);
        jwm.last_battery_poll = Some(Instant::now());
        jwm.last_idle_poll = Some(Instant::now());
        jwm.tick_animations(&mut backend);
        let scene = jwm.build_compositor_scene(&backend, &HashMap::new());
        assert!(!scene.iter().any(|entry| entry.0 == window.raw()));
        assert_eq!(pixel(&scene, x + 2, top + 2), Some(0x711));
    }

    #[test]
    fn suppressed_layout_arrange_preserves_named_dropdown_exit() {
        for name in ["term", "music"] {
            let (mut jwm, key, window, monitor) = jwm_with_cross_monitor_scratchpad(false);
            let mut backend = ScratchpadBackend::new();
            jwm.reveal_and_focus(&mut backend, window).unwrap();
            if name != "term" {
                jwm.scratchpads.remove("term");
                jwm.scratchpads.insert(name.into(), key);
            }
            jwm.togglescratchpad(&mut backend, &WMArgEnum::StringVec(vec![name.into()]))
                .unwrap();
            let animation = jwm.animations.active.get_mut(&key).unwrap();
            animation.duration = Duration::from_secs(600);
            animation.started_at = Instant::now() - Duration::from_secs(300);
            let before = animation.clone();
            // Same monitor-wide arrange used by live tiled resizing.
            jwm.suppress_layout_animation = true;
            jwm.arrange(&mut backend, Some(monitor));
            jwm.suppress_layout_animation = false;
            let after = &jwm.animations.active[&key];
            assert_eq!(after.started_at, before.started_at);
            assert_eq!(after.duration, before.duration);
            assert_eq!(after.from, before.from);
            assert_eq!(after.to, before.to);
            assert_eq!(after.kind, AnimationKind::Hide);
            assert_eq!(jwm.state.clients[key].state.tags, 0);
            assert_ne!(jwm.get_selected_client_key(), Some(key));
        }
    }

    #[test]
    fn nested_terminal_visual_parks_input_and_clears_on_reverse_or_completion() {
        let (mut jwm, key, window, _) = jwm_with_cross_monitor_scratchpad(false);
        let mut backend = ScratchpadBackend::new();
        backend.composited = false;
        backend.nested_visual_supported = true;
        jwm.reveal_and_focus(&mut backend, window).unwrap();
        jwm.animations.remove(key);
        let visible = jwm.state.clients[key].rect();
        let arg = WMArgEnum::StringVec(vec!["term".into()]);
        jwm.togglescratchpad(&mut backend, &arg).unwrap();
        assert_eq!(backend.nested_present_focus.len(), 1);
        assert_ne!(backend.nested_present_focus[0], Some(window));
        assert!(backend.rendered_scenes.is_empty());
        let (id, visual) = backend.terminal_visual.unwrap();
        assert_eq!(id, window);
        assert!(visual.x >= visible.0);
        assert!(jwm.state.clients[key].geometry.x < 0);
        assert_eq!(jwm.state.clients[key].state.tags, 0);
        assert_ne!(jwm.get_selected_client_key(), Some(key));
        let animation = jwm.animations.active.get_mut(&key).unwrap();
        animation.duration = Duration::from_secs(600);
        animation.started_at = Instant::now() - Duration::from_secs(300);
        jwm.last_battery_poll = Some(Instant::now());
        jwm.last_idle_poll = Some(Instant::now());
        jwm.tick_animations(&mut backend);
        assert_eq!(
            backend.nested_present_focus.len(),
            1,
            "ticks must not force-submit"
        );
        assert!(backend.terminal_visual.unwrap().1.y < visual.y);
        assert!(jwm.state.clients[key].geometry.x < 0);
        jwm.togglescratchpad(&mut backend, &arg).unwrap();
        assert!(backend.terminal_visual.is_none());
        assert_eq!(jwm.get_selected_client_key(), Some(key));
        jwm.togglescratchpad(&mut backend, &arg).unwrap();
        let animation = jwm.animations.active.get_mut(&key).unwrap();
        animation.started_at = Instant::now() - animation.duration - Duration::from_secs(1);
        jwm.tick_animations(&mut backend);
        assert!(backend.terminal_visual.is_none());
        assert!(!jwm.animations.active.contains_key(&key));
        assert_eq!(jwm.state.clients[key].state.tags, 0);
    }

    #[test]
    fn native_visual_hook_does_not_capture_other_named_scratchpads() {
        let (mut jwm, key, window, _) = jwm_with_cross_monitor_scratchpad(false);
        let mut backend = ScratchpadBackend::new();
        backend.composited = false;
        backend.nested_visual_supported = true;
        jwm.reveal_and_focus(&mut backend, window).unwrap();
        jwm.scratchpads.remove("term");
        jwm.scratchpads.insert("music".into(), key);
        jwm.togglescratchpad(&mut backend, &WMArgEnum::StringVec(vec!["music".into()]))
            .unwrap();
        assert!(backend.nested_present_focus.is_empty());
        assert!(backend.terminal_visual.is_none());
    }

    #[test]
    fn workspace_transition_does_not_leave_outgoing_hide_animations() {
        let (mut jwm, outgoing, incoming) = jwm_with_two_tiled_windows();
        let mut backend = ScratchpadBackend::new();
        jwm.state.clients[incoming].state.tags = 2;
        let monitor = jwm.state.sel_mon.unwrap();
        jwm.arrange(&mut backend, Some(monitor));
        jwm.animations.active.clear();
        jwm.view(&mut backend, &WMArgEnum::UInt(2)).unwrap();
        assert!(
            !jwm.animations.has_active(),
            "workspace snapshot owns all motion, including outgoing clients"
        );
        assert!(
            !jwm.suppress_layout_animation,
            "suppression must end with the transaction"
        );
        assert!(
            jwm.state.clients[outgoing]
                .geometry
                .hidden_restore_rect
                .is_some()
        );
        assert_eq!(jwm.get_selected_client_key(), Some(incoming));
        jwm.view(&mut backend, &WMArgEnum::UInt(1)).unwrap();
        assert!(!jwm.animations.has_active());
        assert!(
            jwm.state.clients[outgoing]
                .geometry
                .hidden_restore_rect
                .is_none()
        );
        assert_eq!(jwm.get_selected_client_key(), Some(outgoing));
    }

    #[test]
    fn dismissal_first_frame_gates_and_preserves_animation_clock() {
        let (mut jwm, key, window, _) = jwm_with_cross_monitor_scratchpad(false);
        let mut backend = ScratchpadBackend::new();
        jwm.reveal_and_focus(&mut backend, window).unwrap();
        jwm.present_terminal_dismissal(&mut backend, key); // Appear, not Hide.
        assert!(backend.rendered_scenes.is_empty());
        jwm.animations.remove(key);
        jwm.present_terminal_dismissal(&mut backend, key);
        assert!(backend.rendered_scenes.is_empty());
        jwm.togglescratchpad(&mut backend, &WMArgEnum::StringVec(vec!["term".into()]))
            .unwrap();
        assert_eq!(backend.rendered_scenes.len(), 1);
        let before = jwm.animations.active[&key].clone();
        backend.composited = false;
        jwm.present_terminal_dismissal(&mut backend, key);
        backend.composited = true;
        jwm.scratchpads.remove("term");
        jwm.scratchpads.insert("music".into(), key);
        jwm.present_terminal_dismissal(&mut backend, key);
        assert_eq!(backend.rendered_scenes.len(), 1);
        jwm.scratchpads.remove("music");
        jwm.scratchpads.insert("term".into(), key);
        jwm.present_terminal_dismissal(&mut backend, key);
        assert_eq!(backend.rendered_scenes.len(), 2);
        let after = &jwm.animations.active[&key];
        assert_eq!(after.started_at, before.started_at);
        assert_eq!(after.duration, before.duration);
        assert_eq!(after.from, before.from);
        assert_eq!(after.to, before.to);
    }

    #[test]
    fn dropdown_rapid_reversals_keep_position_focus_and_finish_cleanup() {
        let (mut jwm, key, window, monitor) = jwm_with_cross_monitor_scratchpad(false);
        let mut backend = ScratchpadBackend::new();
        jwm.reveal_and_focus(&mut backend, window).unwrap();
        jwm.animations.remove(key);
        let arg = WMArgEnum::StringVec(vec!["term".into()]);
        for toggle in 0..9 {
            let before = jwm.animations.active.get_mut(&key).map(|animation| {
                // Stable half-way sample without sleeps or a load-sensitive clock.
                animation.duration = Duration::from_secs(600);
                animation.started_at = Instant::now() - Duration::from_secs(300);
                animation.sample(Instant::now()).0
            });
            jwm.togglescratchpad(&mut backend, &arg).unwrap();
            let animation = jwm.animations.active[&key].clone();
            if let Some(before) = before {
                assert!((animation.from.y - before.y).abs() <= 1);
                assert_eq!(animation.from.x, before.x);
            }
            let hiding = toggle % 2 == 0;
            assert_eq!(animation.kind == AnimationKind::Hide, hiding);
            if hiding {
                assert_eq!(jwm.state.clients[key].state.tags, 0);
                assert_ne!(
                    jwm.get_selected_client_key(),
                    Some(key),
                    "focus leaves before first visual frame"
                );
                assert!(!jwm.last_stacking[monitor].contains(&window));
            } else {
                assert_eq!(jwm.get_selected_client_key(), Some(key));
            }
            jwm.arrange(&mut backend, Some(monitor));
            assert_eq!(jwm.animations.active[&key].started_at, animation.started_at);
        }
        let animation = jwm.animations.active.get_mut(&key).unwrap();
        animation.started_at = Instant::now() - animation.duration - Duration::from_secs(1);
        // Keep this completion regression independent of host hardware/idle probes.
        jwm.last_battery_poll = Some(Instant::now());
        jwm.last_idle_poll = Some(Instant::now());
        jwm.tick_animations(&mut backend);
        assert!(!jwm.animations.active.contains_key(&key));
        assert_eq!(jwm.state.clients[key].state.tags, 0);
        assert_ne!(jwm.get_selected_client_key(), Some(key));
        assert!(
            !jwm.build_compositor_scene(&backend, &HashMap::new())
                .iter()
                .any(|entry| entry.0 == window.raw())
        );
    }

    #[test]
    fn vstack_focus_resize_retargets_from_the_current_visual() {
        let (mut jwm, first, second) = jwm_with_two_tiled_windows();
        let mut backend = ScratchpadBackend::new();
        let monitor = jwm.state.sel_mon.unwrap();
        jwm.state.monitors[monitor].lt = std::rc::Rc::new(LayoutEnum::VSTACK);
        jwm.arrange(&mut backend, Some(monitor));
        jwm.animations.active.clear();
        let old_size = jwm.state.clients[first].rect();
        jwm.focusstack(&mut backend, &WMArgEnum::Int(1)).unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(second));
        assert_ne!(jwm.state.clients[first].rect(), old_size);

        let animation = jwm.animations.active.get_mut(&first).unwrap();
        animation.easing = crate::core::animation::Easing::Linear;
        animation.duration = Duration::from_secs(600);
        animation.started_at = Instant::now() - Duration::from_secs(300);
        let visual = animation.sample(Instant::now()).0;
        jwm.focusstack(&mut backend, &WMArgEnum::Int(-1)).unwrap();
        let animation = jwm.animations.active[&first].clone();
        assert!((animation.from.w - visual.w).abs() <= 1);
        assert!((animation.from.h - visual.h).abs() <= 1);
        assert_eq!(
            animation.to,
            Rect::new(old_size.0, old_size.1, old_size.2, old_size.3)
        );
        jwm.arrange(&mut backend, Some(monitor));
        assert_eq!(
            jwm.animations.active[&first].started_at,
            animation.started_at
        );
    }

    #[test]
    fn resized_dropdown_keeps_its_size_after_hide_and_reveal() {
        let (mut jwm, scratchpad, window, target) = jwm_with_cross_monitor_scratchpad(false);
        let mut backend = ScratchpadBackend::new();
        jwm.reveal_and_focus(&mut backend, window).unwrap();
        jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.1))
            .unwrap();
        jwm.resize_vertical(&mut backend, &WMArgEnum::Float(-0.1))
            .unwrap();
        let geometry = &jwm.state.clients[scratchpad].geometry;
        let expected = (geometry.w, geometry.h);
        let area = jwm.monitor_work_area(target).unwrap();
        assert!(expected.0 < area.w * 4 / 5 && expected.1 < area.h * 4 / 5);
        let arg = WMArgEnum::StringVec(vec!["term".into()]);
        jwm.togglescratchpad(&mut backend, &arg).unwrap();
        assert_eq!(jwm.state.clients[scratchpad].state.tags, 0);
        jwm.togglescratchpad(&mut backend, &arg).unwrap();
        let geometry = &jwm.state.clients[scratchpad].geometry;
        assert_eq!((geometry.w, geometry.h), expected);
        if let Some(animation) = jwm.animations.active.get(&scratchpad) {
            assert_eq!((animation.to.w, animation.to.h), expected);
        }
        assert_eq!(jwm.get_selected_client_key(), Some(scratchpad));
    }

    #[test]
    fn a_sticky_scratchpad_still_hides() {
        // A sticky window is visible on every tag, so parking it on no tag
        // left it on screen and every toggle only stole focus.
        let (mut jwm, scratchpad, window, _target) = jwm_with_cross_monitor_scratchpad(false);
        let mut backend = ScratchpadBackend::new();
        assert!(jwm.reveal_and_focus(&mut backend, window).unwrap());
        jwm.set_client_sticky(&mut backend, scratchpad, true);
        assert!(jwm.is_client_visible_by_key(scratchpad));

        let arg = WMArgEnum::StringVec(vec!["term".into()]);
        jwm.togglescratchpad(&mut backend, &arg).unwrap();

        let client = &jwm.state.clients[scratchpad];
        assert!(!client.state.is_sticky, "parking ends stickiness");
        assert_eq!(client.state.tags, 0);
        assert!(!jwm.is_client_visible_by_key(scratchpad));
        jwm.togglescratchpad(&mut backend, &arg).unwrap();
        assert!(jwm.is_client_visible_by_key(scratchpad));
    }

    #[test]
    fn reveal_places_a_parked_scratchpad_on_the_current_monitor_and_tag() {
        let (mut jwm, scratchpad, window, target) = jwm_with_cross_monitor_scratchpad(false);
        let mut backend = ScratchpadBackend::new();

        assert!(jwm.reveal_and_focus(&mut backend, window).unwrap());

        let client = &jwm.state.clients[scratchpad];
        assert_eq!(client.mon, Some(target));
        assert_eq!(client.state.tags, 0b10);
        assert!(!client.state.is_hidden);
        assert_eq!(jwm.state.monitors[target].sel, Some(scratchpad));
        assert_eq!(backend.focused, vec![Some(window)]);
    }

    fn fullscreen_scratchpad(
        minimized: bool,
    ) -> (Jwm, ClientKey, WindowId, crate::core::models::MonitorKey) {
        let (mut jwm, key, window, target) = jwm_with_cross_monitor_scratchpad(minimized);
        let client = &mut jwm.state.clients[key];
        client.state.is_fullscreen = true;
        client.state.old_state = true;
        client.geometry.border_w = 0;
        client.geometry.old_border_w = 3;
        client.geometry.old_x = 100;
        client.geometry.old_y = 120;
        client.geometry.old_w = 640;
        client.geometry.old_h = 480;
        (jwm, key, window, target)
    }

    #[test]
    fn fullscreen_scratchpads_reveal_centered_without_fullscreen_on_the_new_monitor() {
        for minimized in [false, true] {
            let (mut jwm, key, window, target) = fullscreen_scratchpad(minimized);
            let mut backend = ScratchpadBackend::new();
            assert!(jwm.reveal_and_focus(&mut backend, window).unwrap());
            let client = &jwm.state.clients[key];
            let area = jwm.monitor_work_area(target).unwrap();
            let width = area.w.saturating_mul(4) / 5;
            let height = area.h.saturating_mul(4) / 5;
            assert!(!client.state.is_fullscreen);
            assert!(!client.state.is_hidden);
            assert!(client.state.is_floating);
            assert_eq!(client.geometry.border_w, 3);
            assert_eq!(client.mon, Some(target));
            assert_eq!(client.state.tags, 0b10);
            assert_eq!(
                Rect::new(
                    client.geometry.x,
                    client.geometry.y,
                    client.geometry.w,
                    client.geometry.h
                ),
                Rect::new(
                    area.x + (area.w - width) / 2,
                    area.y + (area.h - height) / 2,
                    width,
                    height
                )
            );
            assert!(
                backend
                    .property_ops
                    .fullscreen
                    .borrow()
                    .contains(&(window, false))
            );
        }
    }

    #[test]
    fn exiting_fullscreen_keeps_a_parked_scratchpad_offscreen_until_reveal() {
        let (mut jwm, key, window, _) = fullscreen_scratchpad(false);
        let mut backend = ScratchpadBackend::new();
        jwm.setfullscreen(&mut backend, key, false).unwrap();
        let client = &jwm.state.clients[key];
        assert_eq!(client.state.tags, 0);
        assert!(
            !client.state.is_hidden,
            "parking must not become minimization"
        );
        assert!(!client.state.is_fullscreen);
        assert_eq!(client.geometry.border_w, 3);
        assert!(
            client.geometry.x + client.geometry.w + 2 * client.geometry.border_w
                <= jwm.desktop_left_edge()
        );
        assert_eq!(
            client.geometry.hidden_restore_rect,
            Some(Rect::new(100, 120, 640, 480))
        );
        assert!(
            backend
                .property_ops
                .fullscreen
                .borrow()
                .contains(&(window, false))
        );
    }

    #[test]
    fn failed_fullscreen_exit_does_not_move_or_reveal_the_scratchpad() {
        for minimized in [false, true] {
            let (mut jwm, key, window, _) = fullscreen_scratchpad(minimized);
            let before = jwm.state.clients[key].clone();
            let selection = jwm.state.sel_mon;
            let mut backend = ScratchpadBackend::new();
            backend.property_ops.fail_fullscreen.set(true);
            assert!(jwm.reveal_and_focus(&mut backend, window).is_err());
            let client = &jwm.state.clients[key];
            assert_eq!(client.mon, before.mon);
            assert_eq!(client.state.tags, before.state.tags);
            assert_eq!(client.state.is_hidden, before.state.is_hidden);
            assert!(client.state.is_fullscreen);
            assert_eq!(client.geometry, before.geometry);
            assert_eq!(jwm.state.sel_mon, selection);
            assert!(backend.focused.is_empty());
        }
    }

    /// Regression: the reveal moved a scratchpad off its monitor's list
    /// without re-pointing the anchor of the promoted window that re-tiles
    /// in front of it, so that window lost its slot and returned at the end
    /// of the tiled group. It now rests in front of the next tile.
    #[test]
    fn a_cross_monitor_reveal_repoints_the_anchors_naming_the_scratchpad() {
        let (mut jwm, scratchpad, window, target) = jwm_with_cross_monitor_scratchpad(true);
        let source = jwm.state.monitor_order[0];
        // Minimized while tiled, in the slot a promoted window returns to.
        jwm.state.clients[scratchpad].state.is_floating = false;
        jwm.reorder_client_in_monitor_groups(scratchpad);
        let mut tile = WMClient::new(WindowId::from_raw(0x703));
        tile.mon = Some(source);
        tile.state.tags = 1;
        let tile = jwm.insert_client(tile);
        jwm.attach_to_monitor(tile, source);
        let mut promoted = WMClient::new(WindowId::from_raw(0x704));
        promoted.mon = Some(source);
        promoted.state.tags = 1;
        promoted.state.is_floating = true;
        promoted.state.set_maximized_axes(MaximizeAxes::BOTH);
        promoted.state.maximize_restore_tiled = true;
        promoted.state.maximize_restore_anchor = Some(scratchpad);
        let promoted = jwm.insert_client(promoted);
        jwm.attach_to_monitor(promoted, source);
        assert_eq!(
            jwm.state.monitor_clients[source],
            vec![scratchpad, tile, promoted]
        );
        let mut backend = ScratchpadBackend::new();

        assert!(jwm.reveal_and_focus(&mut backend, window).unwrap());

        assert_eq!(jwm.state.clients[scratchpad].mon, Some(target));
        assert_eq!(jwm.state.monitor_clients[source], vec![tile, promoted]);
        assert_eq!(
            jwm.state.clients[promoted].state.maximize_restore_anchor,
            Some(tile)
        );
    }

    /// Two monitors, the left one selected. The right monitor's last-focused
    /// window (0x722) has turned urgent since; the pointer is about to reach
    /// the other window there (0x723).
    fn crossing_fixture() -> (Jwm, crate::core::models::MonitorKey, ClientKey, ClientKey) {
        let mut jwm = empty_jwm();
        jwm.add_monitor(output(1, 0));
        jwm.add_monitor(output(2, 1200));
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        let mut add = |raw: u64, monitor, x: i32| {
            let mut client = WMClient::new(WindowId::from_raw(raw));
            client.mon = Some(monitor);
            client.state.tags = 1;
            client.geometry.x = x;
            client.geometry.y = 0;
            client.geometry.w = 600;
            client.geometry.h = 900;
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, monitor);
            key
        };
        let here = add(0x721, left, 0);
        let last = add(0x722, right, 1200);
        let entered = add(0x723, right, 1800);
        jwm.state.monitors[left].set_selected_client_for_current_tag(Some(here));
        jwm.state.monitors[right].set_selected_client_for_current_tag(Some(last));
        // Last focused means first in the monitor's focus stack, which is
        // what focusing the monitor without a target picks.
        jwm.state.monitor_stack[right].retain(|&key| key != last);
        jwm.state.monitor_stack[right].insert(0, last);
        jwm.state.sel_mon = Some(left);
        jwm.state.motion_mon = Some(left);
        jwm.state.clients[last].state.is_urgent = true;
        (jwm, right, last, entered)
    }

    fn assert_focused_directly(
        jwm: &Jwm,
        backend: &ScratchpadBackend,
        right: crate::core::models::MonitorKey,
        last: ClientKey,
        entered: ClientKey,
    ) {
        assert_eq!(jwm.state.sel_mon, Some(right));
        assert_eq!(jwm.get_selected_client_key(), Some(entered));
        assert!(
            jwm.state.clients[last].state.is_urgent,
            "the right monitor's last window never had the user's attention"
        );
        assert!(
            !backend.focused.contains(&Some(WindowId::from_raw(0x722))),
            "the last window must not take the keyboard on the way: {:?}",
            backend.focused
        );
    }

    #[test]
    fn crossing_onto_another_monitor_focuses_the_entered_window_directly() {
        let (mut jwm, right, last, entered) = crossing_fixture();
        let mut backend = ScratchpadBackend::new();
        jwm.handle_regular_enter_generic(&mut backend, WindowId::from_raw(0x723))
            .unwrap();
        assert_focused_directly(&jwm, &backend, right, last, entered);
    }

    /// The motion path picks the monitor from the backend's outputs, so it
    /// runs on the display spy. Focusing a window clears its urgent flag, so
    /// a flag that survives proves the last window never had focus.
    fn motion_crossing_fixture() -> (
        Jwm,
        crate::jwm::monitor::test_support::DisplaySpyBackend,
        crate::core::models::MonitorKey,
        ClientKey,
        ClientKey,
    ) {
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output as spy_output};
        let mut backend = DisplaySpyBackend::new(vec![
            spy_output(1, 0, 0, 1920, 1080),
            spy_output(2, 1920, 0, 1920, 1080),
        ]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").expect("test jwm");
        jwm.suppress_mouse_focus_until = None;
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        let mut add = |raw: u64, monitor, x: i32| {
            let mut client = WMClient::new(WindowId::from_raw(raw));
            client.mon = Some(monitor);
            client.state.tags = jwm.state.monitors[monitor].get_active_tags();
            client.geometry.x = x;
            client.geometry.y = 0;
            client.geometry.w = 900;
            client.geometry.h = 1080;
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, monitor);
            key
        };
        let here = add(0x731, left, 0);
        let last = add(0x732, right, 1920);
        let entered = add(0x733, right, 2880);
        jwm.state.monitors[left].set_selected_client_for_current_tag(Some(here));
        jwm.state.monitors[right].set_selected_client_for_current_tag(Some(last));
        jwm.state.monitor_stack[right].retain(|&key| key != last);
        jwm.state.monitor_stack[right].insert(0, last);
        jwm.state.sel_mon = Some(left);
        jwm.state.motion_mon = Some(left);
        jwm.state.clients[last].state.is_urgent = true;
        (jwm, backend, right, last, entered)
    }

    #[test]
    fn first_motion_on_the_selected_monitor_preserves_keyboard_focus() {
        for window in [None, Some(WindowId::from_raw(0x731))] {
            let (mut jwm, mut backend, _, _, _) = motion_crossing_fixture();
            let selected = jwm.get_selected_client_key();
            jwm.state.motion_mon = None;
            backend.focus_requests.clear();
            jwm.on_motion_notify_internal(&mut backend, window, 100, 100, 0)
                .unwrap();
            assert_eq!(jwm.state.motion_mon, jwm.state.sel_mon);
            assert_eq!(jwm.get_selected_client_key(), selected);
            assert!(backend.focus_requests.is_empty());
        }
    }

    #[test]
    fn motion_onto_a_window_of_another_monitor_focuses_it_directly() {
        // On Wayland, and on X11 when the window does not take motion itself,
        // the motion reaches JWM before the enter does.
        let (mut jwm, mut backend, right, last, entered) = motion_crossing_fixture();
        jwm.on_motion_notify_internal(&mut backend, Some(WindowId::from_raw(0x733)), 3000, 100, 0)
            .unwrap();
        assert_eq!(jwm.state.sel_mon, Some(right));
        assert_eq!(jwm.get_selected_client_key(), Some(entered));
        assert!(
            jwm.state.clients[last].state.is_urgent,
            "the right monitor's last window never had focus"
        );
        // The enter that follows changes nothing.
        jwm.handle_regular_enter_generic(&mut backend, WindowId::from_raw(0x733))
            .unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(entered));
        assert!(jwm.state.clients[last].state.is_urgent);
    }

    #[test]
    fn motion_onto_empty_space_of_another_monitor_selects_its_last_window() {
        let (mut jwm, mut backend, right, last, _) = motion_crossing_fixture();
        jwm.on_motion_notify_internal(&mut backend, None, 3000, 100, 0)
            .unwrap();
        assert_eq!(jwm.state.sel_mon, Some(right));
        assert_eq!(jwm.get_selected_client_key(), Some(last));
    }

    #[test]
    fn explicit_restore_focus_ignores_stale_peer_enter_then_reenables_pointer_focus() {
        let mut jwm = empty_jwm();
        jwm.add_monitor(output(1, 0));
        let monitor = jwm.state.monitor_order[0];
        let peer_window = WindowId::from_raw(0x711);
        let target_window = WindowId::from_raw(0x712);

        let mut peer = WMClient::new(peer_window);
        peer.mon = Some(monitor);
        peer.state.tags = 1;
        peer.geometry.x = 0;
        peer.geometry.y = 0;
        peer.geometry.w = 500;
        peer.geometry.h = 700;
        let peer_key = jwm.insert_client(peer);
        jwm.attach_to_monitor(peer_key, monitor);

        let mut target = WMClient::new(target_window);
        target.mon = Some(monitor);
        target.state.tags = 1;
        target.geometry.x = 500;
        target.geometry.y = 0;
        target.geometry.w = 700;
        target.geometry.h = 700;
        let target_key = jwm.insert_client(target);
        jwm.attach_to_monitor(target_key, monitor);
        jwm.state.monitors[monitor].set_selected_client_for_current_tag(Some(target_key));

        let mut backend = ScratchpadBackend::new();
        assert!(
            jwm.set_client_minimized(&mut backend, target_key, true)
                .unwrap()
        );
        assert_eq!(jwm.get_selected_client_key(), Some(peer_key));
        assert!(jwm.reveal_and_focus(&mut backend, target_window).unwrap());
        assert_eq!(jwm.get_selected_client_key(), Some(target_key));

        // This represents the delayed Normal EnterNotify generated by the
        // restore arrange/map sequence, not fresh pointer motion.
        jwm.handle_regular_enter_generic(&mut backend, peer_window)
            .unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(target_key));

        // Once the bounded guard expires, genuine focus-follows-mouse input
        // retains its normal behavior.
        jwm.suppress_mouse_focus_until = Some(Instant::now() - Duration::from_millis(1));
        jwm.handle_regular_enter_generic(&mut backend, peer_window)
            .unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(peer_key));
    }

    #[test]
    fn toggle_restores_a_parked_minimized_scratchpad_once_without_appear_animation() {
        let (mut jwm, scratchpad, window, target) = jwm_with_cross_monitor_scratchpad(true);
        let mut backend = ScratchpadBackend::new();
        let source = jwm.state.monitor_order[0];
        let area = jwm.monitor_work_area(target).unwrap();
        let expected_width = area.w.saturating_mul(4) / 5;
        let expected_height = area.h.saturating_mul(4) / 5;

        jwm.togglescratchpad(&mut backend, &WMArgEnum::StringVec(vec!["term".to_owned()]))
            .unwrap();

        let client = &jwm.state.clients[scratchpad];
        assert_eq!(client.mon, Some(target));
        assert_eq!(client.state.tags, 0b10);
        assert!(!client.state.is_hidden);
        assert_eq!(client.state.minimized_order, 0);
        assert_eq!(jwm.state.monitors[target].sel, Some(scratchpad));
        assert!(!jwm.state.monitor_clients[source].contains(&scratchpad));
        assert!(jwm.state.monitor_clients[target].contains(&scratchpad));
        assert_eq!(
            (
                client.geometry.x,
                client.geometry.y,
                client.geometry.w,
                client.geometry.h
            ),
            (
                area.x + (area.w - expected_width) / 2,
                area.y + (area.h - expected_height) / 2,
                expected_width,
                expected_height,
            )
        );
        assert_eq!(
            backend
                .minimized
                .iter()
                .filter(|&&(candidate, minimized)| candidate == window && !minimized)
                .count(),
            1,
            "the shared minimized transition must own the restore"
        );
        assert_eq!(backend.focused, vec![Some(window)]);
        assert!(
            jwm.animations
                .active
                .get(&scratchpad)
                .is_none_or(|animation| animation.kind != AnimationKind::Appear),
            "reverse Genie must not be combined with scratchpad Appear"
        );
    }

    #[test]
    fn restore_preserves_current_layout_and_client_placement_across_tags_and_monitors() {
        for floating in [false, true] {
            let mut jwm = empty_jwm();
            jwm.add_monitor(output(1, 0));
            jwm.add_monitor(output(2, 1200));
            let source = jwm.state.monitor_order[0];
            let target = jwm.state.monitor_order[1];
            jwm.state.sel_mon = Some(target);
            let mut backend = ScratchpadBackend::new();
            jwm.view(&mut backend, &WMArgEnum::UInt(2)).unwrap();
            let mut clients = Vec::new();
            for raw in [0x731, 0x732] {
                let mut client = WMClient::new(WindowId::from_raw(raw));
                client.mon = Some(target);
                client.state.tags = 2;
                client.state.is_floating = floating;
                client.size_hints.hints_valid = true;
                client.geometry.x = 1300;
                client.geometry.y = 100;
                client.geometry.w = 500;
                client.geometry.h = 360;
                let key = jwm.insert_client(client);
                jwm.attach_to_monitor(key, target);
                clients.push(key);
            }
            let key = clients[0];
            jwm.focus(&mut backend, Some(key)).unwrap();
            jwm.arrange(&mut backend, Some(target));
            let geometry = |jwm: &Jwm| {
                let g = &jwm.state.clients[key].geometry;
                Rect::new(g.x, g.y, g.w, g.h)
            };
            let before = geometry(&jwm);
            let order = jwm.state.monitor_clients[target].clone();
            jwm.set_client_minimized(&mut backend, key, true).unwrap();
            // Changes made while hidden belong to the workspace, not the
            // minimized window. Restoring must not undo them for its peers.
            jwm.state.monitors[target].lt = std::rc::Rc::new(crate::core::layout::LayoutEnum::TILE);
            if let Some(p) = jwm.state.monitors[target].pertag.as_mut() {
                p.lts[2] = std::rc::Rc::new(crate::core::layout::LayoutEnum::TILE);
            }
            jwm.state.monitors[target].layout.m_fact = 0.73;
            jwm.state.monitors[target].update_current_tag_layout_params();
            let layout = jwm.state.monitors[target].layout.clone();
            jwm.view(&mut backend, &WMArgEnum::UInt(4)).unwrap();
            jwm.switch_to_monitor(&mut backend, source).unwrap();
            let source_state = jwm.state.monitors[source].clone();
            let win = jwm.state.clients[key].win;
            assert!(jwm.reveal_and_focus(&mut backend, win).unwrap());
            assert_eq!(jwm.state.sel_mon, Some(target));
            assert_eq!(jwm.get_selected_client_key(), Some(key));
            assert_eq!(jwm.state.clients[key].mon, Some(target));
            assert_eq!(jwm.state.clients[key].state.tags, 2);
            assert_eq!(jwm.state.clients[key].state.is_floating, floating);
            assert!(!jwm.state.clients[key].state.is_hidden);
            assert_eq!(jwm.state.monitors[target].get_active_tags(), 2);
            assert_eq!(jwm.state.monitors[target].layout, layout);
            assert_eq!(
                *jwm.state.monitors[target].lt,
                crate::core::layout::LayoutEnum::TILE
            );
            assert_eq!(jwm.state.monitor_clients[target], order);
            assert_eq!(jwm.state.monitors[source], source_state);
            if floating {
                assert_eq!(geometry(&jwm), before);
            } else {
                // The result must already be the current layout's geometry,
                // not a one-frame replay of the old window rectangle.
                let restored = geometry(&jwm);
                jwm.arrange(&mut backend, Some(target));
                assert_eq!(geometry(&jwm), restored);
                assert_ne!(restored, before);
            }
        }
    }

    #[test]
    fn failed_cross_monitor_restore_returns_to_the_original_monitor_and_tag() {
        let mut jwm = empty_jwm();
        jwm.add_monitor(output(1, 0));
        jwm.add_monitor(output(2, 1200));
        let source = jwm.state.monitor_order[0];
        let target = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(source);

        let source_window = WindowId::from_raw(0x710);
        let mut source_client = WMClient::new(source_window);
        source_client.mon = Some(source);
        source_client.state.tags = jwm.state.monitors[source].get_active_tags();
        source_client.geometry.x = 100;
        source_client.geometry.y = 100;
        source_client.geometry.w = 600;
        source_client.geometry.h = 420;
        let source_client = jwm.insert_client(source_client);
        jwm.attach_to_monitor(source_client, source);
        jwm.state.monitors[source].set_selected_client_for_current_tag(Some(source_client));

        let sticky_window = WindowId::from_raw(0x711);
        let mut sticky = WMClient::new(sticky_window);
        sticky.mon = Some(target);
        sticky.state.tags = jwm.state.monitors[target].get_active_tags();
        sticky.state.is_sticky = true;
        sticky.geometry.x = 1300;
        sticky.geometry.y = 100;
        sticky.geometry.w = 500;
        sticky.geometry.h = 360;
        let sticky = jwm.insert_client(sticky);
        jwm.attach_to_monitor(sticky, target);
        jwm.state.monitors[target].set_selected_client_for_current_tag(Some(sticky));

        let target_window = WindowId::from_raw(0x712);
        let restore_rect = Rect::new(1420, 160, 680, 500);
        let mut target_client = WMClient::new(target_window);
        target_client.mon = Some(target);
        target_client.state.tags = 0b10;
        target_client.state.is_floating = true;
        target_client.state.is_hidden = true;
        target_client.state.minimized_order = 41;
        target_client.geometry.x = -900;
        target_client.geometry.y = restore_rect.y;
        target_client.geometry.w = restore_rect.w;
        target_client.geometry.h = restore_rect.h;
        target_client.geometry.hidden_x = Some(-900);
        target_client.geometry.hidden_restore_rect = Some(restore_rect);
        let target_client = jwm.insert_client(target_client);
        jwm.attach_to_monitor(target_client, target);

        let target_state = jwm.state.monitors[target].clone();
        let target_stack = jwm.state.monitor_stack[target].clone();
        let sticky_tags = jwm.state.clients[sticky].state.tags;
        let mut backend = ScratchpadBackend::new();
        backend.fail_focus_for = Some(target_window);

        assert!(jwm.reveal_and_focus(&mut backend, target_window).is_err());
        assert_eq!(jwm.state.sel_mon, Some(source));
        assert_eq!(jwm.get_selected_client_key(), Some(source_client));
        assert_eq!(jwm.state.monitors[target], target_state);
        assert_eq!(jwm.state.monitor_stack[target], target_stack);
        assert_eq!(jwm.state.clients[sticky].state.tags, sticky_tags);
        let client = &jwm.state.clients[target_client];
        assert!(client.state.is_hidden);
        assert_eq!(client.state.minimized_order, 41);
        assert_eq!(client.geometry.hidden_restore_rect, Some(restore_rect));
        assert_eq!(backend.focused.last(), Some(&Some(source_window)));
        assert!(
            backend
                .minimized
                .iter()
                .all(|&(window, minimized)| window != target_window || minimized),
            "failed navigation must not release the retained Dock visual"
        );
    }

    #[test]
    fn failed_cross_monitor_restore_preserves_active_resize_on_both_monitors() {
        let mut jwm = empty_jwm();
        jwm.add_monitor(output(1, 0));
        jwm.add_monitor(output(2, 1200));
        let source = jwm.state.monitor_order[0];
        let target = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(source);

        let source_window = WindowId::from_raw(0x710);
        let mut source_client = WMClient::new(source_window);
        source_client.mon = Some(source);
        source_client.state.tags = jwm.state.monitors[source].get_active_tags();
        source_client.geometry.x = 100;
        source_client.geometry.y = 100;
        source_client.geometry.w = 600;
        source_client.geometry.h = 420;
        let source_client = jwm.insert_client(source_client);
        jwm.attach_to_monitor(source_client, source);
        jwm.state.monitors[source].set_selected_client_for_current_tag(Some(source_client));

        let sticky_window = WindowId::from_raw(0x711);
        let mut sticky = WMClient::new(sticky_window);
        sticky.mon = Some(target);
        sticky.state.tags = jwm.state.monitors[target].get_active_tags();
        sticky.state.is_sticky = true;
        sticky.geometry.x = 1300;
        sticky.geometry.y = 100;
        sticky.geometry.w = 500;
        sticky.geometry.h = 360;
        let sticky = jwm.insert_client(sticky);
        jwm.attach_to_monitor(sticky, target);
        jwm.state.monitors[target].set_selected_client_for_current_tag(Some(sticky));

        let target_window = WindowId::from_raw(0x712);
        let restore_rect = Rect::new(1420, 160, 680, 500);
        let mut target_client = WMClient::new(target_window);
        target_client.mon = Some(target);
        target_client.state.tags = 0b10;
        target_client.state.is_floating = true;
        target_client.state.is_hidden = true;
        target_client.state.minimized_order = 41;
        target_client.geometry.x = -900;
        target_client.geometry.y = restore_rect.y;
        target_client.geometry.w = restore_rect.w;
        target_client.geometry.h = restore_rect.h;
        target_client.geometry.hidden_x = Some(-900);
        target_client.geometry.hidden_restore_rect = Some(restore_rect);
        let target_client = jwm.insert_client(target_client);
        jwm.attach_to_monitor(target_client, target);

        // Prime actual resize intentions on both independent contexts before
        // attempting the failing reveal. Ordinary empty-state rollback remains
        // covered by the original test, whose full equality is unchanged.
        for monitor in [source, target] {
            jwm.state.monitors[monitor].lt =
                std::rc::Rc::new(crate::core::layout::LayoutEnum::TILE);
        }
        for key in [source_client, sticky] {
            jwm.state.clients[key].size_hints.hints_valid = true;
        }
        let mut backend = ScratchpadBackend::new();
        jwm.state.sel_mon = Some(target);
        jwm.resize_horizontal(&mut backend, &crate::jwm::types::WMArgEnum::Float(-0.15))
            .unwrap();
        jwm.resize_vertical(&mut backend, &crate::jwm::types::WMArgEnum::Float(-0.10))
            .unwrap();
        jwm.state.sel_mon = Some(source);
        jwm.resize_horizontal(&mut backend, &crate::jwm::types::WMArgEnum::Float(-0.20))
            .unwrap();
        jwm.resize_vertical(&mut backend, &crate::jwm::types::WMArgEnum::Float(-0.05))
            .unwrap();
        for monitor in [source, target] {
            jwm.arrange(&mut backend, Some(monitor));
            let scope = jwm.layout_resize_scope(monitor).unwrap();
            let context = &jwm.state.monitors[monitor].layout_resizes[&scope];
            assert!(
                context.intent.is_some(),
                "test requires an active resize on both monitors"
            );
            assert!(!context.preparing);
            assert!(context.drag_snapshot.is_none());
        }
        let live_geometry = |jwm: &Jwm, key: ClientKey| {
            let g = &jwm.state.clients[key].geometry;
            (Rect::new(g.x, g.y, g.w, g.h), g.border_w)
        };
        let source_geometry = live_geometry(&jwm, source_client);
        let target_geometry = live_geometry(&jwm, sticky);
        let source_state = jwm.state.monitors[source].clone();
        let target_state = jwm.state.monitors[target].clone();
        let target_stack = jwm.state.monitor_stack[target].clone();
        let sticky_tags = jwm.state.clients[sticky].state.tags;
        backend.fail_focus_for = Some(target_window);

        assert!(jwm.reveal_and_focus(&mut backend, target_window).is_err());
        assert_eq!(jwm.state.sel_mon, Some(source));
        assert_eq!(jwm.get_selected_client_key(), Some(source_client));
        assert_eq!(jwm.state.monitors[source], source_state);
        assert_eq!(jwm.state.monitors[target], target_state);
        assert_eq!(live_geometry(&jwm, source_client), source_geometry);
        assert_eq!(live_geometry(&jwm, sticky), target_geometry);
        assert_eq!(jwm.state.monitor_stack[target], target_stack);
        assert_eq!(jwm.state.clients[sticky].state.tags, sticky_tags);
        let client = &jwm.state.clients[target_client];
        assert!(client.state.is_hidden);
        assert_eq!(client.state.minimized_order, 41);
        assert_eq!(client.geometry.hidden_restore_rect, Some(restore_rect));
        assert_eq!(backend.focused.last(), Some(&Some(source_window)));
        assert!(
            backend
                .minimized
                .iter()
                .all(|&(window, minimized)| window != target_window || minimized),
            "failed navigation must not release the retained Dock visual"
        );
        // Re-applying layouts after rollback must not create empty caches,
        // discard active anchors, or gradually change the restored geometry.
        for _ in 0..10 {
            jwm.arrange(&mut backend, Some(source));
            jwm.arrange(&mut backend, Some(target));
            assert_eq!(jwm.state.monitors[source], source_state);
            assert_eq!(jwm.state.monitors[target], target_state);
            assert_eq!(live_geometry(&jwm, source_client), source_geometry);
            assert_eq!(live_geometry(&jwm, sticky), target_geometry);
        }
    }

    #[test]
    fn failed_minimized_scratchpad_restore_keeps_its_committed_target_ownership() {
        let (mut jwm, scratchpad, window, target) = jwm_with_cross_monitor_scratchpad(true);
        let source = jwm.state.monitor_order[0];
        let current = jwm
            .get_selected_client_key()
            .expect("current target client");
        let target_num = jwm.state.monitors[target].num;
        let target_shelf = crate::backend::api::CompositorRect::new(1500.0, 32.0, 320.0, 80.0);
        jwm.minimized_dock_shelves.insert(target_num, target_shelf);
        let mut backend = ScratchpadBackend::new();
        backend.fail_focus_for = Some(window);

        assert!(jwm.reveal_and_focus(&mut backend, window).is_err());

        let client = &jwm.state.clients[scratchpad];
        assert!(client.state.is_hidden);
        assert_eq!(client.state.minimized_order, 9);
        assert_eq!(client.mon, Some(target));
        assert_eq!(client.state.tags, 0b10);
        assert!(client.geometry.hidden_restore_rect.is_some());
        assert!(!jwm.state.monitor_clients[source].contains(&scratchpad));
        assert!(jwm.state.monitor_clients[target].contains(&scratchpad));
        assert_eq!(jwm.state.sel_mon, Some(target));
        assert_eq!(jwm.get_selected_client_key(), Some(current));
        assert_eq!(
            backend.dock_targets.last(),
            Some(&(window, Some(target_shelf))),
            "failed restore must keep the migrated Dock target owned by the target bar"
        );
        assert!(
            backend
                .minimized
                .iter()
                .all(|&(candidate, minimized)| candidate != window || minimized)
        );
    }

    #[test]
    fn failed_ineligible_scratchpad_restore_never_creates_a_target_bar_ghost() {
        let (mut jwm, scratchpad, window, target) = jwm_with_cross_monitor_scratchpad(true);
        jwm.state.clients[scratchpad].state.skip_taskbar = true;
        let target_num = jwm.state.monitors[target].num;
        jwm.minimized_dock_shelves.insert(
            target_num,
            crate::backend::api::CompositorRect::new(1500.0, 32.0, 320.0, 80.0),
        );
        let mut backend = ScratchpadBackend::new();
        backend.fail_focus_for = Some(window);

        assert!(jwm.reveal_and_focus(&mut backend, window).is_err());

        let client = &jwm.state.clients[scratchpad];
        assert!(client.state.is_hidden);
        assert!(client.state.skip_taskbar);
        assert_eq!(client.mon, Some(target));
        assert!(
            backend
                .dock_targets
                .iter()
                .filter(|(candidate, _)| *candidate == window)
                .all(|(_, target)| target.is_none()),
            "a Dock-ineligible scratchpad must remain targetless when its cross-monitor restore rolls back: {:?}",
            backend.dock_targets
        );
    }
}

#[cfg(test)]
mod focus_marker_tests {
    #[test]
    fn the_focus_marker_stays_below_the_default_log_level() {
        // `focus` runs on every pointer crossing, tag switch and arrange; a
        // bare marker at `info` is a write(2) into the journal for each. The
        // named `[focus_window]`/`[focus_tab]` lines carry an argument and
        // fire per user action, so only this function is pinned. The needle
        // is assembled at runtime and the haystack is one function body.
        const SOURCE: &str = include_str!("focus_manager.rs");
        let body = SOURCE
            .split_once("fn focus(")
            .expect("focus")
            .1
            .split_once("#[cfg(test)]")
            .expect("the test module")
            .0;
        let needle = format!("{}!(", "info");
        assert!(
            !body.contains(&needle),
            "focus regained an info-level marker line"
        );
    }
}
