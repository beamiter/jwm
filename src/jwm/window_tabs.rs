// Window tab bar: the window-manager half.
//
// A monitor whose tiling area holds more than one window gets a strip across
// the top of that area, one cell per window. The window manager owns three
// things about it and the compositors own none of them: which windows are in
// it, where the strip is (it reserves the pixels out of the work area, so no
// window is ever under it), and what a click on it means. The compositors are
// handed the finished rectangle and the titles, and paint that.
//
// Every rectangle comes from `compositor_common::window_tabs`, which the
// compositors also draw from, so the reserved strip and the painted strip
// cannot drift apart.

use crate::Jwm;
use crate::backend::api::Backend;
use crate::backend::compositor_common::window_tabs as tabs;
use crate::config::CONFIG;
use crate::core::models::{ClientKey, MonitorKey};
use crate::core::types::Rect;
use log::info;
use slotmap::Key;

/// A left-button press on a tab cell being watched as a reorder drag.
///
/// Unlike [`crate::jwm::mouse_handler::DragCtl`] this never arms a backend
/// interaction or grabs the pointer: the strip is layout-reserved
/// background, so press, motion and release all arrive as ordinary
/// root-window events. The press has already focused the window; crossing
/// the drag threshold activates the drag, and the release commits the new
/// slot (see [`Jwm::commit_window_tab_reorder`]).
#[derive(Debug, Clone, Copy)]
pub(crate) struct TabDragCtl {
    /// The window the pressed cell stands for.
    pub client: ClientKey,
    /// A reorder stays on the monitor where the press started, even if the
    /// window is moved to another output before the release.
    pub mon: MonitorKey,
    pub start_root: (f64, f64),
    /// Set once the pointer travelled `behavior.drag_threshold_px` from the
    /// press; below that the gesture stays a plain click.
    pub activated: bool,
}

impl Jwm {
    /// The windows sharing `mon_key`'s tab bar, in the order their cells are
    /// drawn. Empty when the feature is off, when the monitor has nothing to
    /// choose between, or when a fullscreen window is covering the strip.
    ///
    /// This is the single predicate behind both the reservation and the bar
    /// itself: reserving without drawing would leave an unreachable band of
    /// wallpaper, and drawing without reserving is what used to put the bar
    /// on top of the status bar.
    pub(crate) fn tab_group_clients(&self, mon_key: MonitorKey) -> Vec<ClientKey> {
        let mut group = Vec::new();
        self.tab_group_clients_into(mon_key, &mut group);
        group
    }

    fn tab_group_clients_into(&self, mon_key: MonitorKey, group: &mut Vec<ClientKey>) {
        group.clear();
        if !CONFIG.load().behavior().window_tabs {
            return;
        }
        // The fullscreen layout hands the whole output to one window and takes
        // the status bar down with it; the tab strip follows, or it would be
        // the only chrome left floating over the fullscreen surface.
        if let Some(monitor) = self.state.monitors.get(mon_key) {
            if monitor.lt.is_fullscreen_layout() {
                return;
            }
        }
        let Some(client_keys) = self.state.monitor_clients.get(mon_key) else {
            return;
        };

        for &client_key in client_keys {
            let Some(client) = self.state.clients.get(client_key) else {
                continue;
            };
            if client.mon != Some(mon_key)
                || client.state.is_dock
                || client.state.is_desktop
                || !self.is_client_visible_on_monitor(client_key, mon_key)
            {
                continue;
            }
            // A fullscreen window owns the whole output. Painting a strip over
            // it would be the same bug as painting over the status bar, so the
            // monitor loses its bar for as long as one is up.
            if client.state.is_fullscreen {
                group.clear();
                return;
            }
            if client.state.is_floating {
                continue;
            }
            group.push(client_key);
        }

        if !tabs::wants_bar(group.len()) {
            group.clear();
        }
    }

    /// Height reserved at the top of `mon_key`'s work area, 0 when it has no
    /// bar.
    pub(crate) fn tab_bar_reserved(&self, mon_key: MonitorKey) -> i32 {
        if self.tab_group_clients(mon_key).is_empty() {
            0
        } else {
            tabs::bar_height(CONFIG.load().behavior().tab_bar_height).round() as i32
        }
    }

