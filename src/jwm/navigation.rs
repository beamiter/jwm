// Navigation and workspace management: client finding, tag switching, and navigation

use std::sync::atomic::Ordering;

use crate::Jwm;
use crate::backend::api::Backend;
use crate::backend::common_define::{EventMaskBits, StdCursorKind};
use crate::config::CONFIG;
use crate::core::models::{ClientKey, MonitorKey};
use crate::core::types::Rect;
use crate::jwm::features::switcher;
use crate::jwm::features::system_ui::{ListKind, ListRow, RowData};
use crate::jwm::features::toggles::SystemUiPointerGrab;
use crate::jwm::types::WMArgEnum;
use log::{info, warn};

fn adjusted_client_factor(current: f32, delta: f32) -> Option<f32> {
    if !current.is_finite() || !delta.is_finite() {
        return None;
    }
    let candidate = if delta.abs() < 0.0001 {
        1.0
    } else {
        current + delta
    };
    (candidate.is_finite() && (0.25..=4.0).contains(&candidate)).then_some(candidate)
}

/// How a tag jump is presented.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TagSwitchMotion {
    /// The compositor slides the presented scene out and the new tag in;
    /// the layout animation underneath is suppressed so the windows are in
    /// place the moment the slide lands.
    Transition,
    /// No compositor slide: the arrange's own animation policy applies.
    Layout,
    /// Nothing moves — the new tag is simply there.
    Instant,
}

/// Decide the motion of a tag jump. The slide needs a compositor, the
/// animation switch, and a change in which windows show. It is also refused
/// while a modal shell panel is on screen: the transition snapshots the
/// *presented* frame as the outgoing scene, and with the tags overview (or
/// any panel) up that frame is the scrim and the card, not the workspace
/// being left — the panel would be seen sliding out. A commit from a panel
/// is therefore instant: the panel drops and the new tag is there.
pub(crate) fn tag_switch_motion(
    compositor: bool,
    animation_enabled: bool,
    shell_panel_on_screen: bool,
    membership_changed: bool,
) -> TagSwitchMotion {
    if shell_panel_on_screen {
        return TagSwitchMotion::Instant;
    }
    if compositor && animation_enabled && membership_changed {
        return TagSwitchMotion::Transition;
    }
    TagSwitchMotion::Layout
}

/**
 * Select the workarea common to both tags. Tag-specific bars and docks can
 * appear or disappear between the snapshots; the intersection prevents
 * either tag's persistent chrome from entering any compositor transition.
 * Coordinates stay in physical screen pixels, preserving monitor offsets.
 */
fn transition_capture_rect(
    monitor: Rect,
    old_work: Option<Rect>,
    new_work: Option<Rect>,
) -> Option<(i32, i32, u32, u32)> {
    if monitor.w <= 0 || monitor.h <= 0 {
        return None;
    }
    let mut x0 = i64::from(monitor.x);
    let mut y0 = i64::from(monitor.y);
    let mut x1 = x0 + i64::from(monitor.w);
    let mut y1 = y0 + i64::from(monitor.h);

    // A missing workarea (e.g. during output initialization) falls back to
    // that output; never use another output's workspace or guess a top strip.
    for work in [old_work, new_work].into_iter().flatten() {
        if work.w <= 0 || work.h <= 0 {
            return None;
        }
        x0 = x0.max(i64::from(work.x));
        y0 = y0.max(i64::from(work.y));
        x1 = x1.min(i64::from(work.x) + i64::from(work.w));
        y1 = y1.min(i64::from(work.y) + i64::from(work.h));
    }
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some((
        i32::try_from(x0).ok()?,
        i32::try_from(y0).ok()?,
        u32::try_from(x1 - x0).ok()?,
        u32::try_from(y1 - y0).ok()?,
    ))
}

/// Cycle through tiles, then floats, in monitor order (reversed for Back).
/// Remember only the two possible wrap targets. This also works when a
/// previously tiled window floats in place, interleaving the two groups.
fn focus_neighbor(
    current: ClientKey,
    current_floating: bool,
    candidates: impl Iterator<Item = (ClientKey, bool)>,
) -> Option<ClientKey> {
    let mut after_current = false;
    let mut same_group = None;
    let mut other_group = None;
    for (key, floating) in candidates {
        if key == current {
            after_current = true;
        } else if floating != current_floating {
            other_group.get_or_insert(key);
        } else if after_current {
            return Some(key);
        } else {
            same_group.get_or_insert(key);
        }
    }
    other_group.or(same_group)
}

impl Jwm {
    fn transition_capture_rect_for_monitor(
        &self,
        mon_key: MonitorKey,
        old_work: Option<Rect>,
    ) -> Option<(i32, i32, u32, u32)> {
        let geometry = &self.state.monitors.get(mon_key)?.geometry;
        transition_capture_rect(
            Rect::new(geometry.m_x, geometry.m_y, geometry.m_w, geometry.m_h),
            old_work,
            self.monitor_work_area(mon_key),
        )
    }

    pub(crate) fn adjacent_visible_client(
        &self,
        direction: i32,
    ) -> Result<Option<ClientKey>, Box<dyn std::error::Error>> {
        let monitor = self.state.sel_mon.ok_or("No selected monitor")?;
        let current = self.get_selected_client_key().ok_or("No selected client")?;
        let selected = self
            .state
            .clients
            .get(current)
            .ok_or("Selected client not found")?;
        if selected.state.is_fullscreen && CONFIG.load().behavior().lock_fullscreen {
            return Ok(None);
        }

        let visible = self.get_monitor_clients(monitor).iter().filter_map(|&key| {
            let client = self.state.clients.get(key)?;
            (client.mon == Some(monitor)
                && self.is_application_focus_eligible(key)
                && self.is_client_visible_on_monitor(key, monitor))
            .then_some((key, client.state.is_floating))
        });
        let floating = selected.state.is_floating;
        Ok(if direction > 0 {
            focus_neighbor(current, floating, visible)
        } else {
            focus_neighbor(current, floating, visible.rev())
        })
    }

    pub fn togglebar(
        &mut self,
        backend: &mut dyn Backend,
        _arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        info!("[togglebar]");

        let sel_mon_key = match self.state.sel_mon {
            Some(key) => key,
            None => return Ok(()),
        };

        let mut monitor_num_opt: Option<(i32, bool)> = None;
        {
            if let Some(monitor) = self.state.monitors.get_mut(sel_mon_key) {
                if let Some(ref mut pertag) = monitor.pertag {
                    let cur_tag = pertag.cur_tag;
                    if let Some(show_bar) = pertag.show_bars.get_mut(cur_tag) {
                        *show_bar = !*show_bar;
                        info!(
                            "[togglebar] show_bar[mon={}, tag={}] -> {}",
                            monitor.num, cur_tag, show_bar
                        );
                        monitor_num_opt = Some((monitor.num, *show_bar));
                    }
                }
            }
        }

        if let Some((mon_num, bar_visible)) = monitor_num_opt {
            self.mark_layout_dirty();
            self.mark_bar_update_needed_if_visible(Some(mon_num));

            if !bar_visible {
                // Cached minimized thumbnails are compositor overlays drawn
                // over the thin bar window. Withdraw their targets when the
                // per-tag bar is hidden so they cannot remain floating over a
                // fullscreen client; a visible bar republishes fresh targets
                // on its next scene build.
                self.clear_minimized_dock_for_monitor(backend, mon_num);
            }

            // Reposition the status bar window (hide or show) and update its strut.
            let bar_info = self
                .secondary_bars
                .get(&mon_num)
                .and_then(|bar| bar.client_key.zip(bar.window));
            if let Some((client_key, win)) = bar_info {
                let _ = self.position_secondary_bar_on_monitor(backend, client_key, win, mon_num);
            }

            // Re-arrange all windows on this monitor to fill or vacate the bar space.
            self.arrange(backend, Some(sel_mon_key));
            self.broadcast_visible_window_states_on_monitor(backend, sel_mon_key);
            self.broadcast_monitor_bar_ipc(backend, sel_mon_key);
        }

        Ok(())
    }

