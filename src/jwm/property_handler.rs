//! 窗口属性处理模块
//!
//! 这个模块包含所有窗口属性变化的处理函数

use crate::backend::api::{AllowedAction, Backend};
use crate::backend::common_define::WindowId;
use crate::config::CONFIG;
use crate::core::models::ClientKey;
use crate::jwm::Jwm;
use crate::jwm::rules::RuleMatcher;
use crate::jwm::types::STEXT_MAX_LEN;
use log::debug;

/// Presence controls decoration ownership, while the actual insets control
/// backdrop blur. A deleted property must clear even a retained visual.
pub(super) fn refresh_gtk_frame_extents(backend: &mut dyn Backend, win: WindowId) -> bool {
    let extents = backend.property_ops().get_gtk_frame_extents(win);
    let [left, right, top, bottom] = extents.unwrap_or_default();
    backend.compositor_set_frame_extents(win, left, right, top, bottom);
    extents.is_some()
}

/// `_NET_WM_ALLOWED_ACTIONS` for a managed client. Fixed-size clients omit
/// Resize, MaximizeHorz and MaximizeVert; everyone else gets the previous
/// static list in its previous order.
pub(crate) fn allowed_actions_for(is_fixed: bool) -> Vec<AllowedAction> {
    const ALL: [AllowedAction; 10] = [
        AllowedAction::Move,
        AllowedAction::Resize,
        AllowedAction::Minimize,
        AllowedAction::MaximizeHorz,
        AllowedAction::MaximizeVert,
        AllowedAction::Fullscreen,
        AllowedAction::Close,
        AllowedAction::Stick,
        AllowedAction::Above,
        AllowedAction::Below,
    ];
    ALL.into_iter()
        .filter(|action| {
            // A min == max client cannot change size, and the maximize
            // policy refuses it, so pagers must not offer either.
            !is_fixed
                || !matches!(
                    action,
                    AllowedAction::Resize
                        | AllowedAction::MaximizeHorz
                        | AllowedAction::MaximizeVert
                )
        })
        .collect()
}

impl Jwm {
    /// 处理窗口 transient_for 属性变化
    ///
    /// 如果窗口设置了 transient_for 属性（对话框、弹出窗口等），
    /// 自动将其切换为浮动状态
    pub(crate) fn handle_transient_for_change(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // info!("[handle_transient_for_change]");
        let (is_floating, win, client_name) =
            if let Some(client) = self.state.clients.get(client_key) {
                (client.state.is_floating, client.win, client.name.clone())
            } else {
                return Ok(());
            };

        if !is_floating {
            let transient_for = self.get_transient_for(backend, win);
            if let Some(parent_window) = transient_for {
                if self.wintoclient(parent_window).is_some() {
                    if let Some(client) = self.state.clients.get_mut(client_key) {
                        client.state.is_floating = true;
                    }

                    self.reorder_client_in_monitor_groups(client_key);

                    debug!(
                        "Window '{}' became floating due to transient_for: {:?}",
                        client_name, parent_window
                    );

                    let mon_key = self.state.clients.get(client_key).and_then(|c| c.mon);
                    self.arrange(backend, mon_key);
                    if let Some(mk) = mon_key {
                        self.broadcast_monitor_bar_ipc(backend, mk);
                    }
                    if self
                        .state
                        .clients
                        .get(client_key)
                        .is_some_and(|client| client.state.is_hidden)
                        && let Err(error) =
                            self.persist_minimized_restore_state(backend, client_key)
                    {
                        // The floating transition is already authoritative in
                        // memory. Keep it and make a later seamless-restart
                        // refresh retry the private property rather than
                        // restoring this dialog as tiled from stale V1 data.
                        log::warn!(
                            "could not refresh minimized restore state after transient change for {win:?}: {error}"
                        );
                    }
                }
            }
        }
        Ok(())
    }

    /// 处理窗口 normal hints（尺寸提示）属性变化
    ///
    /// 标记尺寸提示缓存为无效，下次使用时重新获取
    pub(crate) fn handle_normal_hints_change(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if let Some(client) = self.state.clients.get_mut(client_key) {
            client.size_hints.hints_valid = false;
        }
        self.updatesizehints(backend, client_key)?;
        self.sync_allowed_actions(backend, client_key);
        Ok(())
    }

