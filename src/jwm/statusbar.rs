//! 状态栏消息生成和标签状态计算
//!
//! 此模块负责生成发送给状态栏的消息，包括标签状态、
//! 窗口信息、监视器几何等。

use crate::config::CONFIG;
use crate::core::layout::LayoutEnum;
use crate::core::models::{ClientKey, MonitorKey, WMClient, WMMonitor};
use xbar_core::shared_structures::{
    MAX_MINIMIZED_WINDOWS, MINIMIZED_WINDOW_FLAG_PREVIEW_AVAILABLE, MINIMIZED_WINDOW_FLAG_URGENT,
    MinimizedWindowInfo, MonitorInfo, SharedMessage, TagStatus,
};

/// 状态栏消息构建器
pub struct StatusBarBuilder;

/// Owned by one bar process. The frontend knows the logical hit regions,
/// while only the WM knows the current global position of its surface.
#[derive(Default)]
pub(crate) struct TagTargets {
    width: u32,
    slots: [crate::core::types::Rect; xbar_core::shared_structures::MAX_TAGS],
}

impl TagTargets {
    pub(super) fn update(&mut self, command: &xbar_core::shared_structures::SharedCommand) {
        let index = command.parameter.trailing_zeros() as usize;
        if !command.parameter.is_power_of_two() || index >= self.slots.len() || command.flags == 0 {
            return;
        }
        if self.width != command.flags {
            self.slots.fill(Default::default());
            self.width = command.flags;
        }
        self.slots[index] = crate::core::types::Rect::new(
            command.anchor_x,
            command.anchor_y,
            i32::try_from(command.anchor_w).unwrap_or_default(),
            i32::try_from(command.anchor_h).unwrap_or_default(),
        );
    }

    pub(super) fn hit(
        &self,
        bar: crate::core::types::Rect,
        x: i32,
        y: i32,
    ) -> Option<(u32, crate::core::types::Rect)> {
        let x = x.checked_sub(bar.x)?;
        let y = y.checked_sub(bar.y)?;
        if bar.w <= 0
            || self.width != bar.w as u32
            || !(0..bar.w).contains(&x)
            || !(0..bar.h).contains(&y)
        {
            return None;
        }
        self.slots.iter().enumerate().find_map(|(index, r)| {
            let right = r.x.checked_add(r.w)?;
            let bottom = r.y.checked_add(r.h)?;
            if r.x < 0
                || r.y < 0
                || right > bar.w
                || bottom > bar.h
                || !(r.x..right).contains(&x)
                || !(r.y..bottom).contains(&y)
            {
                return None;
            }
            Some((
                1 << index,
                crate::core::types::Rect::new(
                    bar.x.checked_add(r.x)?,
                    bar.y.checked_add(r.y)?,
                    r.w,
                    r.h,
                ),
            ))
        })
    }
}

impl StatusBarBuilder {
    /// Whether a client belongs in the user-facing minimized-window Dock.
    ///
    /// This predicate deliberately does not inspect `is_hidden`: callers use
    /// it before changing minimize state to decide whether the compositor
    /// should retain a thumbnail, while the bar projection combines it with
    /// `is_hidden` to decide whether to publish a Dock item.
    pub(crate) fn is_minimized_dock_eligible(client: &WMClient) -> bool {
        !client.state.skip_taskbar && !client.state.is_dock && !client.state.is_swallowed
    }

    /// 计算标签掩码（已占用和紧急）
    ///
    /// # 参数
    /// - `clients`: 客户端映射
    /// - `monitor_clients`: 监视器的客户端列表
    ///
    /// # 返回
    /// (已占用标签掩码, 紧急标签掩码)
    pub fn calculate_tag_masks(
        clients: &slotmap::SlotMap<ClientKey, WMClient>,
        monitor_clients: &[ClientKey],
    ) -> (u32, u32) {
        Self::tag_masks_for_clients(monitor_clients.iter().filter_map(|key| clients.get(*key)))
    }