    pub fn setcfact(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        info!("[setcfact]");

        // Legacy setcfact bindings retain their scrolling column-focus semantics.
        if self.is_scrolling_layout() {
            if let WMArgEnum::Float(f) = arg {
                if !f.is_finite() {
                    return Ok(());
                }
                let dir = if *f > 0.0 { -1 } else { 1 };
                return self.scrolling_focus_column(backend, &WMArgEnum::Int(dir));
            }
        }

        self.clear_current_layout_resize();

        let client_key = match self.get_selected_client_key() {
            Some(k) => k,
            None => return Ok(()),
        };

        if let WMArgEnum::Float(f0) = *arg {
            let current_fact = if let Some(client) = self.state.clients.get(client_key) {
                client.state.client_fact
            } else {
                return Ok(());
            };

            let Some(new_fact) = adjusted_client_factor(current_fact, f0) else {
                return Ok(());
            };

            if let Some(client) = self.state.clients.get_mut(client_key) {
                client.state.client_fact = new_fact;
                info!(
                    "[setcfact] Updated client_fact to {} for client '{}'",
                    new_fact, client.name
                );
            }
            self.arrange(backend, self.state.sel_mon);
            if let Some(mon) = self.state.sel_mon {
                self.broadcast_visible_window_states_on_monitor(backend, mon);
                self.broadcast_monitor_bar_ipc(backend, mon);
            }
        }

        Ok(())
    }

    pub fn movestack(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let direction = match *arg {
            WMArgEnum::Int(i) if i != 0 => i,
            _ => return Ok(()),
        };
        if self.is_scrolling_layout() {
            return self.scrolling_move_column(backend, arg);
        }

        let selected_client_key = self.get_selected_client_key().ok_or("No client selected")?;
        // A floating window has no tile slot to move. Swapping it with the
        // tiled neighbour the search wraps to reordered the tiles instead —
        // the master dropped to the bottom from a key pressed on a float —
        // and broke the tiled-first ordering new windows are inserted by.
        // `zoom` declines floating windows the same way.
        if !self.is_tiled_and_visible(selected_client_key) {
            return Ok(());
        }

        let target_client_key = if direction > 0 {
            self.find_next_tiled_client(selected_client_key)?
        } else {
            self.find_previous_tiled_client(selected_client_key)?
        };

        if let Some(target_key) = target_client_key.filter(|&key| key != selected_client_key) {
            self.swap_clients_in_monitor(selected_client_key, target_key)?;
            self.finish_tile_exchange(backend, selected_client_key, target_key);
        }
        Ok(())
    }

    /// Exchange just the focused tile and its directional peer. Leave focus
    /// history, floating windows and the other monitor's order untouched.
    pub(crate) fn swap_direction(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::core::layout::LayoutEnum;
        let Some((mon, selected, direction)) = self.directional_request(backend, arg)? else {
            return Ok(());
        };
        let layout = &*self.state.monitors[mon].lt;
        // A V-stack always recenters its focused client. Monocle and
        // fullscreen share one slot. Reordering there would be invisible.
        if !layout.is_tile() || layout.is_monocle() || *layout == LayoutEnum::VSTACK {
            return Ok(());
        }
        let swappable = |key| {
            self.is_tiled_and_visible(key)
                && !self.state.clients[key].state.is_fullscreen
                && !self.state.clients[key].state.is_pip
                && !self.state.clients[key].state.is_maximize_realized()
        };
        if !swappable(selected) {
            return Ok(());
        }
        let scrolling = *layout == LayoutEnum::SCROLLING;
        let target = if scrolling {
            self.scrolling_direction_target(direction)
                .filter(|&key| swappable(key))
        } else {
            self.directional_neighbor(mon, selected, direction, swappable)
        };
        let Some(peer) = target else { return Ok(()) };
        let order = self.get_monitor_clients(mon);
        if !order.contains(&selected) || !order.contains(&peer) {
            return Ok(());
        }
        if scrolling {
            if !self
                .scrolling_state_for_monitor_mut(mon)
                .is_some_and(|strip| strip.swap_focused_tile(selected, peer))
            {
                return Ok(());
            }
        } else {
            self.swap_clients_in_monitor(selected, peer)?;
        }
        self.finish_tile_exchange(backend, selected, peer);
        Ok(())
    }

    fn finish_tile_exchange(
        &mut self,
        backend: &mut dyn Backend,
        selected: ClientKey,
        peer: ClientKey,
    ) {
        self.arrange(backend, self.state.sel_mon);
        self.show_layout_exchange(
            backend,
            selected,
            peer,
            crate::backend::api::LayoutPreviewKind::Swap,
        );
        if let Some(mon) = self.state.sel_mon {
            self.broadcast_visible_window_states_on_monitor(backend, mon);
            self.broadcast_monitor_bar_ipc(backend, mon);
        }
        self.suppress_mouse_focus_until =
            Some(std::time::Instant::now() + std::time::Duration::from_millis(200));
    }

    pub(crate) fn is_tiled_and_visible(&self, client_key: ClientKey) -> bool {
        if let Some(client) = self.state.clients.get(client_key) {
            !client.state.is_floating
                && client.mon == self.state.sel_mon
                && self.is_application_focus_eligible(client_key)
                && self.is_client_visible_by_key(client_key)
        } else {
            false
        }
    }

    pub(crate) fn find_next_tiled_client(
        &self,
        current_key: ClientKey,
    ) -> Result<Option<ClientKey>, Box<dyn std::error::Error>> {
        let sel_mon_key = self.state.sel_mon.ok_or("No selected monitor")?;
        let client_list = self
            .state
            .monitor_clients
            .get(sel_mon_key)
            .ok_or("Monitor client list not found")?;

        let current_index = client_list
            .iter()
            .position(|&k| k == current_key)
            .ok_or("Current client not found in monitor list")?;

        for &client_key in &client_list[current_index + 1..] {
            if self.is_tiled_and_visible(client_key) {
                return Ok(Some(client_key));
            }
        }

        for &client_key in &client_list[..current_index] {
            if self.is_tiled_and_visible(client_key) {
                return Ok(Some(client_key));
            }
        }

        Ok(None)
    }

    pub(crate) fn find_previous_tiled_client(
        &self,
        current_key: ClientKey,
    ) -> Result<Option<ClientKey>, Box<dyn std::error::Error>> {
        let sel_mon_key = self.state.sel_mon.ok_or("No selected monitor")?;
        let client_list = self
            .state
            .monitor_clients
            .get(sel_mon_key)
            .ok_or("Monitor client list not found")?;

        let current_index = client_list
            .iter()
            .position(|&k| k == current_key)
            .ok_or("Current client not found in monitor list")?;

        for &client_key in client_list[..current_index].iter().rev() {
            if self.is_tiled_and_visible(client_key) {
                return Ok(Some(client_key));
            }
        }

        for &client_key in client_list[current_index + 1..].iter().rev() {
            if self.is_tiled_and_visible(client_key) {
                return Ok(Some(client_key));
            }
        }

        Ok(None)
    }

    pub(crate) fn swap_clients_in_monitor(
        &mut self,
        client1_key: ClientKey,
        client2_key: ClientKey,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let sel_mon_key = self.state.sel_mon.ok_or("No selected monitor")?;

        if let Some(client_list) = self.state.monitor_clients.get_mut(sel_mon_key) {
            let pos1 = client_list
                .iter()
                .position(|&k| k == client1_key)
                .ok_or("Client1 not found in monitor list")?;
            let pos2 = client_list
                .iter()
                .position(|&k| k == client2_key)
                .ok_or("Client2 not found in monitor list")?;

            client_list.swap(pos1, pos2);
        }
        // `monitor_stack` is the focus history, not the tile order: moving a
        // window must not make its swap partner the most recently focused
        // one, or Alt+Tab, closing a window and every `focus(None)` would go
        // to a window the user never chose.

        info!(
            "[swap_clients_in_monitor] Swapped clients {:?} and {:?}",
            client1_key, client2_key
        );
        Ok(())
    }

    pub fn zoom(
        &mut self,
        backend: &mut dyn Backend,
        _arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // info!("[zoom]");

        let sel_mon_key = match self.state.sel_mon {
            Some(key) => key,
            None => return Ok(()),
        };

        let selected_client_key = if let Some(monitor) = self.state.monitors.get(sel_mon_key) {
            monitor.sel
        } else {
            return Ok(());
        };

        let selected_client_key = match selected_client_key {
            Some(key) => key,
            None => return Ok(()), // 没有选中的客户端
        };

        if let Some(client) = self.state.clients.get(selected_client_key) {
            if client.state.is_floating {
                return Ok(()); // 浮动窗口不参与zoom
            }
        } else {
            return Ok(());
        }

        let first_tiled = self.nexttiled(sel_mon_key, None);

        let target_client_key = if Some(selected_client_key) == first_tiled {
            self.nexttiled(sel_mon_key, Some(selected_client_key))
        } else {
            Some(selected_client_key)
        };

        if let Some(client_key) = target_client_key {
            // Zoom changes the master/stack roles. A normalized resize saved
            // in the old role (including the untouched half-height captured
            // by a width resize) must not override the new native geometry.
            self.clear_current_layout_resize();
            self.pop(backend, client_key);
            if let Some(old_master) = first_tiled {
                self.show_layout_exchange(
                    backend,
                    client_key,
                    old_master,
                    crate::backend::api::LayoutPreviewKind::Promote,
                );
            }
        }
        self.broadcast_monitor_bar_ipc(backend, sel_mon_key);

        Ok(())
    }