    /// 处理窗口 WM hints 属性变化
    ///
    /// 包括紧急状态（urgent）、输入模式等
    pub(crate) fn handle_wm_hints_change(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.updatewmhints(backend, client_key);
        self.mark_bar_update_needed_if_visible(None);

        if let Some(client) = self.state.clients.get(client_key) {
            debug!("WM hints updated for window {:?}", client.win);
        }
        Ok(())
    }

    /// 更新窗口标题并广播 IPC 事件
    pub(crate) fn updatetitle_by_key(&mut self, backend: &mut dyn Backend, client_key: ClientKey) {
        let win = if let Some(client) = self.state.clients.get(client_key) {
            client.win
        } else {
            return;
        };
        let new_title = self.fetch_window_title(backend, win);
        let status_bar_name = CONFIG.load().status_bar_name().to_string();
        let previous_is_status_bar = self
            .state
            .clients
            .get(client_key)
            .is_some_and(|client| client.is_status_bar(&status_bar_name));
        let previous_mon = self
            .state
            .clients
            .get(client_key)
            .and_then(|client| client.mon);
        let title_for_event;
        if let Some(client) = self.state.clients.get_mut(client_key) {
            if client.name == new_title {
                return;
            }
            client.name = new_title;
            title_for_event = client.name.clone();
            debug!("Updated title for window {:?}: '{}'", win, client.name);
        } else {
            return;
        }
        let is_status_bar = self
            .state
            .clients
            .get(client_key)
            .is_some_and(|client| client.is_status_bar(&status_bar_name));
        if previous_is_status_bar != is_status_bar {
            if let Some(mk) = previous_mon {
                self.broadcast_monitor_bar_ipc(backend, mk);
            }
        }
        self.refresh_launcher_window_location(client_key);
        if self.features.system_ui.tags_overview().is_some_and(|grid| {
            grid.workspace_query()
                .is_some_and(|query| !query.trim().is_empty())
                && grid.client_keys.get(&win.raw()) == Some(&client_key)
        }) {
            self.refresh_tags_overview();
        }
        // Dedicated title topic for lightweight subscribers; full WindowInfo
        // on window/state so get_windows polls are not required after a rename.
        self.broadcast_ipc_event(
            "window/title",
            serde_json::json!({
                "id": win.raw(), "name": title_for_event,
            }),
        );
        self.broadcast_window_state_ipc(backend, client_key);
    }

    /// 截断字符串到指定字符数
    ///
    /// 用于限制窗口标题长度，避免过长的标题占用过多资源
    fn truncate_chars(input: String, max_chars: usize) -> String {
        if input.is_empty() {
            return input;
        }
        let mut count = 0usize;
        let mut truncate_at = input.len();
        for (idx, _) in input.char_indices() {
            if count >= max_chars {
                truncate_at = idx;
                break;
            }
            count += 1;
        }
        let mut s = input;
        s.truncate(truncate_at);
        s
    }

    /// 从窗口获取标题文本
    pub(crate) fn fetch_window_title(
        &mut self,
        backend: &mut dyn Backend,
        window: WindowId,
    ) -> String {
        let title = backend.property_ops().get_title(window);
        Self::truncate_chars(title, STEXT_MAX_LEN)
    }

    /// 处理窗口标题属性变化
    ///
    /// 更新标题并在需要时刷新状态栏
    pub(crate) fn handle_title_change(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.updatetitle_by_key(backend, client_key);

        let should_update_bar = self.is_client_selected(client_key)
            || self
                .state
                .clients
                .get(client_key)
                .is_some_and(|client| client.state.is_hidden);

        if should_update_bar {
            let monitor_id = self
                .state
                .clients
                .get(client_key)
                .and_then(|client| client.mon)
                .and_then(|mon_key| self.state.monitors.get(mon_key))
                .map(|monitor| monitor.num);

            if let Some(id) = monitor_id {
                self.mark_bar_update_needed_if_visible(Some(id));

                if let Some(client) = self.state.clients.get(client_key) {
                    debug!(
                        "Title updated for selected/minimized window {:?}, updating status bar",
                        client.win
                    );
                }
            }
        }
        Ok(())
    }