    /// The strip itself, in screen pixels — the band `monitor_work_area` took
    /// off the top.
    ///
    /// `group_len` is the monitor's tab group size, as
    /// [`Self::tab_group_clients`] returned it. Every caller already holds
    /// the group (it decides whether there is a strip at all), so taking the
    /// length rather than re-deriving it keeps the per-frame and per-click
    /// paths to a single walk of the monitor's clients.
    pub(crate) fn monitor_tab_bar(
        &self,
        mon_key: MonitorKey,
        group_len: usize,
    ) -> Option<tabs::Rect> {
        if !tabs::wants_bar(group_len) {
            return None;
        }
        let reserved = tabs::bar_height(CONFIG.load().behavior().tab_bar_height).round() as i32;
        if reserved <= 0 {
            return None;
        }
        let area = self.monitor_work_area_untabbed(mon_key)?;
        Some([area.x as f32, area.y as f32, area.w as f32, reserved as f32])
    }

    /// Compare borrowed titles and window IDs before building owned cells.
    /// This runs even when a wallpaper repaint is the only change. Titles
    /// and focus can change without a restack, so always read the live list.
    pub(super) fn refresh_window_groups(
        &self,
        groups: &mut Vec<tabs::TabGroup>,
        members: &mut Vec<ClientKey>,
    ) -> bool {
        let focused = self.get_selected_client_key();
        let mut written = 0;
        let mut changed = false;
        for &mon_key in &self.state.monitor_order {
            self.tab_group_clients_into(mon_key, members);
            let Some(bar) = self.monitor_tab_bar(mon_key, members.len()) else {
                continue;
            };
            let entries = members.iter().filter_map(|&key| {
                let client = self.state.clients.get(key)?;
                // The session-stable ID also owns the dwell tooltip after a reorder.
                Some((
                    client.name.as_str(),
                    focused == Some(key),
                    key.data().as_ffi(),
                ))
            });
            let unchanged = groups.get(written).is_some_and(|group| {
                group.bar == bar
                    && group
                        .tabs
                        .iter()
                        .map(|t| (t.title.as_str(), t.active, t.window))
                        .eq(entries.clone())
            });
            if !unchanged {
                let tabs = entries
                    .map(|(title, active, window)| tabs::Tab {
                        title: title.into(),
                        active,
                        window,
                    })
                    .collect();
                let group = tabs::TabGroup { bar, tabs };
                if let Some(old) = groups.get_mut(written) {
                    *old = group;
                } else {
                    groups.push(group);
                }
                changed = true;
            }
            written += 1;
        }
        members.clear();
        changed |= groups.len() != written;
        groups.truncate(written);
        changed
    }

    #[cfg(test)]
    fn build_window_groups(&self) -> Vec<tabs::TabGroup> {
        let mut groups = Vec::new();
        self.refresh_window_groups(&mut groups, &mut Vec::new());
        groups
    }

    /// The monitor and window whose cell covers `(x, y)`, if a tab bar does.
    pub(crate) fn window_tab_hit(&self, x: f64, y: f64) -> Option<(MonitorKey, ClientKey)> {
        for &mon_key in &self.state.monitor_order {
            if self.monitor_key_is_locked(mon_key) {
                continue;
            }
            let group = self.tab_group_clients(mon_key);
            if group.is_empty() {
                continue;
            }
            let Some(bar) = self.monitor_tab_bar(mon_key, group.len()) else {
                continue;
            };
            if let Some(index) = tabs::tab_at(bar, group.len(), x as f32, y as f32) {
                return group
                    .get(index)
                    .copied()
                    .map(|client_key| (mon_key, client_key));
            }
        }
        None
    }

    /// The window whose cell covers `(x, y)`, if a tab bar does.
    pub(crate) fn window_tab_at(&self, x: f64, y: f64) -> Option<ClientKey> {
        self.window_tab_hit(x, y).map(|(_, client_key)| client_key)
    }