    /// Alt+PageUp/PageDown: step to the neighbouring tag. The step is an
    /// ordinary `view` of that tag — per-tag layout, gaps and selection,
    /// the compositor transition, EWMH desktop and the `tag/view` IPC event
    /// all come from the one path, rather than a private copy that had
    /// drifted (it restored no per-tag gap, left `_NET_CURRENT_DESKTOP`
    /// stale and never told IPC subscribers).
    pub fn loopview(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        info!("[loopview]");
        let direction = match arg {
            WMArgEnum::Int(val) => *val,
            _ => return Ok(()),
        };
        if direction == 0 {
            return Ok(());
        }
        let next_tag = self.calculate_next_tag(direction);
        info!("[loopview] next_tag: {next_tag}, direction: {direction}");
        self.view(backend, &WMArgEnum::UInt(next_tag))
    }

    /// Alt+Tab, the classic hold-and-tap switcher: open the MRU list with the
    /// previous window pre-selected, walk it with further Tabs, and commit
    /// when the modifier comes back up. `direction` only decides which end
    /// the first selection lands on; stepping afterwards is the panel's own
    /// key path in `input_handler.rs`.
    pub fn window_switcher(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.begin_window_switcher(backend, arg, ListKind::WindowSwitcher)
    }

    /// Walk only the active application's windows, using the normal MRU
    /// gesture and its modifier, grab and commit safeguards.
    pub fn application_switcher(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.begin_window_switcher(backend, arg, ListKind::ApplicationSwitcher)
    }

    fn begin_window_switcher(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
        kind: ListKind,
    ) -> Result<(), Box<dyn std::error::Error>> {
        info!("[window_switcher] {kind:?}");

        let direction = match arg {
            WMArgEnum::Int(val) => *val,
            _ => return Ok(()),
        };
        if direction == 0 {
            return Ok(());
        }

        // Already open: a re-trigger (key repeat, or an IPC call) steps the
        // list instead of rebuilding it.
        if self.features.system_ui.is_window_switcher() {
            // An IPC step must not move the app under a held filter button.
            if self.switcher_header_held() {
                return Ok(());
            }
            self.features
                .system_ui
                .move_selection(direction.signum() as isize);
            self.sync_system_ui(backend);
            return Ok(());
        }
        // Another modal — a panel, expose, a capture — owns the session. The
        // switcher consumes every key once it is up, so it must never stack
        // on top of one of those. An error rather than a silent `Ok`: over
        // IPC a script must be able to tell that nothing opened.
        if self.features.has_active_feature() {
            return Err("window switcher: another panel or mode is active".into());
        }

        let entries = if kind == ListKind::ApplicationSwitcher {
            self.application_switcher_snapshot()
        } else {
            self.window_switcher_snapshot()
        };
        // The list leads with the selected monitor's stack, so its head is
        // the focused window — unless nothing is focused (the selected
        // monitor's tag is empty, or every window on it is minimized), in
        // which case the head already *is* the previous window.
        let focused = self.get_selected_client_key();
        let focused_is_first = entries
            .first()
            .is_some_and(|entry| Some(entry.client_key) == focused);
        let Some(selected) =
            switcher::initial_selection(entries.len(), direction, focused_is_first)
        else {
            return Ok(());
        };

        // Hosts without a panel opt into direct focus to avoid an invisible
        // modal grab. They still use the same guarded focus path.
        if backend.switcher_uses_direct_focus() {
            self.prepare_shell_interaction(backend, "window switcher")?;
            let entry = &entries[selected];
            let target = self.live_switcher_client(entry.window, entry.client_key);
            return self.apply_switcher_selection(backend, target);
        }

        // The gesture lives on the held modifier, but the pointer is grabbed
        // like every other clickable panel's: on X11 a plain click over the
        // focused client is delivered to that client unless the WM holds the
        // pointer, and the row a click lands on is drawn over exactly that
        // window. With the grab every press reaches `on_button_press`, which
        // commits a row or cancels.
        //
        // A pointer another client is holding (a drag in flight, a menu's
        // own grab) is the one case that must not cost the gesture: Alt+Tab
        // is a keyboard gesture first, so it opens keyboard-only rather than
        // refusing, and a click then does what it did before this grab.
        if !self.prepare_system_ui_deferrable(backend, "window switcher")? {
            log::info!("Shell: window switcher opens keyboard-only; the pointer is taken");
            self.prepare_system_ui(backend, "window switcher", SystemUiPointerGrab::None)?;
        }

        // Sampled after the grab landed: if the modifier is already back up,
        // its release went to someone else and waiting for it would wedge the
        // panel. Only the gesture modifiers count — letting go of Shift first
        // in Alt+Shift+Tab must not commit.
        let held = backend
            .input_ops()
            .query_pointer_root()
            .map(|(_, _, mask, _)| backend.key_ops().clean_mods(mask))
            .unwrap_or_default()
            & switcher::release_commit_mods();
        self.features.window_switcher_mods = held;

        self.install_window_cards(
            backend,
            &entries,
            kind == ListKind::ApplicationSwitcher,
            selected,
        );

        if held.is_empty() {
            // No commit modifier is down — a tap faster than the grab, or an
            // IPC call with no key held at all. The gesture is over before it
            // began: commit the row the direction picked and leave no panel
            // behind.
            self.commit_window_switcher(backend)?;
        }
        Ok(())
    }

    /// One candidate snapshot and one set of pointer and keyboard actions
    /// serve both modifier switching and the post-drop placement picker.
    pub(super) fn install_window_cards(
        &mut self,
        backend: &mut dyn Backend,
        entries: &[switcher::SwitcherEntry],
        application_only: bool,
        selected: usize,
    ) {
        let rows = entries
            .iter()
            .map(|entry| ListRow {
                key: entry.window.to_string(),
                text: switcher::switcher_row(entry),
                data: RowData::WindowSwitcher {
                    window: entry.window,
                    client_key: entry.client_key,
                },
            })
            .collect();
        // Resolved once at the gesture's start, per row: the switcher's rows
        // are a frozen snapshot, and the resolver's cache makes the repeated
        // classes of a long MRU list cheap. A window without a desktop entry
        // keeps a `None` and its generic glyph — never a hole.
        let row_icons = entries.iter().map(switcher::switcher_row_icon).collect();
        let viewport = self.system_ui_viewport();
        let scale = backend
            .compositor_control_center_scale(viewport)
            .unwrap_or(1.);
        let capacity = crate::backend::compositor_common::switcher_cards::capacity(
            viewport.width as f32 / scale,
        );
        self.features.switcher_app = None;
        self.features.switcher_groups = None;
        self.features.system_ui = crate::jwm::features::SystemUiState::switcher_with_icons(
            ListKind::SwitcherCards {
                application_only,
                capacity,
                editing: false,
                decision: None,
            },
            rows,
            row_icons,
            selected,
        );
        self.sync_system_ui(backend);
    }

    /// End the gesture on the highlighted row: close the panel, hand the
    /// grabs back, and focus the window, the way a tab-bar click does. A
    /// minimized row is restored through the shared transition and then
    /// focused like any other. A row whose window died, lost its tag, or
    /// failed its restore while the modifier was held degrades to a cancel.
    pub(crate) fn commit_window_switcher(
        &mut self,
        backend: &mut dyn Backend,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // The panel may have been handed over to another modal while the
        // modifier was held; that panel is not ours to close.
        if !self.features.system_ui.is_window_switcher() {
            return Ok(());
        }
        let selected = self
            .features
            .system_ui
            .selected_switcher_target()
            .and_then(|(window, key)| self.switcher_action_target(window, key));
        let proposal = self.features.snap_assist;
        self.close_system_ui(backend);
        if let Some(plan) = proposal {
            let Some(partner) = selected else {
                return Ok(());
            };
            if !CONFIG.load().behavior().snap_assist {
                return Ok(());
            }
            if !self.apply_snap_assist_pair(backend, &plan, partner, plan.left_share)? {
                backend.compositor_push_toast(crate::backend::api::ToastNotification {
                    title: "Cannot fit both windows".into(),
                    body: "Try another split or a different window.".into(),
                    urgency: 1,
                    timeout_ms: 2400,
                    ..Default::default()
                });
                return Ok(());
            }
            self.remember_snap_pair(backend, plan.anchor, partner);
        }
        self.apply_switcher_selection(backend, selected)
    }