    /// 处理窗口类型（_NET_WM_WINDOW_TYPE）属性变化
    pub(crate) fn handle_window_type_change(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let was_dock_eligible = self
            .state
            .clients
            .get(client_key)
            .is_some_and(super::statusbar::StatusBarBuilder::is_minimized_dock_eligible);
        let previous_layer = self
            .state
            .clients
            .get(client_key)
            .and_then(|c| c.state.dock_layer_info);
        self.updatewindowtype(backend, client_key);
        self.reconcile_minimized_dock_eligibility(backend, client_key, was_dock_eligible);

        if self
            .state
            .clients
            .get(client_key)
            .is_some_and(|client| client.state.is_hidden)
            && let Err(error) = self.persist_minimized_restore_state(backend, client_key)
        {
            // Window type can change floating/tags without changing Dock
            // eligibility. Persist those semantic fields even when the
            // eligibility reconciler correctly has no visual work to do.
            log::warn!(
                "could not refresh minimized restore state after window type change: {error}"
            );
        }

        // Window-type changes can transfer frame ownership too (notably
        // Normal <-> Dock/Desktop and late popup classification). Converge the
        // native border in the same event instead of leaving the previous
        // type's server border installed until an unrelated focus/layout pass.
        self.reconcile_client_decoration_hints(backend, client_key)?;

        // A layer may change its exclusive zone or edge without changing
        // the buffer size or its rectangle. No ConfigureNotify follows.
        if let Some(client) = self.state.clients.get(client_key)
            && previous_layer != client.state.dock_layer_info
        {
            self.arrange(backend, client.mon);
        }

        if let Some(client) = self.state.clients.get(client_key) {
            debug!("Window type updated for window {:?}", client.win);
        }
        Ok(())
    }

    /// 处理窗口类名（WM_CLASS）属性变化
    pub(crate) fn handle_class_change(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let win = self
            .state
            .clients
            .get(client_key)
            .map(|c| c.win)
            .ok_or("Client not found")?;

        let (inst, cls) = backend.property_ops().get_class(win);
        // PropertyOps cannot currently distinguish a deleted WM_CLASS from a
        // transient GetProperty failure. Preserve the last known identity in
        // that ambiguous case instead of making the focused icon flicker.
        if inst.is_empty() && cls.is_empty() {
            return Ok(());
        }
        let status_bar_name = CONFIG.load().status_bar_name().to_string();
        let previous_is_status_bar = self
            .state
            .clients
            .get(client_key)
            .is_some_and(|client| client.is_status_bar(&status_bar_name));
        let previous_mon = self
            .state
            .clients
            .get(client_key)
            .and_then(|client| client.mon);
        let changed = self
            .state
            .clients
            .get_mut(client_key)
            .is_some_and(|client| {
                let instance_changed = !inst.is_empty() && client.instance != inst;
                let class_changed = !cls.is_empty() && client.class != cls;
                if !instance_changed && !class_changed {
                    return false;
                }
                if instance_changed {
                    client.instance = inst;
                }
                if class_changed {
                    client.class = cls;
                }
                true
            });
        if !changed {
            return Ok(());
        }

        self.refresh_launcher_window_location(client_key);
        // A late WM_CLASS may supply or replace a workspace's application
        // label without changing window geometry or triggering an arrange.
        self.refresh_tags_overview();
        // A selected client's title icon and a hidden client's Dock identity
        // both derive from this field. Toolkits may publish WM_CLASS after
        // mapping, so refresh either projection immediately rather than
        // waiting for an unrelated title/focus event.
        let should_update_bar = self.is_client_selected(client_key)
            || self
                .state
                .clients
                .get(client_key)
                .is_some_and(|client| client.state.is_hidden);
        let monitor_id = self
            .state
            .clients
            .get(client_key)
            .filter(|_| should_update_bar)
            .and_then(|client| client.mon)
            .and_then(|mon_key| self.state.monitors.get(mon_key))
            .map(|monitor| monitor.num);
        if monitor_id.is_some() {
            self.mark_bar_update_needed_if_visible(monitor_id);
        }
        let is_status_bar = self
            .state
            .clients
            .get(client_key)
            .is_some_and(|client| client.is_status_bar(&status_bar_name));
        if previous_is_status_bar != is_status_bar {
            if let Some(mk) = previous_mon {
                self.broadcast_monitor_bar_ipc(backend, mk);
            }
        }
        self.broadcast_window_state_ipc(backend, client_key);
        Ok(())
    }