    /// Focus the window a tab-bar click landed on. Returns false when the
    /// click was not on a bar, leaving it to the ordinary click handling.
    pub(crate) fn click_window_tab(
        &mut self,
        backend: &mut dyn Backend,
        x: f64,
        y: f64,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let Some(client_key) = self.window_tab_at(x, y) else {
            return Ok(false);
        };
        if self.get_selected_client_key() == Some(client_key) {
            // Already the active cell; a redundant click must not disturb the
            // stacking order.
            return Ok(true);
        }
        self.focus(backend, Some(client_key))?;
        if let Some(mon_key) = self.state.sel_mon {
            self.last_stacking.remove(mon_key);
        }
        let _ = self.restack(backend, self.state.sel_mon);
        // focus() publishes window events. Bar subscribers also need the
        // new selected_id, just as they get it from focus_tab.
        if self.has_ipc_subscribers("monitor/bar")
            && let Some(mon_key) = self.state.sel_mon
        {
            self.broadcast_monitor_bar_ipc(backend, mon_key);
        }
        Ok(true)
    }

    /// Middle-click on a tab cell closes the window it stands for, the way a
    /// browser tab's middle-click does. Returns false when the click was not
    /// on a bar, leaving it to the ordinary click handling.
    pub(crate) fn close_window_tab(
        &mut self,
        backend: &mut dyn Backend,
        x: f64,
        y: f64,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let Some(client_key) = self.window_tab_at(x, y) else {
            return Ok(false);
        };
        let Some(client) = self.state.clients.get(client_key) else {
            return Ok(false);
        };
        let win = client.win;
        info!("[close_window_tab] Closing window {:?} via tab", win);
        let res = backend.window_ops().close_window(win)?;
        if res == crate::backend::api::CloseResult::Forced {
            info!("[close_window_tab] Force killed client");
        }
        Ok(true)
    }

    /// Record a left press on a tab cell as a possible reorder drag. The
    /// press itself already focused the window via [`Self::click_window_tab`];
    /// this only remembers where a drag would have started from.
    pub(crate) fn arm_window_tab_drag(&mut self, x: f64, y: f64) {
        self.tab_drag = self
            .window_tab_hit(x, y)
            .map(|(mon_key, client_key)| TabDragCtl {
                client: client_key,
                mon: mon_key,
                start_root: (x, y),
                activated: false,
            });
    }

    /// Commit an activated tab drag: move the dragged window to the cell the
    /// release point resolves to, inside that monitor's tiled order. A drop
    /// that resolves to nothing (no tab bar there, same slot, or a bar the
    /// dragged window is not part of) simply cancels the gesture.
    pub(crate) fn commit_window_tab_reorder(
        &mut self,
        backend: &mut dyn Backend,
        drag: TabDragCtl,
        x: f64,
        y: f64,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mon_key = drag.mon;
        let Some((group, slot)) = self.tab_reorder_target(mon_key, x, y) else {
            return Ok(());
        };
        let Some(new_order) = plan_tab_reorder(&group, drag.client, slot) else {
            return Ok(());
        };
        let Some(list) = self.state.monitor_clients.get_mut(mon_key) else {
            return Ok(());
        };
        // The strip is an ordered subsequence of the monitor list. Only
        // rewrite its slots so hidden and off-tag windows keep their places
        // when they reappear, and floating windows stay at the tail.
        let mut next = 0;
        for key in list {
            if group.get(next) == Some(key) {
                *key = new_order[next];
                next += 1;
            }
        }
        info!(
            "[commit_window_tab_reorder] moved {:?} to slot {} on monitor {:?}",
            drag.client, slot, mon_key
        );
        self.arrange(backend, Some(mon_key));
        self.broadcast_monitor_bar_ipc(backend, mon_key);
        Ok(())
    }

    /// Allow releases below the strip, including over a side dock, but only
    /// on the original monitor. recttomon falls back to the selected output
    /// in gaps between displays, which could otherwise commit a stray drop.
    fn tab_reorder_target(
        &self,
        mon_key: MonitorKey,
        x: f64,
        y: f64,
    ) -> Option<(Vec<ClientKey>, usize)> {
        let geometry = &self.state.monitors.get(mon_key)?.geometry;
        let left = f64::from(geometry.m_x);
        let top = f64::from(geometry.m_y);
        if !(left..left + f64::from(geometry.m_w)).contains(&x)
            || !(top..top + f64::from(geometry.m_h)).contains(&y)
            || self.monitor_key_is_locked(mon_key)
        {
            return None;
        }
        let group = self.tab_group_clients(mon_key);
        let bar = self.monitor_tab_bar(mon_key, group.len())?;
        let index = tabs::tab_at_clamped_x(bar, group.len(), x as f32)?;
        Some((group, index))
    }
}