    /// Shift+Enter is an explicit request to restore both windows of a
    /// minimized pair. Ordinary switcher confirmation keeps its single-window
    /// behavior and a stale pair cannot capture a different selected client.
    pub(crate) fn commit_window_switcher_pair(
        &mut self,
        backend: &mut dyn Backend,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if !self.features.system_ui.is_window_switcher() {
            return Ok(());
        }
        if self.features.snap_assist.is_some() {
            return self.commit_window_switcher(backend);
        }
        let selected = self
            .features
            .system_ui
            .selected_switcher_target()
            .and_then(|(window, key)| self.switcher_action_target(window, key));
        let group = self.snap_pair_current(backend).filter(|pair| {
            pair.minimized() && selected.is_some_and(|key| pair.members().contains(&key))
        });
        let Some(pair) = group else {
            return self.commit_window_switcher(backend);
        };
        self.close_system_ui(backend);
        if !self.minimize_snap_pair(backend, false)? {
            return Ok(());
        }
        let selected = selected.filter(|key| pair.members().contains(key));
        self.apply_switcher_selection(backend, selected)
    }

    fn apply_switcher_selection(
        &mut self,
        backend: &mut dyn Backend,
        selected: Option<ClientKey>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let disposition = switcher::commit_disposition(selected, |client_key| {
            // live_switcher_client checked identity, tags and output visibility.
            // Only minimized rows need an extra transition before focus.
            Some(if self.state.clients.get(client_key)?.state.is_hidden {
                switcher::CommitWindowState::Minimized
            } else {
                switcher::CommitWindowState::Visible
            })
        });
        let target = match disposition {
            switcher::CommitDisposition::Focus(key) => Some(key),
            switcher::CommitDisposition::RestoreAndFocus(key) => {
                // A failed restore degrades to cancel, never a different window.
                match self.set_client_minimized(backend, key, false) {
                    Ok(_) => Some(key),
                    Err(error) => {
                        warn!("[commit_window_switcher] could not restore {key:?}: {error}");
                        None
                    }
                }
            }
            switcher::CommitDisposition::Cancel => None,
        };
        if let Some(client_key) = target {
            self.focus(backend, Some(client_key))?;
            if let Some(mon_key) = self.state.sel_mon {
                self.last_stacking.remove(mon_key);
            }
            let _ = self.restack(backend, self.state.sel_mon);
            if let Some(mon_key) = self.state.sel_mon {
                self.broadcast_monitor_bar_ipc(backend, mon_key);
            }
            // Restoring and restacking re-tile under a pointer that did not
            // move; the crossing events that queues must not hand focus to
            // whatever window now sits under it and undo the choice. The
            // same window `reveal_and_focus` and the keyboard paths use.
            self.suppress_mouse_focus_until =
                Some(std::time::Instant::now() + std::time::Duration::from_millis(300));
        }
        Ok(())
    }

    /// End the gesture without touching focus.
    pub(crate) fn cancel_window_switcher(&mut self, backend: &mut dyn Backend) {
        if self.features.system_ui.is_window_switcher() {
            self.close_system_ui(backend);
        }
    }

    pub(crate) fn calculate_next_tag(&self, direction: i32) -> u32 {
        let current_tag = if let Some(sel_mon_key) = self.state.sel_mon {
            if let Some(monitor) = self.state.monitors.get(sel_mon_key) {
                monitor.get_active_tags()
            } else {
                warn!("[calculate_next_tag] Selected monitor not found");
                return 1; // 返回默认的第一个标签
            }
        } else {
            warn!("[calculate_next_tag] No monitor selected");
            return 1; // 返回默认的第一个标签
        };

        let current_tag_index = if current_tag == 0 {
            0 // 如果当前没有选中的tag，从第一个开始
        } else {
            current_tag.trailing_zeros() as usize
        };

        let max_tags = CONFIG.load().tags_length().max(1);
        let current_tag_index = current_tag_index % max_tags;
        let next_tag_index = if direction > 0 {
            (current_tag_index + 1) % max_tags
        } else {
            if current_tag_index == 0 {
                max_tags - 1
            } else {
                current_tag_index - 1
            }
        };
        let next_tag = 1 << next_tag_index;

        info!(
            "[calculate_next_tag] current_tag: {}, next_tag: {}, direction: {}",
            current_tag, next_tag, direction
        );

        next_tag
    }

    pub(crate) fn primary_tag_index(mask: u32) -> Option<usize> {
        if mask == 0 || mask == u32::MAX {
            return None;
        }
        Some(mask.trailing_zeros() as usize)
    }

    // Returns +1 for forward (higher tag), -1 for backward (lower tag).
    // Uses shortest circular direction to keep wrap-around natural.
    pub(crate) fn tag_switch_direction(old_mask: u32, new_mask: u32, tags_len: usize) -> i32 {
        let Some(old_idx) = Self::primary_tag_index(old_mask) else {
            return 1;
        };
        let Some(new_idx) = Self::primary_tag_index(new_mask) else {
            return 1;
        };
        if old_idx == new_idx || tags_len == 0 {
            return 1;
        }

        let direct = new_idx as i32 - old_idx as i32;
        let wrap_forward = direct + tags_len as i32;
        let wrap_backward = direct - tags_len as i32;

        // Pick the delta with smallest absolute distance.
        let mut best = direct;
        if wrap_forward.abs() < best.abs() {
            best = wrap_forward;
        }
        if wrap_backward.abs() < best.abs() {
            best = wrap_backward;
        }

        if best >= 0 { 1 } else { -1 }
    }

    pub fn view(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let ui = match arg {
            WMArgEnum::UInt(val) => *val,
            _ => return Ok(()),
        };
        let Some(monitor) = self.state.sel_mon else {
            return Ok(());
        };
        self.view_on_monitor(backend, monitor, ui)
    }

    /// Eva and directed workspace clients share the ordinary view transition.
    /// Changing a background output does not steal the selected output's focus.
    pub(crate) fn view_on_monitor(
        &mut self,
        backend: &mut dyn Backend,
        sel_mon_key: crate::core::models::MonitorKey,
        ui: u32,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let cfg = CONFIG.load();
        let target_mask = ui & cfg.tagmask();
        // No configured tag in the mask: `view_tag` would keep the tagset,
        // so everything below (refocus, arrange, EWMH, a `tag/view` event
        // naming tag 0) would run for nothing. IPC and gesture dispatch
        // already reject such masks; this covers every internal caller.
        if target_mask == 0 {
            return Ok(());
        }

        // 1. 检查是否无需切换
        if let Some(mon) = self.state.monitors.get(sel_mon_key) {
            if crate::core::workspace::WorkspaceManager::is_same_tag(mon, target_mask) {
                return Ok(());
            }
        }

        // Remember the outgoing tag's reservations before its visibility changes.
        let old_transition_work = self.monitor_work_area(sel_mon_key);

        // 2. 状态变更 (纯逻辑)
        let mut client_to_focus = None;
        let mut old_tag_mask = 0u32;
        let mut new_tag_mask = target_mask;
        if let Some(monitor) = self.state.monitors.get_mut(sel_mon_key) {
            old_tag_mask = monitor.get_active_tags();
            monitor.view_tag(target_mask, false); // false = not toggle, direct set
            new_tag_mask = monitor.get_active_tags();
            // 获取该 Tag 上次选中的 Client
            client_to_focus = monitor.get_selected_client_for_current_tag();
        }
        // pertag.sel 可能仍记录着已被移动到其它显示器或已销毁的窗口。若它已不属于
        // 当前显示器,丢弃它,让 focus() 在本显示器内回退选择,避免焦点跳到别的屏。
        if let Some(ck) = client_to_focus {
            let still_here = self.state.clients.get(ck).and_then(|c| c.mon) == Some(sel_mon_key);
            if !still_here {
                client_to_focus = None;
            }
        }
        self.update_sticky_tags(sel_mon_key);

        // 3. 副作用 (Backend / Arrange)
        // Notify compositor to capture old scene for slide transition
        let mut motion = tag_switch_motion(
            backend.has_compositor(),
            cfg.animation_enabled(),
            self.features.system_ui.is_active(),
            self.should_animate_tag_switch(sel_mon_key, old_tag_mask, new_tag_mask),
        );
        // The gesture already owns a source snapshot and its release easing.
        // Commit the real view exactly once without restarting either animation.
        if backend.compositor_workspace_swipe_active() {
            motion = TagSwitchMotion::Instant;
        }
        if motion == TagSwitchMotion::Transition {
            let direction =
                Self::tag_switch_direction(old_tag_mask, new_tag_mask, cfg.tags_length());
            if let Some(mon_rect) =
                self.transition_capture_rect_for_monitor(sel_mon_key, old_transition_work)
            {
                // The rect already excludes top/bottom/left/right chrome.
                backend.compositor_notify_tag_switch(
                    cfg.animation_duration(),
                    direction,
                    0,
                    mon_rect,
                );
            } else {
                // No overlap means there is no workspace to animate safely.
                motion = TagSwitchMotion::Layout;
            }
        }
        if self.state.sel_mon == Some(sel_mon_key) {
            self.focus(backend, client_to_focus)?;
        }
        self.suppress_layout_animation = motion != TagSwitchMotion::Layout;
        self.arrange(backend, Some(sel_mon_key));
        self.suppress_layout_animation = false;
        self.broadcast_visible_window_states_on_monitor(backend, sel_mon_key);
        self.broadcast_monitor_bar_ipc(backend, sel_mon_key);
        self.update_ewmh_desktop(backend)?;
        // Tag changed: re-resolve per-tag wallpapers in the compositor and
        // on the native root when the compositor is off.
        if old_tag_mask != new_tag_mask {
            self.refresh_compositor_monitors(backend);
            self.ensure_native_root_wallpaper(backend);
            self.refresh_wallpaper_theme();
        }

        self.broadcast_ipc_event(
            "tag/view",
            serde_json::json!({
                "tag": target_mask,
            }),
        );

        Ok(())
    }