    /// The client's owner is authoritative even while topology changes are
    /// repairing their per-monitor index lists. Auxiliary desktop surfaces
    /// are managed by JWM too, but must never populate workspace buttons.
    pub fn calculate_tag_masks_for_monitor(
        clients: &slotmap::SlotMap<ClientKey, WMClient>,
        monitor: MonitorKey,
    ) -> (u32, u32) {
        Self::tag_masks_for_clients(
            clients
                .values()
                .filter(|client| client.mon == Some(monitor)),
        )
    }

    fn tag_masks_for_clients<'a>(clients: impl Iterator<Item = &'a WMClient>) -> (u32, u32) {
        let mut occupied_tags_mask = 0u32;
        let mut urgent_tags_mask = 0u32;

        let config_mask = CONFIG.load().tagmask();

        for client in clients {
            if !client.state.is_dock && !client.state.is_desktop && !client.state.is_swallowed {
                let effective_tags = client.state.tags & config_mask;

                // 跳过 sticky 窗口（在所有标签上显示）
                if effective_tags == config_mask {
                    continue;
                }

                occupied_tags_mask |= effective_tags;

                if client.state.is_urgent {
                    urgent_tags_mask |= effective_tags;
                }
            }
        }

        let final_occupied = occupied_tags_mask & config_mask;
        let final_urgent = urgent_tags_mask & config_mask;

        // This runs for every status-bar refresh (focus, title, tag and
        // monitor updates), so keep it out of the normal session log.
        log::debug!(
            "[StatusBar] Tag masks - Occupied: {:b}, Urgent: {:b}",
            final_occupied,
            final_urgent
        );

        (final_occupied, final_urgent)
    }

    /// 检查标签是否被填充（当前选中客户端在此标签上）
    ///
    /// # 参数
    /// - `clients`: 客户端映射
    /// - `monitor`: 监视器
    /// - `tag_bit`: 标签位掩码
    /// - `is_selected_monitor`: 是否是当前选中的监视器
    ///
    /// # 返回
    /// 如果标签被填充则返回 true
    pub fn is_filled_tag(
        clients: &slotmap::SlotMap<ClientKey, WMClient>,
        monitor: &WMMonitor,
        tag_bit: u32,
        is_selected_monitor: bool,
    ) -> bool {
        // 如果不是当前选中的显示器，不用高亮 Focus 状态
        if !is_selected_monitor {
            return false;
        }

        if let Some(sel_client_key) = monitor.sel {
            if let Some(client) = clients.get(sel_client_key) {
                let mask = CONFIG.load().tagmask();

                // Sticky 窗口（在所有标签上）
                if (client.state.tags & mask) == mask {
                    // 策略 A: 直接返回 false
                    // 视觉效果: 状态栏显示当前 Tag 为 "Selected" (通常是亮色)，
                    // 其他 Tag 恢复为 "Occupied" 或 "Empty"。
                    // 这是最符合直觉的，因为 Sticky 窗口是浮在所有 Tag 之上的。
                    return false;
                }

                return (client.state.tags & tag_bit) != 0;
            }
        }

        false
    }

    /// 获取选中客户端的名称
    ///
    /// # 参数
    /// - `clients`: 客户端映射
    /// - `monitor`: 监视器
    ///
    /// # 返回
    /// 客户端名称，如果没有选中则返回空字符串
    pub fn get_selected_client_name(
        clients: &slotmap::SlotMap<ClientKey, WMClient>,
        monitor: &WMMonitor,
    ) -> String {
        if let Some(sel_client_key) = monitor.sel {
            if let Some(client) = clients.get(sel_client_key) {
                return client.name.clone();
            }
        }
        String::new()
    }

    /// Application identity of the focused client, for the bar's title icon.
    ///
    /// The class is preferred over the instance because it is what a desktop
    /// entry's `StartupWMClass` matches, and what a Wayland `app_id` becomes
    /// on this side; the instance is only a fallback for X11 clients that set
    /// one half of `WM_CLASS`.
    pub fn get_selected_client_app_id(
        clients: &slotmap::SlotMap<ClientKey, WMClient>,
        monitor: &WMMonitor,
    ) -> String {
        let Some(client) = monitor.sel.and_then(|key| clients.get(key)) else {
            return String::new();
        };
        if !client.class.is_empty() {
            client.class.clone()
        } else {
            client.instance.clone()
        }
    }

    /// Project the focused client's user-facing metadata into a bar snapshot.
    ///
    /// Keep the title and application identity together here. The production
    /// publisher has slightly different geometry and generation bookkeeping
    /// from [`Self::build_message`], but both paths must agree on these two
    /// fields or a renderer receives a title with no identity to resolve into
    /// a desktop icon.
    pub fn set_selected_client_metadata(
        info: &mut MonitorInfo,
        clients: &slotmap::SlotMap<ClientKey, WMClient>,
        monitor: &WMMonitor,
    ) {
        let Some(client) = monitor.sel.and_then(|key| clients.get(key)) else {
            info.set_client_name("");
            info.set_client_app_id("");
            return;
        };
        info.set_client_name(&client.name);
        let app_id = if client.class.is_empty() {
            &client.instance
        } else {
            &client.class
        };
        info.set_client_app_id(app_id);
    }

    /// Project the hidden clients owned by one monitor into the fixed-size
    /// wire records consumed by every bar frontend.
    ///
    /// `skip_taskbar` is honoured just like a desktop Dock/task switcher. Dock
    /// windows and swallowed terminals are implementation surfaces rather
    /// than user-restorable minimized windows and are excluded as well.
    pub fn get_minimized_windows(
        clients: &slotmap::SlotMap<ClientKey, WMClient>,
        monitor_clients: &[ClientKey],
        monitor_id: i32,
    ) -> Vec<MinimizedWindowInfo> {
        let mut windows: Vec<_> = monitor_clients
            .iter()
            .filter_map(|client_key| clients.get(*client_key))
            .filter(|client| client.state.is_hidden && Self::is_minimized_dock_eligible(client))
            .map(|client| {
                // The compositor captures/retains the live window visual at
                // minimize time even when the Genie preference is disabled,
                // so every ordinary minimized client can service a hover
                // preview. Backends without composition safely no-op the
                // request while keeping the cross-bar model identical.
                let mut flags = MINIMIZED_WINDOW_FLAG_PREVIEW_AVAILABLE;
                if client.state.is_urgent || client.state.demands_attention {
                    flags |= MINIMIZED_WINDOW_FLAG_URGENT;
                }
                let mut info = MinimizedWindowInfo::new(client.win.raw(), monitor_id, flags);
                info.set_title(&client.name);
                let app_id = if !client.class.is_empty() {
                    &client.class
                } else {
                    &client.instance
                };
                info.set_app_id(app_id);
                (client.state.minimized_order, client.win.raw(), info)
            })
            .collect();
        // Focus/restack operations may reorder the WM's client vector. Dock
        // slots instead follow minimize insertion order like macOS and use the
        // session window id only as a deterministic tie-break for legacy
        // clients whose order predates this field.
        windows.sort_by_key(|(order, window_id, _)| (*order, *window_id));
        windows.into_iter().map(|(_, _, info)| info).collect()
    }

    /// Keep the newest representable Dock entries while preserving their
    /// insertion order. Omitted older entries are appended only so the shared
    /// message setter can still observe the true length and raise OVERFLOW.
    pub fn prioritize_snapshot_capacity(windows: &mut [MinimizedWindowInfo]) {
        if windows.len() > MAX_MINIMIZED_WINDOWS {
            windows.rotate_left(windows.len() - MAX_MINIMIZED_WINDOWS);
        }
    }

    /// 构建监视器的状态栏消息
    ///
    /// # 参数
    /// - `clients`: 客户端映射
    /// - `monitor`: 监视器
    /// - `monitor_clients`: 监视器的客户端列表
    /// - `is_selected_monitor`: 是否是当前选中的监视器
    ///
    /// # 返回
    /// 完整的状态栏消息
    pub fn build_message(
        clients: &slotmap::SlotMap<ClientKey, WMClient>,
        monitor: &WMMonitor,
        monitor_clients: &[ClientKey],
        is_selected_monitor: bool,
    ) -> SharedMessage {
        let mut message = SharedMessage {
            blur_status_bar: Some(CONFIG.load().behavior().blur_status_bar),
            ..SharedMessage::default()
        };
        let mut monitor_info = MonitorInfo::default();

        // 设置监视器几何信息
        let config = CONFIG.load();
        let placement = crate::jwm::bar_geometry::BarGeometry::for_monitor(monitor, &config);
        monitor_info.monitor_x = placement.rect.x;
        monitor_info.monitor_y = placement.rect.y;
        monitor_info.monitor_width = placement.rect.w;
        monitor_info.monitor_height = if placement.edge.is_vertical() {
            placement.rect.h
        } else {
            monitor.geometry.m_h
        };
        monitor_info.monitor_num = monitor.num;
        message.wallpaper_luminance =
            crate::backend::compositor_common::bar_wallpaper::register_and_read(
                monitor.num,
                monitor_info.monitor_x,
                monitor_info.monitor_y,
                monitor_info.monitor_width,
                placement.rect.h,
            );
        monitor_info.set_ltsymbol(&monitor.lt_symbol);
        // The bar builds its layout menu from what this compositor actually
        // offers, so it can neither hide a layout nor offer a dead one after
        // the catalog grows. A layout outside the catalog reports id 0, which
        // is what `ltsymbol` already conveys on its own.
        monitor_info.layout_count = LayoutEnum::all().len() as u32;
        monitor_info.layout_id = monitor.lt.protocol_id().unwrap_or_default();

        // 计算标签掩码
        let (occupied_tags_mask, urgent_tags_mask) =
            Self::calculate_tag_masks(clients, monitor_clients);

        // 设置每个标签的状态
        for i in 0..CONFIG.load().tags_length() {
            let tag_bit = 1 << i;

            let is_filled = Self::is_filled_tag(clients, monitor, tag_bit, is_selected_monitor);

            let active_tagset = monitor.get_active_tags();
            let is_selected_tag = (active_tagset & tag_bit) != 0;
            let is_urgent_tag = (urgent_tags_mask & tag_bit) != 0;
            let is_occupied_tag = (occupied_tags_mask & tag_bit) != 0;

            let tag_status =
                TagStatus::new(is_selected_tag, is_urgent_tag, is_filled, is_occupied_tag);
            monitor_info.set_tag_status(i, tag_status);
        }

        // 设置选中客户端名称及 desktop icon 查找所需的应用身份。
        Self::set_selected_client_metadata(&mut monitor_info, clients, monitor);

        message.monitor_info = monitor_info;
        let mut minimized = Self::get_minimized_windows(clients, monitor_clients, monitor.num);
        Self::prioritize_snapshot_capacity(&mut minimized);
        message.set_minimized_windows(&minimized);
        message
    }
}