/// Take the tab strip off the top of a work area. Free function so the layout
/// helper can apply it without another borrow of `self`.
pub(crate) fn without_tab_bar(area: Rect, reserved: i32) -> Rect {
    if reserved <= 0 {
        return area;
    }
    let reserved = reserved.min(area.h);
    Rect::new(area.x, area.y + reserved, area.w, area.h - reserved)
}

/// The tab order after dragging `dragged` to `target_slot`. Cells share the
/// monitor's tiled order, so slot indexes index the group itself; an
/// out-of-range slot clamps to the last one. `None` when the drag changes
/// nothing: the window is not in the group, or the clamped target is the
/// slot it already occupies.
pub(crate) fn plan_tab_reorder(
    order: &[ClientKey],
    dragged: ClientKey,
    target_slot: usize,
) -> Option<Vec<ClientKey>> {
    let from = order.iter().position(|&k| k == dragged)?;
    let to = target_slot.min(order.len().saturating_sub(1));
    if to == from {
        return None;
    }
    let mut new_order = order.to_vec();
    let key = new_order.remove(from);
    new_order.insert(to, key);
    Some(new_order)
}

#[cfg(test)]
mod tests {
    use super::{Jwm, plan_tab_reorder, without_tab_bar};
    use crate::backend::common_define::WindowId;
    use crate::core::animation::AnimationManager;
    use crate::core::models::{ClientKey, MonitorKey, WMClient};
    use crate::core::state::WMState;
    use crate::core::types::Rect;
    use crate::jwm::features::FeatureStates;
    use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};
    use slotmap::{Key, SecondaryMap, SlotMap};
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::AtomicBool;
    use xbar_core::shared_structures::SharedMessage;

    fn keys(n: usize) -> Vec<ClientKey> {
        let mut sm: SlotMap<ClientKey, ()> = SlotMap::new();
        (0..n).map(|_| sm.insert(())).collect()
    }

    // Unit tests always start from the built-in default configuration: the
    // `CONFIG` static's initializer is cfg(test)-gated (src/config.rs), so
    // the host's real user config can no longer leak in here.
    fn empty_jwm() -> Jwm {
        Jwm {
            state: WMState::new(),
            runtime_backend: "test".into(),
            started_at: std::time::Instant::now(),
            eva: crate::jwm::eva::EvaRuntime::default(),
            s_w: 0,
            s_h: 0,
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

    /// A window manager with one monitor and two tiled clients sharing its
    /// tab bar — the least `build_window_groups` needs to produce a group.
    fn jwm_with_tab_group() -> (Jwm, MonitorKey, ClientKey, ClientKey) {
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
    fn window_groups_reuse_unchanged_tabs_but_follow_titles_and_fullscreen() {
        let (mut jwm, _, first, second) = jwm_with_tab_group();
        jwm.state.clients[first].name = "Sky".into();
        let mut groups = Vec::new();
        let mut members = Vec::new();
        assert!(jwm.refresh_window_groups(&mut groups, &mut members));
        let cells = groups[0].tabs.as_ptr();
        let title = groups[0].tabs[0].title.as_ptr();
        for _ in 0..50 {
            assert!(!jwm.refresh_window_groups(&mut groups, &mut members));
            assert_eq!(groups[0].tabs.as_ptr(), cells);
            assert_eq!(groups[0].tabs[0].title.as_ptr(), title);
        }
        jwm.state.clients[first].name = "Orion".into();
        assert!(jwm.refresh_window_groups(&mut groups, &mut members));
        assert_eq!(groups[0].tabs[0].title, "Orion");
        jwm.state.clients[second].state.is_fullscreen = true;
        assert!(jwm.refresh_window_groups(&mut groups, &mut members));
        assert!(groups.is_empty());
        assert!(!jwm.refresh_window_groups(&mut groups, &mut members));
        jwm.state.clients[second].state.is_fullscreen = false;
        assert!(jwm.refresh_window_groups(&mut groups, &mut members));
        assert_eq!(groups[0].tabs.len(), 2);
    }

    /// The dwell tooltip keys on `Tab::window`, so the id must be stable
    /// across rebuilds and travel with its window when the cells slide.
    #[test]
    fn build_window_groups_emits_session_stable_window_ids() {
        let (mut jwm, monitor_key, first, second) = jwm_with_tab_group();

        let groups = jwm.build_window_groups();
        assert_eq!(groups.len(), 1);
        let ids: Vec<u64> = groups[0].tabs.iter().map(|tab| tab.window).collect();
        // The id is the client key's FFI value: session-stable,
        // backend-agnostic and unique per window.
        assert_eq!(ids, vec![first.data().as_ffi(), second.data().as_ffi()]);

        // An unchanged desktop rebuilds to the same ids — stability across
        // frames is the whole point of keying the dwell on them.
        let rebuilt = jwm.build_window_groups();
        assert_eq!(
            rebuilt[0]
                .tabs
                .iter()
                .map(|tab| tab.window)
                .collect::<Vec<_>>(),
            ids
        );

        // A reorder slides the cells and the ids travel with their windows,
        // so a rest on one of them survives the relayout.
        if let Some(list) = jwm.state.monitor_clients.get_mut(monitor_key) {
            list.swap(0, 1);
        }
        let slid = jwm.build_window_groups();
        assert_eq!(
            slid[0]
                .tabs
                .iter()
                .map(|tab| tab.window)
                .collect::<Vec<_>>(),
            vec![second.data().as_ffi(), first.data().as_ffi()]
        );
    }

    #[test]
    fn reserving_moves_the_area_down_and_shortens_it() {
        let area = Rect::new(10, 40, 800, 600);
        assert_eq!(without_tab_bar(area, 28), Rect::new(10, 68, 800, 572));
    }

    #[test]
    fn no_bar_leaves_the_area_alone() {
        let area = Rect::new(10, 40, 800, 600);
        assert_eq!(without_tab_bar(area, 0), area);
        assert_eq!(without_tab_bar(area, -5), area);
    }

    #[test]
    fn a_bar_taller_than_the_area_cannot_make_it_negative() {
        let area = Rect::new(0, 0, 800, 20);
        assert_eq!(without_tab_bar(area, 200), Rect::new(0, 20, 800, 0));
    }

    #[test]
    fn dragging_to_the_end_only_reorders_visible_tiled_slots() {
        let (mut jwm, mon, first, second) = jwm_with_tab_group();
        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        let [hidden, other_tag, floating] = [0x303, 0x304, 0x305].map(|raw| {
            let mut client = WMClient::new(WindowId::from_raw(raw));
            client.mon = Some(mon);
            client.state.tags = if raw == 0x304 { 2 } else { 1 };
            client.state.is_hidden = raw == 0x303;
            client.state.is_floating = raw == 0x305;
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, mon);
            key
        });
        jwm.state.monitor_clients[mon] = vec![first, hidden, second, other_tag, floating];
        let [x, y, w, h] = jwm.monitor_tab_bar(mon, 2).unwrap();
        jwm.arm_window_tab_drag(f64::from(x + w * 0.25), f64::from(y + h * 0.5));
        let mut drag = jwm.tab_drag.take().unwrap();
        drag.activated = true;
        jwm.commit_window_tab_reorder(&mut backend, drag, 1800.0, 500.0)
            .unwrap();
        assert_eq!(jwm.tab_group_clients(mon), [second, first]);
        assert_eq!(
            jwm.get_monitor_clients(mon),
            [second, hidden, first, other_tag, floating]
        );
        jwm.state.clients[hidden].state.is_hidden = false;
        assert_eq!(jwm.tab_group_clients(mon), [second, hidden, first]);
    }

    #[test]
    fn a_release_must_still_be_inside_the_original_unlocked_output() {
        let (mut jwm, mon, first, second) = jwm_with_tab_group();
        let geometry = &mut jwm.state.monitors[mon].geometry;
        geometry.m_x = -1920;
        geometry.w_x = -1920;
        assert_eq!(
            jwm.tab_reorder_target(mon, -0.25, 600.0),
            Some((vec![first, second], 1))
        );
        for (x, y) in [
            (0.0, 600.0),
            (-1920.25, 600.0),
            (-1.0, 1080.0),
            (f64::NAN, 1.0),
        ] {
            assert_eq!(jwm.tab_reorder_target(mon, x, y), None);
        }
        let num = jwm.state.monitors[mon].num;
        jwm.features.monitor_lock.lock(num, (-1920, 0, 1920, 1080));
        assert_eq!(jwm.tab_reorder_target(mon, -0.25, 600.0), None);
        let [x, y, ..] = jwm.monitor_tab_bar(mon, 2).unwrap();
        assert_eq!(jwm.window_tab_at(f64::from(x), f64::from(y)), None);
    }

    #[test]
    fn stale_monitor_entries_and_shell_surfaces_cannot_supply_a_second_tab() {
        let (mut jwm, mon, _, second) = jwm_with_tab_group();
        jwm.state.clients[second].mon = None;
        assert!(jwm.tab_group_clients(mon).is_empty());
        jwm.state.clients[second].mon = Some(mon);
        jwm.state.clients[second].state.is_dock = true;
        assert_eq!(jwm.tab_bar_reserved(mon), 0);
        jwm.state.clients[second].state.is_dock = false;
        jwm.state.clients[second].state.is_desktop = true;
        assert!(jwm.build_window_groups().is_empty());
    }

    #[test]
    fn clicking_an_inactive_tab_publishes_the_new_selection_to_bar_subscribers() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tabs.sock");
        let (mut jwm, mon, first, second) = jwm_with_tab_group();
        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        jwm.state.monitors[mon].sel = Some(first);
        jwm.ipc_server =
            Some(crate::ipc_server::IpcServer::new_at_test_path(path.clone()).unwrap());
        let mut stream = UnixStream::connect(path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        writeln!(stream, r#"{{"subscribe":["bar"]}}"#).unwrap();
        jwm.process_ipc(&mut backend);
        let mut lines = BufReader::new(stream).lines();
        let ack: serde_json::Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        assert_eq!(ack["success"], true);
        let [x, y, w, h] = jwm.monitor_tab_bar(mon, 2).unwrap();
        assert!(
            jwm.click_window_tab(
                &mut backend,
                f64::from(x + w * 0.75),
                f64::from(y + h * 0.5)
            )
            .unwrap()
        );
        let event: serde_json::Value =
            serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        assert_eq!(event["event"], "monitor/bar");
        assert_eq!(
            event["payload"]["selected_id"],
            jwm.state.clients[second].win.raw()
        );
    }

    #[test]
    fn reorder_moves_a_cell_forward() {
        let order = keys(4);
        let dragged = order[0];
        assert_eq!(
            plan_tab_reorder(&order, dragged, 2),
            Some(vec![order[1], order[2], order[0], order[3]])
        );
    }

    #[test]
    fn reorder_moves_a_cell_backward() {
        let order = keys(4);
        let dragged = order[3];
        assert_eq!(
            plan_tab_reorder(&order, dragged, 0),
            Some(vec![order[3], order[0], order[1], order[2]])
        );
    }

    #[test]
    fn reorder_to_an_adjacent_cell_swaps_them() {
        let order = keys(3);
        let dragged = order[2];
        assert_eq!(
            plan_tab_reorder(&order, dragged, 1),
            Some(vec![order[0], order[2], order[1]])
        );
    }

    #[test]
    fn dropping_on_the_same_slot_is_a_noop() {
        let order = keys(4);
        assert_eq!(plan_tab_reorder(&order, order[1], 1), None);
    }

    #[test]
    fn a_window_outside_the_group_is_a_noop() {
        // SlotMap keys are only unique per map, so the stranger must come
        // from the same map as the group.
        let mut sm: SlotMap<ClientKey, ()> = SlotMap::new();
        let order: Vec<ClientKey> = (0..3).map(|_| sm.insert(())).collect();
        let stranger = sm.insert(());
        assert_eq!(plan_tab_reorder(&order, stranger, 1), None);
        assert_eq!(plan_tab_reorder(&[], stranger, 0), None);
    }

    #[test]
    fn an_out_of_range_slot_clamps_to_the_last_cell() {
        let order = keys(4);
        let dragged = order[0];
        let expected = Some(vec![order[1], order[2], order[3], order[0]]);
        assert_eq!(plan_tab_reorder(&order, dragged, 99), expected);
        // The slot right past the end clamps the same way.
        assert_eq!(plan_tab_reorder(&order, dragged, 4), expected);
    }
}