    pub fn toggleview(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let ui = match arg {
            WMArgEnum::UInt(val) => *val,
            _ => return Ok(()),
        };
        let cfg = CONFIG.load();
        let mask = ui & cfg.tagmask();
        // Toggling no tag changes no tagset; skip the refocus and arrange
        // an empty mask would otherwise trigger (see `view`).
        if mask == 0 {
            return Ok(());
        }
        let sel_mon_key = self.state.sel_mon.ok_or("No monitor selected")?;
        let old_transition_work = self.monitor_work_area(sel_mon_key);

        let Some(monitor) = self.state.monitors.get_mut(sel_mon_key) else {
            return Ok(());
        };
        let old_tag_mask = monitor.get_active_tags();
        monitor.view_tag(mask, true);
        let new_tag_mask = monitor.get_active_tags();
        // The monitor rejects hiding every active tag. A rejected toggle
        // must not steal focus or rearrange the unchanged workspace.
        if new_tag_mask == old_tag_mask {
            return Ok(());
        }
        self.update_sticky_tags(sel_mon_key);

        // 2. 副作用
        // Notify compositor to capture old scene for slide transition
        let mut transitioning = false;
        if backend.has_compositor() {
            if cfg.animation_enabled()
                && self.should_animate_tag_switch(sel_mon_key, old_tag_mask, new_tag_mask)
            {
                let direction =
                    Self::tag_switch_direction(old_tag_mask, new_tag_mask, cfg.tags_length());
                if let Some(mon_rect) =
                    self.transition_capture_rect_for_monitor(sel_mon_key, old_transition_work)
                {
                    backend.compositor_notify_tag_switch(
                        cfg.animation_duration(),
                        direction,
                        0,
                        mon_rect,
                    );
                    transitioning = true;
                }
            }
        }
        self.focus(backend, None)?;
        self.suppress_layout_animation = transitioning;
        self.arrange(backend, Some(sel_mon_key));
        self.suppress_layout_animation = false;
        self.broadcast_visible_window_states_on_monitor(backend, sel_mon_key);
        self.broadcast_monitor_bar_ipc(backend, sel_mon_key);
        self.update_ewmh_desktop(backend)?;
        self.refresh_compositor_monitors(backend);
        self.ensure_native_root_wallpaper(backend);
        self.refresh_wallpaper_theme();

        Ok(())
    }

    pub fn toggletag(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        info!("[toggletag]");

        let sel_client_key = if let Some(sel_mon_key) = self.state.sel_mon {
            if let Some(monitor) = self.state.monitors.get(sel_mon_key) {
                monitor.sel
            } else {
                return Ok(());
            }
        } else {
            return Ok(());
        };

        let sel_client_key = match sel_client_key {
            Some(key) => key,
            None => return Ok(()),
        };

        if let WMArgEnum::UInt(ui) = *arg {
            let (current_tags, was_fullscreen) =
                if let Some(client) = self.state.clients.get(sel_client_key) {
                    (client.state.tags, client.state.is_fullscreen)
                } else {
                    warn!("[toggletag] Selected client {:?} not found", sel_client_key);
                    return Ok(());
                };

            let newtags = current_tags ^ (ui & CONFIG.load().tagmask());

            if newtags > 0 {
                if newtags == current_tags {
                    return Ok(());
                }
                if let Some(client) = self.state.clients.get_mut(sel_client_key) {
                    client.state.tags = newtags;
                } else {
                    return Ok(());
                }

                self.retarget_client_spawn_pin(backend, sel_client_key);
                self.setclienttagprop(backend, sel_client_key)?;

                self.focus(backend, None)?;
                // A focus transfer already refreshed all launcher rows.
                if self.get_selected_client_key() == Some(sel_client_key) {
                    self.refresh_launcher_window_location(sel_client_key);
                }
                self.arrange(backend, self.state.sel_mon);
                self.broadcast_window_state_ipc(backend, sel_client_key);
                if was_fullscreen {
                    if let Some(mk) = self.state.sel_mon {
                        self.broadcast_monitor_bar_ipc(backend, mk);
                    }
                }
            }
        }

        Ok(())
    }

    pub fn quit(
        &mut self,
        _backend: &mut dyn Backend,
        _arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // info!("[quit]");
        self.running.store(false, Ordering::SeqCst);
        Ok(())
    }

    pub fn setup(&mut self, backend: &mut dyn Backend) -> Result<(), Box<dyn std::error::Error>> {
        info!("[setup]");
        let _ = self.updategeom(backend);
        backend.register_wm("jwm")?;

        let mask = (EventMaskBits::SUBSTRUCTURE_REDIRECT
            | EventMaskBits::SUBSTRUCTURE_NOTIFY
            | EventMaskBits::STRUCTURE_NOTIFY
            | EventMaskBits::BUTTON_PRESS
            // Grab-less drag gestures on the root background (tab strip
            // reordering) need the release too, not just the press.
            | EventMaskBits::BUTTON_RELEASE
            | EventMaskBits::KEY_RELEASE
            | EventMaskBits::POINTER_MOTION
            | EventMaskBits::BUTTON_MOTION
            | EventMaskBits::ENTER_WINDOW
            | EventMaskBits::LEAVE_WINDOW
            | EventMaskBits::PROPERTY_CHANGE)
            .bits();

        let root = backend.root_window().expect("no root window");
        backend
            .cursor_provider()
            .apply(root, StdCursorKind::LeftPtr)?;
        backend
            .window_ops()
            .change_event_mask(backend.root_window().expect("no root window"), mask)?;
        self.grabkeys(backend)?;
        self.focus(backend, None)?;

        self.setup_initial_windows(backend)?;

        self.arrange(backend, None);
        self.broadcast_monitor_bar_all_monitors(backend);
        let _ = self.restack(backend, self.state.sel_mon);
        let _ = self.focus(backend, None);
        let _ = self.update_ewmh_desktop(backend);

        // Theme from the wallpaper the session starts on, not only from the
        // next change. The decode runs on a worker thread.
        self.refresh_wallpaper_theme();
        self.ensure_native_root_wallpaper(backend);

        backend.window_ops().flush()?;
        // Arranging and publishing the restored desktop can outlast the
        // adoption guard. Start its grace period after setup has completed.
        self.protect_restart_focus(backend);
        Ok(())
    }