    pub(crate) fn handle_motif_hints_change(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.reconcile_client_decoration_hints(backend, client_key)
    }

    pub(crate) fn handle_gtk_frame_extents_change(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.reconcile_client_decoration_hints(backend, client_key)
    }

    /// Recompute client-side decoration ownership from both X11 hint sources.
    /// Either property can be deleted while the other remains, so handling
    /// them independently leaves stale borderless state forever. Apply the
    /// result to the real X border immediately; in native mode there is no
    /// compositor frame that could hide a one-event delay.
    fn reconcile_client_decoration_hints(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let win = self
            .state
            .clients
            .get(client_key)
            .map(|c| c.win)
            .ok_or("Client not found")?;

        let motif_borderless = backend
            .property_ops()
            .get_motif_hints(win)
            .is_some_and(|motif| motif.decorations_none());
        let gtk_client_frame = refresh_gtk_frame_extents(backend, win);
        let hinted_borderless = motif_borderless || gtk_client_frame;
        let window_types = backend.property_ops().get_window_types(win);
        let popup_like = RuleMatcher::types_are_popup_like(&window_types);
        let structural_borderless = RuleMatcher::is_structurally_borderless(&window_types);
        let configured_border = CONFIG.load().border_px() as i32;
        let (monitor, is_fullscreen) = self
            .state
            .clients
            .get(client_key)
            .map(|client| (client.mon, client.state.is_fullscreen))
            .ok_or("Client not found")?;
        let desired_return_border = if hinted_borderless || structural_borderless || popup_like {
            0
        } else {
            configured_border
        };

        let changed = if let Some(client) = self.state.clients.get_mut(client_key) {
            let previous = (
                client.state.no_decorations,
                client.geometry.border_w,
                client.geometry.old_border_w,
            );
            client.state.no_decorations = hinted_borderless;
            if is_fullscreen {
                client.geometry.border_w = 0;
                client.geometry.old_border_w = desired_return_border;
            } else {
                client.geometry.border_w = desired_return_border;
            }
            previous
                != (
                    client.state.no_decorations,
                    client.geometry.border_w,
                    client.geometry.old_border_w,
                )
        } else {
            false
        };
        if !changed {
            return Ok(());
        }

        // Layout policy still owns the live width (CSD stays zero; smart
        // gaps do not drop the ring) before publishing native decoration.
        self.arrange(backend, monitor);
        let (border, focused) = self
            .state
            .clients
            .get(client_key)
            .map(|client| {
                (
                    client.geometry.border_w.max(0) as u32,
                    self.get_selected_client_key() == Some(client_key),
                )
            })
            .ok_or("Client not found")?;
        self.update_client_decoration(backend, client_key, focused)?;
        if let Err(error) = backend
            .property_ops()
            .set_frame_extents(win, border, border, border, border)
        {
            log::warn!("could not refresh frame extents for {win:?}: {error}");
        }
        backend.compositor_force_full_redraw();
        if let Some(mk) = monitor {
            self.broadcast_monitor_bar_ipc(backend, mk);
        }
        Ok(())
    }

    pub(crate) fn apply_motif_hints(&mut self, backend: &mut dyn Backend, client_key: ClientKey) {
        let win = match self.state.clients.get(client_key) {
            Some(c) => c.win,
            None => return,
        };
        if let Some(motif) = backend.property_ops().get_motif_hints(win) {
            if let Some(client) = self.state.clients.get_mut(client_key) {
                if motif.decorations_none() {
                    client.state.no_decorations = true;
                    client.geometry.border_w = 0;
                }
            }
        }
    }