/// 状态栏更新管理器
pub struct StatusBarUpdateManager {
    /// 待更新的监视器 ID 集合
    pending_updates: std::collections::HashSet<i32>,
}

impl StatusBarUpdateManager {
    pub fn new() -> Self {
        Self {
            pending_updates: std::collections::HashSet::new(),
        }
    }

    /// 标记需要更新状态栏
    ///
    /// # 参数
    /// - `monitor_id`: 监视器 ID，None 表示更新所有监视器
    /// - `monitors`: 监视器映射
    /// - `show_bar`: 是否显示状态栏的函数
    pub fn mark_update_needed<F>(
        &mut self,
        monitor_id: Option<i32>,
        monitors: &slotmap::SlotMap<MonitorKey, WMMonitor>,
        monitor_order: &[MonitorKey],
        show_bar: F,
    ) where
        F: Fn(&WMMonitor) -> bool,
    {
        if let Some(id) = monitor_id {
            // 检查指定监视器是否显示状态栏
            let visible = monitor_order
                .iter()
                .filter_map(|&k| monitors.get(k))
                .any(|m| m.num == id && show_bar(m));

            if visible {
                self.pending_updates.insert(id);
                log::debug!("[StatusBar] Marked monitor {} for update", id);
            }
        } else {
            // 更新所有可见的状态栏
            for &mon_key in monitor_order {
                if let Some(monitor) = monitors.get(mon_key) {
                    if show_bar(monitor) {
                        self.pending_updates.insert(monitor.num);
                        log::debug!("[StatusBar] Marked monitor {} for update", monitor.num);
                    }
                }
            }
        }
    }