    pub fn killclient(
        &mut self,
        backend: &mut dyn Backend,
        _arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        info!("[killclient]");
        let sel_client_key = match self.get_selected_client_key() {
            Some(k) => k,
            None => return Ok(()),
        };

        let client_win = if let Some(c) = self.state.clients.get(sel_client_key) {
            c.win
        } else {
            return Ok(());
        };

        info!("[killclient] Closing window {:?}", client_win);
        let res = backend.window_ops().close_window(client_win)?;
        if res == crate::backend::api::CloseResult::Forced {
            info!("[killclient] Force killed client");
        } else {
            info!("[killclient] Sent graceful close request");
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::focus_neighbor;
    use super::{
        ClientKey, TagSwitchMotion, adjusted_client_factor, tag_switch_motion,
        transition_capture_rect,
    };
    use crate::Jwm;
    use crate::config::CONFIG;
    use crate::core::types::Rect;

    #[test]
    fn tag_transition_excludes_each_bar_edge_from_both_snapshots() {
        let monitor = Rect::new(100, 50, 800, 600);
        for (workspace, expected) in [
            (Rect::new(100, 98, 800, 552), (100, 98, 800, 552)), // top
            (Rect::new(100, 50, 800, 552), (100, 50, 800, 552)), // bottom
            (Rect::new(148, 50, 752, 600), (148, 50, 752, 600)), // left
            (Rect::new(100, 50, 752, 600), (100, 50, 752, 600)), // right
        ] {
            assert_eq!(
                transition_capture_rect(monitor, Some(workspace), Some(workspace)),
                Some(expected)
            );
        }
    }

    #[test]
    fn tag_transition_keeps_both_tags_chrome_stationary_when_visibility_changes() {
        let monitor = Rect::new(0, 0, 1000, 800);
        // The outgoing tag reserves the top, the incoming tag the bottom.
        assert_eq!(
            transition_capture_rect(
                monitor,
                Some(Rect::new(0, 50, 1000, 750)),
                Some(Rect::new(0, 0, 1000, 750)),
            ),
            Some((0, 50, 1000, 700))
        );
        assert_eq!(
            transition_capture_rect(monitor, None, None),
            Some((0, 0, 1000, 800))
        );
        assert_eq!(
            transition_capture_rect(monitor, Some(Rect::new(0, 0, 0, 800)), None),
            None
        );
    }

    #[test]
    fn tag_transition_is_monitor_local_even_with_negative_offsets() {
        let monitor = Rect::new(-1920, -120, 1920, 1080);
        assert_eq!(
            transition_capture_rect(
                monitor,
                Some(Rect::new(-1872, -120, 1872, 1080)),
                Some(Rect::new(-1920, -120, 1920, 1032)),
            ),
            Some((-1872, -120, 1872, 1032))
        );
        assert_eq!(
            transition_capture_rect(monitor, Some(Rect::new(0, 0, 100, 100)), None),
            None
        );
    }

    #[test]
    fn a_tag_jump_slides_only_with_no_shell_panel_on_screen() {
        use TagSwitchMotion::{Instant, Layout, Transition};
        // The ordinary jump with the compositor, animations and a change in
        // what shows: the slide.
        assert_eq!(tag_switch_motion(true, true, false, true), Transition);
        // No compositor, animations off, or nothing changes on screen: the
        // arrange's own policy.
        assert_eq!(tag_switch_motion(false, true, false, true), Layout);
        assert_eq!(tag_switch_motion(true, false, false, true), Layout);
        assert_eq!(tag_switch_motion(true, true, false, false), Layout);
        // A commit from an open panel (the tags overview's Return, digit or
        // click) never slides: the presented frame the transition would
        // slide out is the scrim and the card. It lands at once instead.
        assert_eq!(tag_switch_motion(true, true, true, true), Instant);
        assert_eq!(tag_switch_motion(false, false, true, false), Instant);
    }

    #[test]
    fn view_and_toggleview_reconcile_the_primary_wallpaper_palette_source() {
        use crate::jwm::features::connectivity::BackgroundJob;
        use crate::jwm::features::monitor_lock::test_support::{
            LockSpyBackend, jwm_on_two_monitors,
        };
        use crate::jwm::features::wallpaper_colors::Palette;
        use crate::jwm::types::WMArgEnum;
        for toggle in [false, true] {
            let mut backend = LockSpyBackend::new();
            let mut jwm = jwm_on_two_monitors(&mut backend);
            let primary = jwm.state.monitor_order[0];
            jwm.state.sel_mon = Some(primary);
            let before = jwm.state.monitors[primary].get_active_tags();
            let target = (0..CONFIG.load().tags_length())
                .map(|tag| 1_u32 << tag)
                .find(|bit| before & bit == 0)
                .expect("another configured tag");
            let (job, finish) = BackgroundJob::controlled_for_test();
            jwm.features.themed_wallpaper = "jwm:obsolete-palette-source".into();
            jwm.features.wallpaper_theme = Some(job);

            if toggle {
                jwm.toggleview(&mut backend, &WMArgEnum::UInt(target))
                    .unwrap();
            } else {
                jwm.view(&mut backend, &WMArgEnum::UInt(target)).unwrap();
            }

            assert_ne!(jwm.state.monitors[primary].get_active_tags(), before);
            let status = jwm.wallpaper_theme_json();
            let expected = if CONFIG.load().behavior().wallpaper_colors {
                status["source_wallpaper"].as_str().unwrap()
            } else {
                ""
            };
            assert_eq!(jwm.features.themed_wallpaper, expected);
            // Publishing the obsolete result afterwards has no ownership in
            // the current theme slot and cannot retint the changed workspace.
            finish(Some(Palette {
                accent: [0.8, 0.3, 0.2],
                secondary: [0.8, 0.6, 0.2],
            }));
            assert_eq!(jwm.features.themed_wallpaper, expected);
        }
    }

    /// A mask with no configured tag in it names nothing to show. Before
    /// the guard, `view` still refocused the per-tag selection (restacking
    /// it), arranged, rewrote the EWMH desktop and broadcast `tag/view` with
    /// tag 0; `toggleview` refocused the top of the stack. The same applies
    /// when toggling off the entire active mask, which `view_tag` rejects.
    #[test]
    fn no_op_workspace_views_leave_tags_focus_and_stack_untouched() {
        use crate::backend::common_define::WindowId;
        use crate::core::models::WMClient;
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};
        use crate::jwm::types::WMArgEnum;

        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").expect("test jwm");
        let monitor = jwm
            .state
            .sel_mon
            .expect("the output became the selected monitor");
        let tags = jwm.state.monitors[monitor].get_active_tags();
        let mut keys = Vec::new();
        for raw in [0x7a01_u64, 0x7a02] {
            let mut client = WMClient::new(WindowId::from_raw(raw));
            client.mon = Some(monitor);
            client.state.tags = tags;
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, monitor);
            keys.push(key);
        }
        // The second attach heads the stack; the per-tag selection is the
        // other one, so any refocus shows up as a restack or a new selection.
        let selected = keys[0];
        jwm.state.monitors[monitor].set_selected_client_for_current_tag(Some(selected));
        let stack_before = jwm.state.monitor_stack[monitor].clone();
        assert_eq!(stack_before.first(), Some(&keys[1]));
        let tagset_before = jwm.state.monitors[monitor].tag_set;
        let sel_tags_before = jwm.state.monitors[monitor].sel_tags;
        let untouched = |jwm: &Jwm| {
            let monitor_state = &jwm.state.monitors[monitor];
            assert_eq!(monitor_state.tag_set, tagset_before);
            assert_eq!(monitor_state.sel_tags, sel_tags_before);
            assert_eq!(jwm.state.monitor_stack[monitor], stack_before);
            assert_eq!(
                monitor_state.get_selected_client_for_current_tag(),
                Some(selected)
            );
        };

        // Bit 31 is past the default nine tags, so it masks to nothing.
        assert!(CONFIG.load().tagmask() & (1 << 31) == 0);
        for mask in [0, 1 << 31] {
            jwm.view(&mut backend, &WMArgEnum::UInt(mask))
                .expect("an empty view is a no-op");
            untouched(&jwm);
            jwm.toggleview(&mut backend, &WMArgEnum::UInt(mask))
                .expect("an empty toggleview is a no-op");
            untouched(&jwm);
        }

        assert_ne!(tags, 0);
        jwm.toggleview(&mut backend, &WMArgEnum::UInt(tags))
            .expect("hiding every active tag is rejected without refocusing");
        untouched(&jwm);
    }

    #[test]
    fn the_window_switcher_asks_for_the_pointer_like_every_clickable_panel() {
        // X11 delivers a plain click over the focused client to that client
        // unless the WM holds the pointer, and the switcher's rows are drawn
        // over exactly that window; "clicking a row commits" needs the grab
        // every other clickable panel takes. Pinned at the source, since no
        // headless test reaches X11 event routing.
        let source = include_str!("navigation.rs");
        let start = source
            .find("pub fn window_switcher(")
            .expect("the switcher opener");
        let end = source[start..]
            .find("pub(crate) fn commit_window_switcher(")
            .expect("the commit follows the opener")
            + start;
        let opener = &source[start..end];
        let grabbed = format!(
            "prepare_system_ui_deferrable(backend, {:?})",
            "window switcher"
        );
        let asked_at = opener
            .find(&grabbed)
            .expect("the switcher must ask for the button grab");
        // The keyboard-only open survives only as the fallback for a pointer
        // some other client is holding, never as the first choice.
        let ungrabbed = format!("SystemUiPointerGrab::{}", "None");
        for (index, _) in opener.match_indices(&ungrabbed) {
            assert!(
                index > asked_at,
                "the keyboard-only open is only the fallback"
            );
        }
    }