    pub(crate) fn apply_gtk_frame_extents(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) {
        let win = match self.state.clients.get(client_key) {
            Some(c) => c.win,
            None => return,
        };
        if refresh_gtk_frame_extents(backend, win) {
            if let Some(client) = self.state.clients.get_mut(client_key) {
                client.state.no_decorations = true;
                client.geometry.border_w = 0;
            }
        }
    }

    pub(crate) fn set_initial_frame_extents(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) {
        let (win, bw) = match self.state.clients.get(client_key) {
            Some(c) => (c.win, c.geometry.border_w),
            None => return,
        };
        let _ = backend
            .property_ops()
            .set_frame_extents(win, bw as u32, bw as u32, bw as u32, bw as u32);
    }

    pub(crate) fn set_initial_allowed_actions(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) {
        self.sync_allowed_actions(backend, client_key);
    }

    /// Rewrite `_NET_WM_ALLOWED_ACTIONS` from the client's current `is_fixed`
    /// state. Fixed-size clients must not advertise resize or maximize.
    pub(crate) fn sync_allowed_actions(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) {
        let (win, is_fixed) = match self.state.clients.get(client_key) {
            Some(c) => (c.win, c.state.is_fixed),
            None => return,
        };
        let actions = allowed_actions_for(is_fixed);
        let _ = backend.property_ops().set_allowed_actions(win, &actions);
    }