    /// 检查是否有待更新的状态栏
    pub fn has_pending_updates(&self) -> bool {
        !self.pending_updates.is_empty()
    }

    /// 获取所有待更新的监视器 ID
    pub fn take_pending_updates(&mut self) -> Vec<i32> {
        self.pending_updates.drain().collect()
    }

    /// 清除所有待更新标记
    pub fn clear(&mut self) {
        self.pending_updates.clear();
    }
}

impl Default for StatusBarUpdateManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::common_define::WindowId;

    fn create_test_client(tags: u32, is_urgent: bool, name: &str) -> WMClient {
        let win = WindowId::from_raw(0x42);
        let mut client = WMClient::new(win);
        client.state.tags = tags;
        client.state.is_urgent = is_urgent;
        client.name = name.to_string();
        client
    }

    #[test]
    fn workspace_selection_comes_from_each_monitors_actual_tagset() {
        let clients = slotmap::SlotMap::with_key();
        for (num, mask, expected) in [(0, (1 << 4) | (1 << 7), vec![5, 8]), (1, 1 << 2, vec![3])] {
            let mut monitor = WMMonitor::new();
            monitor.num = num;
            monitor.tag_set = [mask, 1];
            // An unfocused monitor still publishes its own full selection;
            // global focused-client styling must not replace these bits.
            let message = StatusBarBuilder::build_message(&clients, &monitor, &[], false);
            let selected: Vec<_> = (0..9)
                .filter(|&index| {
                    message
                        .monitor_info
                        .get_tag_status(index)
                        .unwrap()
                        .is_selected
                })
                .map(|index| index + 1)
                .collect();
            assert_eq!(selected, expected);
        }
    }

    #[test]
    fn workspace_occupancy_uses_managed_owner_not_stale_index_or_auxiliary_surfaces() {
        let mut monitors = slotmap::SlotMap::<MonitorKey, WMMonitor>::with_key();
        let local = monitors.insert(WMMonitor::new());
        let other = monitors.insert(WMMonitor::new());
        let mut clients = slotmap::SlotMap::with_key();
        for (index, monitor) in [(0, local), (2, local), (7, local), (5, other)] {
            let mut client = create_test_client(1 << index, index == 7, "application");
            client.mon = Some(monitor);
            client.state.is_hidden = index == 2;
            clients.insert(client);
        }
        for kind in 0..3 {
            let mut auxiliary = create_test_client(1 << 4, true, "auxiliary");
            auxiliary.mon = Some(local);
            auxiliary.state.is_dock = kind == 0;
            auxiliary.state.is_desktop = kind == 1;
            auxiliary.state.is_swallowed = kind == 2;
            clients.insert(auxiliary);
        }
        let mut unassigned = create_test_client(1 << 6, true, "not yet owned");
        unassigned.mon = None;
        clients.insert(unassigned);
        assert_eq!(
            StatusBarBuilder::calculate_tag_masks_for_monitor(&clients, local),
            ((1 << 0) | (1 << 2) | (1 << 7), 1 << 7)
        );
        assert_eq!(
            StatusBarBuilder::calculate_tag_masks_for_monitor(&clients, other),
            (1 << 5, 0)
        );
    }

    #[test]
    fn test_calculate_tag_masks_empty() {
        let clients = slotmap::SlotMap::new();
        let monitor_clients = vec![];

        let (occupied, urgent) = StatusBarBuilder::calculate_tag_masks(&clients, &monitor_clients);

        assert_eq!(occupied, 0);
        assert_eq!(urgent, 0);
    }

    #[test]
    fn test_calculate_tag_masks_single_client() {
        let mut clients = slotmap::SlotMap::new();
        let key = clients.insert(create_test_client(0b0001, false, "test"));
        let monitor_clients = vec![key];

        let (occupied, urgent) = StatusBarBuilder::calculate_tag_masks(&clients, &monitor_clients);

        assert_eq!(occupied, 0b0001);
        assert_eq!(urgent, 0);
    }

    #[test]
    fn test_calculate_tag_masks_urgent_client() {
        let mut clients = slotmap::SlotMap::new();
        let key = clients.insert(create_test_client(0b0010, true, "urgent"));
        let monitor_clients = vec![key];

        let (occupied, urgent) = StatusBarBuilder::calculate_tag_masks(&clients, &monitor_clients);

        assert_eq!(occupied, 0b0010);
        assert_eq!(urgent, 0b0010);
    }

    #[test]
    fn test_calculate_tag_masks_multiple_clients() {
        let mut clients = slotmap::SlotMap::new();
        let key1 = clients.insert(create_test_client(0b0001, false, "client1"));
        let key2 = clients.insert(create_test_client(0b0010, true, "client2"));
        let key3 = clients.insert(create_test_client(0b0100, false, "client3"));
        let monitor_clients = vec![key1, key2, key3];

        let (occupied, urgent) = StatusBarBuilder::calculate_tag_masks(&clients, &monitor_clients);

        assert_eq!(occupied, 0b0111);
        assert_eq!(urgent, 0b0010);
    }

    #[test]
    fn test_get_selected_client_name() {
        let mut clients = slotmap::SlotMap::new();
        let key = clients.insert(create_test_client(0b0001, false, "TestWindow"));

        let mut monitor = WMMonitor::new();
        monitor.sel = Some(key);

        let name = StatusBarBuilder::get_selected_client_name(&clients, &monitor);
        assert_eq!(name, "TestWindow");
    }

    #[test]
    fn test_get_selected_client_name_none() {
        let clients = slotmap::SlotMap::new();
        let monitor = WMMonitor::new();

        let name = StatusBarBuilder::get_selected_client_name(&clients, &monitor);
        assert_eq!(name, "");
    }

    #[test]
    fn selected_client_metadata_keeps_title_and_desktop_identity_together() {
        let mut clients = slotmap::SlotMap::new();
        let mut frost = create_test_client(0b0001, false, "jwm");
        frost.instance = "frost".to_owned();
        frost.class = "io.github.beamiter.frost".to_owned();
        let key = clients.insert(frost);
        let mut monitor = WMMonitor::new();
        monitor.sel = Some(key);
        let mut info = MonitorInfo::default();

        StatusBarBuilder::set_selected_client_metadata(&mut info, &clients, &monitor);

        assert_eq!(info.get_client_name(), "jwm");
        assert_eq!(info.get_client_app_id(), "io.github.beamiter.frost");
    }

    #[test]
    fn selected_client_metadata_falls_back_to_instance_and_clears_when_unfocused() {
        let mut clients = slotmap::SlotMap::new();
        let mut client = create_test_client(0b0001, false, "Terminal");
        client.instance = "terminal-instance".to_owned();
        let key = clients.insert(client);
        let mut monitor = WMMonitor::new();
        monitor.sel = Some(key);
        let mut info = MonitorInfo::default();

        StatusBarBuilder::set_selected_client_metadata(&mut info, &clients, &monitor);
        assert_eq!(info.get_client_app_id(), "terminal-instance");

        monitor.sel = None;
        StatusBarBuilder::set_selected_client_metadata(&mut info, &clients, &monitor);
        assert_eq!(info.get_client_name(), "");
        assert_eq!(info.get_client_app_id(), "");
    }

    #[test]
    fn minimized_projection_keeps_metadata_and_honours_taskbar_policy() {
        let mut clients = slotmap::SlotMap::new();
        let mut hidden = create_test_client(0b0010, true, "Terminal — build");
        hidden.state.is_hidden = true;
        hidden.class = "Alacritty".to_owned();
        let hidden_key = clients.insert(hidden);

        let visible_key = clients.insert(create_test_client(0b0001, false, "Visible"));
        let mut skipped = create_test_client(0b0100, false, "Private helper");
        skipped.state.is_hidden = true;
        skipped.state.skip_taskbar = true;
        let skipped_key = clients.insert(skipped);

        let windows = StatusBarBuilder::get_minimized_windows(
            &clients,
            &[hidden_key, visible_key, skipped_key],
            7,
        );

        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].window_id, 0x42);
        assert_eq!(windows[0].monitor_id, 7);
        assert_eq!(windows[0].get_title(), "Terminal — build");
        assert_eq!(windows[0].get_app_id(), "Alacritty");
        assert_ne!(
            windows[0].flags & MINIMIZED_WINDOW_FLAG_PREVIEW_AVAILABLE,
            0
        );
        assert_ne!(windows[0].flags & MINIMIZED_WINDOW_FLAG_URGENT, 0);
    }

    #[test]
    fn minimized_projection_uses_insertion_order_not_client_vector_order() {
        let mut clients = slotmap::SlotMap::new();
        let mut later = create_test_client(1, false, "Later");
        later.win = WindowId::from_raw(0x51);
        later.state.is_hidden = true;
        later.state.minimized_order = 9;
        let later_key = clients.insert(later);

        let mut earlier = create_test_client(1, false, "Earlier");
        earlier.win = WindowId::from_raw(0x52);
        earlier.state.is_hidden = true;
        earlier.state.minimized_order = 3;
        let earlier_key = clients.insert(earlier);

        let windows =
            StatusBarBuilder::get_minimized_windows(&clients, &[later_key, earlier_key], 0);
        let ids: Vec<_> = windows.iter().map(|window| window.window_id).collect();
        assert_eq!(ids, vec![0x52, 0x51]);
    }

    #[test]
    fn overflow_snapshot_keeps_the_newest_slots_in_stable_order() {
        let mut windows: Vec<_> = (1..=(MAX_MINIMIZED_WINDOWS as u64 + 2))
            .map(|window| MinimizedWindowInfo::new(window, 0, 0))
            .collect();
        StatusBarBuilder::prioritize_snapshot_capacity(&mut windows);

        let mut message = SharedMessage::default();
        message.set_minimized_windows(&windows);
        let ids: Vec<_> = message
            .minimized_windows()
            .iter()
            .map(|window| window.window_id)
            .collect();
        assert_eq!(ids.first(), Some(&3));
        assert_eq!(ids.last(), Some(&(MAX_MINIMIZED_WINDOWS as u64 + 2)));
        assert_ne!(
            message.minimized_flags & xbar_core::shared_structures::MINIMIZED_LIST_FLAG_OVERFLOW,
            0
        );
    }

    #[test]
    fn test_update_manager() {
        let mut manager = StatusBarUpdateManager::new();

        assert!(!manager.has_pending_updates());

        manager.pending_updates.insert(1);
        assert!(manager.has_pending_updates());

        let updates = manager.take_pending_updates();
        assert_eq!(updates.len(), 1);
        assert!(updates.contains(&1));
        assert!(!manager.has_pending_updates());
    }
}