    #[test]
    fn client_factor_adjustment_rejects_non_finite_state_and_input() {
        assert_eq!(adjusted_client_factor(1.0, 0.25), Some(1.25));
        assert_eq!(adjusted_client_factor(2.0, 0.0), Some(1.0));
        assert_eq!(adjusted_client_factor(1.0, f32::NAN), None);
        assert_eq!(adjusted_client_factor(f32::NAN, 0.1), None);
        assert_eq!(adjusted_client_factor(1.0, f32::INFINITY), None);
        assert_eq!(adjusted_client_factor(f32::MAX, f32::MAX), None);
        assert_eq!(adjusted_client_factor(0.25, -0.01), None);
        assert_eq!(adjusted_client_factor(4.0, 0.01), None);
    }

    #[test]
    fn primary_tag_index_basics() {
        // Empty and "all tags" masks are ambiguous → None.
        assert_eq!(Jwm::primary_tag_index(0), None);
        assert_eq!(Jwm::primary_tag_index(u32::MAX), None);
        // Single-bit masks map to their bit position.
        assert_eq!(Jwm::primary_tag_index(0b0001), Some(0));
        assert_eq!(Jwm::primary_tag_index(0b0100), Some(2));
        // Multi-bit mask resolves to the lowest set bit (trailing zeros).
        assert_eq!(Jwm::primary_tag_index(0b0110), Some(1));
    }

    #[test]
    fn tag_switch_direction_forward_and_backward() {
        let len = 9;
        // tag 1 (idx 0) → tag 2 (idx 1): forward.
        assert_eq!(Jwm::tag_switch_direction(0b001, 0b010, len), 1);
        // tag 4 (idx 2) → tag 2 (idx 1): backward.
        assert_eq!(Jwm::tag_switch_direction(0b100, 0b010, len), -1);
    }

    #[test]
    fn tag_switch_direction_wraps_shortest_path() {
        let len = 9;
        // idx 8 → idx 0: direct delta -8, wrap-forward +1 is shorter → forward.
        let last = 1u32 << 8;
        assert_eq!(Jwm::tag_switch_direction(last, 0b1, len), 1);
        // idx 0 → idx 8: direct +8, wrap-backward -1 is shorter → backward.
        assert_eq!(Jwm::tag_switch_direction(0b1, last, len), -1);
    }

    #[test]
    fn tag_switch_direction_edge_cases() {
        // Same tag → defaults to forward (1).
        assert_eq!(Jwm::tag_switch_direction(0b010, 0b010, 9), 1);
        // Invalid masks → defaults to forward (1).
        assert_eq!(Jwm::tag_switch_direction(0, 0b010, 9), 1);
        assert_eq!(Jwm::tag_switch_direction(0b010, u32::MAX, 9), 1);
        // tags_len 0 → forward.
        assert_eq!(Jwm::tag_switch_direction(0b001, 0b010, 0), 1);
    }

    #[test]
    fn focus_cycle_matches_tiled_then_floating_order_for_every_small_stack() {
        use slotmap::SlotMap;
        let mut clients = SlotMap::<ClientKey, ()>::with_key();
        let keys: [_; 5] = std::array::from_fn(|_| clients.insert(()));
        // Each position is absent, tiled or floating. Compare both directions
        // with the explicit cycle, including interleaved and singleton groups.
        for mut mask in 0..3_u32.pow(keys.len() as u32) {
            let visible: Vec<_> = keys
                .into_iter()
                .filter_map(|key| {
                    let state = mask % 3;
                    mask /= 3;
                    (state != 0).then_some((key, state == 2))
                })
                .collect();
            let mut cycle = visible.clone();
            cycle.sort_by_key(|&(_, floating)| floating);
            let len = cycle.len();
            for (i, &(key, floating)) in cycle.iter().enumerate() {
                let neighbor = |j: usize| (len > 1).then(|| cycle[j % len].0);
                assert_eq!(
                    focus_neighbor(key, floating, visible.iter().copied()),
                    neighbor(i + 1)
                );
                assert_eq!(
                    focus_neighbor(key, floating, visible.iter().rev().copied()),
                    neighbor(i + len - 1)
                );
            }
        }
    }

    #[test]
    fn missing_selection_prefers_the_other_group_then_wraps() {
        let mut clients = slotmap::SlotMap::<ClientKey, ()>::with_key();
        let [gone, tile, float] = std::array::from_fn(|_| clients.insert(()));
        let both = [(tile, false), (float, true)];
        assert_eq!(focus_neighbor(gone, false, both.into_iter()), Some(float));
        assert_eq!(focus_neighbor(gone, true, both.into_iter()), Some(tile));
        assert_eq!(
            focus_neighbor(gone, false, [(tile, false)].into_iter()),
            Some(tile)
        );
        assert_eq!(focus_neighbor(gone, true, std::iter::empty()), None);
    }
}