    pub(crate) fn read_sync_counter(&mut self, backend: &mut dyn Backend, client_key: ClientKey) {
        let win = match self.state.clients.get(client_key) {
            Some(c) => c.win,
            None => return,
        };
        if let Some(counter) = backend.property_ops().get_sync_counter(win) {
            if let Some(client) = self.state.clients.get_mut(client_key) {
                client.state.sync_counter = Some(counter);
                client.state.sync_value = 0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::allowed_actions_for;
    use crate::Jwm;
    use crate::backend::api::AllowedAction;

    #[test]
    fn late_class_change_refreshes_the_open_workspace_label() {
        use crate::backend::common_define::WindowId;
        use crate::core::models::WMClient;
        use crate::jwm::features::monitor_lock::test_support::LockSpyBackend;
        use crate::jwm::types::WMArgEnum;

        let mut backend = LockSpyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        jwm.state.sel_mon = Some(monitor);
        let mut client = WMClient::new(WindowId::from_raw(41));
        client.mon = Some(monitor);
        client.class = "Initial".into();
        client.state.tags = 1;
        client.geometry.w = 300;
        client.geometry.h = 200;
        let key = jwm.insert_client(client);
        jwm.attach_to_monitor(key, monitor);
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        let label = |jwm: &Jwm| {
            jwm.features.system_ui.tags_overview().unwrap().cells[0]
                .summary
                .application
                .clone()
        };
        assert_eq!(label(&jwm).as_deref(), Some("Initial"));
        jwm.handle_class_change(&mut backend, key).unwrap();
        assert_eq!(label(&jwm).as_deref(), Some("App"));
        assert!(jwm.system_ui_dirty);
    }

    #[test]
    fn normal_hints_change_refreshes_allowed_actions() {
        let source = include_str!("property_handler.rs");
        let body = source
            .split("fn handle_normal_hints_change")
            .nth(1)
            .and_then(|rest| rest.split("\n    /// 处理窗口 WM hints").next())
            .expect("handle_normal_hints_change body");
        assert!(
            body.contains("updatesizehints") && body.contains("sync_allowed_actions"),
            "WM_NORMAL_HINTS changes must refresh allowed actions"
        );
    }

    #[test]
    fn deleting_fixed_size_hints_refreshes_window_search_without_arming_a_replacement() {
        use crate::backend::common_define::WindowId;
        use crate::core::models::WMClient;
        use crate::jwm::features::monitor_lock::test_support::LockSpyBackend;
        use crate::jwm::features::system_ui::SystemUiState;
        use std::sync::Arc;

        let mut backend = LockSpyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        jwm.state.sel_mon = Some(monitor);
        let mut keys = Vec::new();
        for id in [41, 42] {
            let mut client = WMClient::new(WindowId::from_raw(id));
            client.mon = Some(monitor);
            client.name = format!("Fixed {id}");
            client.state.tags = 1;
            client.state.is_fixed = true;
            client.size_hints.hints_valid = true;
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, monitor);
            keys.push(key);
        }
        jwm.features.system_ui = SystemUiState::open_launcher_with_scenes(
            Arc::from([]),
            jwm.launcher_window_snapshot(),
            false,
            Vec::new(),
            Vec::new(),
            None,
        );
        for ch in "/is:fixed".chars() {
            jwm.features.system_ui.push_char(ch);
        }
        let selected = jwm.features.system_ui.selected_window().unwrap();
        let key = keys
            .into_iter()
            .find(|&key| jwm.state.clients[key].win.raw() == selected)
            .unwrap();

        // The dummy property service reports no WM_NORMAL_HINTS. Deletion
        // must clear the old fixed-size constraint and its search match.
        jwm.system_ui_dirty = false;
        jwm.handle_normal_hints_change(&mut backend, key).unwrap();
        assert!(!jwm.state.clients[key].state.is_fixed);
        assert!(jwm.system_ui_dirty);
        assert_eq!(jwm.features.system_ui.overlay_parts().items.len(), 1);
        assert_eq!(jwm.features.system_ui.selected_window(), None);
        jwm.features.system_ui.move_selection(1);
        assert!(jwm.features.system_ui.selected_window().is_some());
        assert_ne!(jwm.features.system_ui.selected_window(), Some(selected));

        jwm.system_ui_dirty = false;
        jwm.handle_normal_hints_change(&mut backend, key).unwrap();
        assert!(!jwm.system_ui_dirty);
    }

    #[test]
    fn fixed_size_clients_do_not_advertise_maximize_or_resize() {
        assert_eq!(
            allowed_actions_for(false),
            vec![
                AllowedAction::Move,
                AllowedAction::Resize,
                AllowedAction::Minimize,
                AllowedAction::MaximizeHorz,
                AllowedAction::MaximizeVert,
                AllowedAction::Fullscreen,
                AllowedAction::Close,
                AllowedAction::Stick,
                AllowedAction::Above,
                AllowedAction::Below,
            ]
        );
        assert_eq!(
            allowed_actions_for(true),
            vec![
                AllowedAction::Move,
                AllowedAction::Minimize,
                AllowedAction::Fullscreen,
                AllowedAction::Close,
                AllowedAction::Stick,
                AllowedAction::Above,
                AllowedAction::Below,
            ]
        );
    }

    #[test]
    fn truncate_empty_stays_empty() {
        assert_eq!(Jwm::truncate_chars(String::new(), 10), "");
    }

    #[test]
    fn truncate_shorter_than_limit_unchanged() {
        assert_eq!(Jwm::truncate_chars("hello".into(), 10), "hello");
    }

    #[test]
    fn truncate_exact_limit_unchanged() {
        assert_eq!(Jwm::truncate_chars("hello".into(), 5), "hello");
    }

    #[test]
    fn truncate_longer_than_limit_cuts_to_char_count() {
        assert_eq!(Jwm::truncate_chars("hello world".into(), 5), "hello");
    }

    #[test]
    fn truncate_zero_yields_empty() {
        assert_eq!(Jwm::truncate_chars("hello".into(), 0), "");
    }

    #[test]
    fn truncate_counts_chars_not_bytes_and_respects_boundaries() {
        // Each CJK char is 3 bytes; "中文标题测试" is 6 chars / 18 bytes.
        let s = "中文标题测试".to_string();
        // Limit by char count, never splitting a multi-byte char.
        let out = Jwm::truncate_chars(s, 3);
        assert_eq!(out, "中文标");
        assert_eq!(out.chars().count(), 3);
        assert_eq!(out.len(), 9); // 3 chars * 3 bytes
    }

    #[test]
    fn truncate_mixed_width_boundary_is_safe() {
        // Mix of 1-byte and multi-byte: "a→b" where → (U+2192) is 3 bytes.
        let out = Jwm::truncate_chars("a→b".to_string(), 2);
        assert_eq!(out, "a→");
        // Must remain valid UTF-8 (would panic on a mid-char truncate).
        assert!(std::str::from_utf8(out.as_bytes()).is_ok());
    }
}