#[cfg(test)]
mod tile_order_tests {
    use crate::Jwm;
    use crate::backend::common_define::WindowId;
    use crate::core::models::{ClientKey, WMClient};
    use crate::jwm::MonitorKey;
    use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};
    use crate::jwm::types::WMArgEnum;

    fn add(jwm: &mut Jwm, monitor: MonitorKey, raw: u64, floating: bool) -> ClientKey {
        let tags = jwm.state.monitors[monitor].get_active_tags();
        let mut client = WMClient::new(WindowId::from_raw(raw));
        client.class = format!("App{raw}");
        client.mon = Some(monitor);
        client.state.tags = tags;
        client.state.is_floating = floating;
        client.geometry.w = 400;
        client.geometry.h = 300;
        let key = jwm.insert_client(client);
        jwm.attach_to_monitor(key, monitor);
        key
    }

    fn setup() -> (DisplaySpyBackend, Jwm, MonitorKey) {
        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        let jwm = Jwm::new_with_runtime_backend(&mut backend, "test").expect("test jwm");
        let monitor = jwm.state.monitor_order[0];
        (backend, jwm, monitor)
    }

    #[test]
    fn directional_swap_exchanges_only_tiles_without_moving_focus_or_mru() {
        use crate::core::layout::LayoutEnum;
        // A wide output can choose a three-column grid for four clients.
        // Use a square output so B is the rightmost cell on A's row.
        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1080, 1080)]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let mon = jwm.state.monitor_order[0];
        jwm.state.monitors[mon].lt = std::rc::Rc::new(LayoutEnum::GRID);
        let [a, b, c, d] = [1, 2, 3, 4].map(|id| add(&mut jwm, mon, id, false));
        let floating = add(&mut jwm, mon, 5, true);
        let hidden = add(&mut jwm, mon, 6, false);
        jwm.state.clients[hidden].state.is_hidden = true;
        jwm.focus(&mut backend, Some(a)).unwrap();
        jwm.arrange(&mut backend, Some(mon));
        let position = |wm: &Jwm, key: ClientKey| {
            let g = &wm.state.clients[key].geometry;
            (g.x, g.y)
        };
        let origin = position(&jwm, a);
        let target = position(&jwm, b);
        assert!(origin.0 < target.0 && origin.1 == target.1);
        // Both an overlay and a parked tile would be closer than the peer.
        for key in [floating, hidden] {
            let g = &mut jwm.state.clients[key].geometry;
            g.x = origin.0 + 20;
            g.y = origin.1;
        }
        let order = jwm.get_monitor_clients(mon).to_vec();
        let stack = jwm.get_monitor_stack(mon).to_vec();
        for (direction, expected) in [
            ("left", origin),
            ("right", target),
            ("right", target),
            ("left", origin),
        ] {
            jwm.swap_direction(&mut backend, &WMArgEnum::StringVec(vec![direction.into()]))
                .unwrap();
            assert_eq!(jwm.get_selected_client_key(), Some(a));
            assert_eq!(jwm.get_monitor_stack(mon), stack);
            assert_eq!(position(&jwm, a), expected);
            assert_eq!(
                position(&jwm, b),
                if expected == origin { target } else { origin }
            );
            assert_eq!(&jwm.get_monitor_clients(mon)[2..4], &[c, d]);
        }
        assert_eq!(jwm.get_monitor_clients(mon), order);
        assert_eq!(position(&jwm, floating), (origin.0 + 20, origin.1));
    }

    #[test]
    fn directional_swap_preserves_ineligible_and_modal_layouts() {
        use crate::core::layout::LayoutEnum;
        let (mut backend, mut jwm, mon) = setup();
        let a = add(&mut jwm, mon, 1, false);
        let b = add(&mut jwm, mon, 2, false);
        jwm.state.clients[b].geometry.x = 600;
        jwm.focus(&mut backend, Some(a)).unwrap();
        let order = jwm.get_monitor_clients(mon).to_vec();
        let right = WMArgEnum::StringVec(vec!["right".into()]);
        for layout in [
            LayoutEnum::FLOAT,
            LayoutEnum::FULLSCREEN,
            LayoutEnum::MONOCLE,
            LayoutEnum::VSTACK,
        ] {
            jwm.state.monitors[mon].lt = std::rc::Rc::new(layout);
            jwm.swap_direction(&mut backend, &right).unwrap();
            assert_eq!(jwm.get_monitor_clients(mon), order);
        }
        jwm.state.monitors[mon].lt = std::rc::Rc::new(LayoutEnum::TILE);
        for condition in 0..6 {
            jwm.state.clients[a].state.is_floating = condition == 0;
            jwm.state.clients[b].state.is_fullscreen = condition == 1;
            jwm.state.clients[b].state.tags = if condition == 2 { 2 } else { 1 };
            jwm.state.clients[b].mon = (condition != 3).then_some(mon);
            jwm.features.screenshot.active = condition == 4;
            if condition == 5 {
                assert!(
                    jwm.features
                        .monitor_lock
                        .lock(jwm.state.monitors[mon].num, (0, 0, 1920, 1080))
                );
            }
            jwm.swap_direction(&mut backend, &right).unwrap();
            assert_eq!(jwm.get_monitor_clients(mon), order);
            assert_eq!(jwm.get_selected_client_key(), Some(a));
        }
    }

    #[test]
    fn zero_step_and_hidden_selection_cannot_reorder_tiles() {
        let (mut backend, mut jwm, monitor) = setup();
        let selected = add(&mut jwm, monitor, 0x101, false);
        add(&mut jwm, monitor, 0x102, false);
        jwm.state.monitors[monitor].sel = Some(selected);
        let before = jwm.state.monitor_clients[monitor].clone();
        jwm.movestack(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert_eq!(jwm.state.monitor_clients[monitor], before);
        jwm.state.clients[selected].state.is_hidden = true;
        jwm.movestack(&mut backend, &WMArgEnum::Int(-1)).unwrap();
        assert_eq!(jwm.state.monitor_clients[monitor], before);
    }

    #[test]
    fn focus_and_move_skip_inactive_minimized_and_detached_windows() {
        let (mut backend, mut jwm, monitor) = setup();
        let [a, inactive, hidden, detached, b] =
            [1, 2, 3, 4, 5].map(|id| add(&mut jwm, monitor, id, false));
        jwm.state.monitors[monitor].sel = Some(a);
        jwm.state.monitor_clients[monitor] = vec![a, inactive, hidden, detached, b];
        jwm.state.clients[inactive].state.tags = 0;
        jwm.state.clients[hidden].state.is_hidden = true;
        jwm.state.clients[detached].mon = None;
        for step in [1, -1] {
            assert_eq!(jwm.adjacent_visible_client(step).unwrap(), Some(b));
        }
        jwm.movestack(&mut backend, &WMArgEnum::Int(1)).unwrap();
        assert_eq!(
            jwm.state.monitor_clients[monitor],
            [b, inactive, hidden, detached, a]
        );
    }

    #[test]
    fn moving_a_tile_keeps_the_focus_history() {
        let (mut backend, mut jwm, monitor) = setup();
        let a = add(&mut jwm, monitor, 0x101, false);
        let b = add(&mut jwm, monitor, 0x102, false);
        let c = add(&mut jwm, monitor, 0x103, false);
        jwm.state.sel_mon = Some(monitor);
        jwm.state.monitors[monitor].sel = Some(a);
        jwm.state.monitor_stack[monitor] = vec![a, c, b];
        let order_before: Vec<_> = jwm.state.monitor_clients[monitor].clone();

        jwm.movestack(&mut backend, &WMArgEnum::Int(1)).unwrap();

        assert_ne!(
            jwm.state.monitor_clients[monitor], order_before,
            "the tiles moved"
        );
        assert_eq!(
            jwm.state.monitor_stack[monitor],
            vec![a, c, b],
            "the swap partner did not become the most recent focus"
        );
    }

    #[test]
    fn movestack_on_a_floating_window_leaves_the_tiles_alone() {
        let (mut backend, mut jwm, monitor) = setup();
        let _t1 = add(&mut jwm, monitor, 0x201, false);
        let _t2 = add(&mut jwm, monitor, 0x202, false);
        let floating = add(&mut jwm, monitor, 0x203, true);
        jwm.state.sel_mon = Some(monitor);
        jwm.state.monitors[monitor].sel = Some(floating);
        let order_before: Vec<_> = jwm.state.monitor_clients[monitor].clone();

        for direction in [1, -1] {
            jwm.movestack(&mut backend, &WMArgEnum::Int(direction))
                .unwrap();
            assert_eq!(jwm.state.monitor_clients[monitor], order_before);
        }
    }

    #[test]
    fn zoom_recomputes_master_height_instead_of_retaining_the_stack_resize() {
        for resize in [None, Some(true), Some(false)] {
            let (mut backend, mut jwm, monitor) = setup();
            jwm.state.monitors[monitor].lt =
                std::rc::Rc::new(crate::core::layout::LayoutEnum::TILE);
            jwm.state.monitors[monitor].layout.n_master = 1;
            let master = add(&mut jwm, monitor, 0x301, false);
            let promoted = add(&mut jwm, monitor, 0x302, false);
            let _other = add(&mut jwm, monitor, 0x303, false);
            jwm.arrange(&mut backend, Some(monitor));
            let native_master = jwm.state.clients[master].rect();
            assert!(jwm.state.clients[promoted].geometry.h < native_master.3);
            jwm.state.monitors[monitor].sel = Some(promoted);

            if let Some(horizontal) = resize {
                if horizontal {
                    jwm.resize_horizontal(&mut backend, &WMArgEnum::Float(-0.025))
                        .unwrap();
                } else {
                    jwm.resize_vertical(&mut backend, &WMArgEnum::Float(-0.025))
                        .unwrap();
                }
                let scope = jwm.layout_resize_scope(monitor).unwrap();
                assert_eq!(
                    jwm.state.monitors[monitor].layout_resizes[&scope]
                        .intent
                        .unwrap()
                        .client,
                    promoted
                );
            }

            jwm.zoom(&mut backend, &WMArgEnum::Int(0)).unwrap();
            assert_eq!(jwm.nexttiled(monitor, None), Some(promoted));
            assert_eq!(
                jwm.state.clients[promoted].rect(),
                native_master,
                "resize={resize:?}"
            );
            jwm.arrange(&mut backend, Some(monitor));
            assert_eq!(
                jwm.state.clients[promoted].rect(),
                native_master,
                "repeated arrange, resize={resize:?}"
            );
        }
    }

    #[test]
    fn zoom_from_a_resized_master_refits_both_master_and_stack() {
        let (mut backend, mut jwm, monitor) = setup();
        jwm.state.monitors[monitor].lt = std::rc::Rc::new(crate::core::layout::LayoutEnum::TILE);
        jwm.state.monitors[monitor].layout.n_master = 1;
        let master = add(&mut jwm, monitor, 0x401, false);
        let next = add(&mut jwm, monitor, 0x402, false);
        let other = add(&mut jwm, monitor, 0x403, false);
        jwm.arrange(&mut backend, Some(monitor));
        let native_master = jwm.state.clients[master].rect();
        let native_stack = jwm.state.clients[next].rect();
        let native_other = jwm.state.clients[other].rect();
        jwm.state.monitors[monitor].sel = Some(master);
        jwm.resize_vertical(&mut backend, &WMArgEnum::Float(-0.1))
            .unwrap();
        assert!(jwm.state.clients[master].geometry.h < native_master.3);

        jwm.zoom(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert_eq!(jwm.nexttiled(monitor, None), Some(next));
        assert_eq!(jwm.state.clients[next].rect(), native_master);
        assert_eq!(jwm.state.clients[master].rect(), native_stack);
        assert_eq!(jwm.state.clients[other].rect(), native_other);
    }

    #[test]
    fn zoom_noop_preserves_the_current_resize() {
        for select_float in [false, true] {
            let (mut backend, mut jwm, monitor) = setup();
            jwm.state.monitors[monitor].lt =
                std::rc::Rc::new(crate::core::layout::LayoutEnum::TILE);
            let tile = add(&mut jwm, monitor, 0x501, false);
            let float = add(&mut jwm, monitor, 0x502, true);
            jwm.arrange(&mut backend, Some(monitor));
            jwm.state.monitors[monitor].sel = Some(tile);
            jwm.resize_vertical(&mut backend, &WMArgEnum::Float(-0.1))
                .unwrap();
            let before = jwm.state.monitors[monitor].layout_resizes.clone();
            assert!(!before.is_empty());
            let rect = jwm.state.clients[tile].rect();
            jwm.state.monitors[monitor].sel = Some(if select_float { float } else { tile });
            jwm.zoom(&mut backend, &WMArgEnum::Int(0)).unwrap();
            assert_eq!(jwm.state.clients[tile].rect(), rect);
            assert_eq!(jwm.state.monitors[monitor].layout_resizes, before);
        }
    }
}
