// Scrolling layout operations

use crate::backend::api::Backend;
use crate::core::directional_focus::Direction;
use crate::core::layout::LayoutEnum;
use crate::core::models::{ClientKey, MonitorKey};
use crate::jwm::Jwm;
use crate::jwm::types::WMArgEnum;

enum FocusStep {
    Column,
    Row,
}

// Traverse only the requested side, without wrapping or building a temporary
// list. The direction comes from key bindings and IPC and need not be ±1.
fn neighbor(
    count: usize,
    current: usize,
    direction: i32,
    find: impl FnMut(usize) -> Option<ClientKey>,
) -> Option<ClientKey> {
    match direction.cmp(&0) {
        std::cmp::Ordering::Greater => (current + 1..count).find_map(find),
        std::cmp::Ordering::Less => (0..current).rev().find_map(find),
        std::cmp::Ordering::Equal => None,
    }
}

impl Jwm {
    pub(in crate::jwm) fn scrolling_direction_target(
        &self,
        direction: Direction,
    ) -> Option<ClientKey> {
        let (axis, delta) = match direction {
            Direction::Left => (FocusStep::Column, -1),
            Direction::Right => (FocusStep::Column, 1),
            Direction::Up => (FocusStep::Row, -1),
            Direction::Down => (FocusStep::Row, 1),
        };
        self.scrolling_focus_target(axis, &WMArgEnum::Int(delta))
            .map(|(_, key)| key)
    }

    /// The strip is a layout snapshot. A minimize, move or close can reach
    /// policy before the next arrange rebuilds its columns. Never hand a
    /// stale target to focus(), which would fall back to an unrelated window.
    fn scrolling_focus_target(
        &self,
        step: FocusStep,
        arg: &WMArgEnum,
    ) -> Option<(MonitorKey, ClientKey)> {
        let WMArgEnum::Int(direction) = *arg else {
            return None;
        };
        let mon_key = self.state.sel_mon?;
        let monitor = self.state.monitors.get(mon_key)?;
        if direction == 0
            || *monitor.lt != LayoutEnum::SCROLLING
            || self.monitor_key_is_locked(mon_key)
        {
            return None;
        }
        let selected = monitor.sel?;
        let current = self.state.clients.get(selected)?;
        if current.mon != Some(mon_key)
            || !self.is_client_visible_on_monitor(selected, mon_key)
            || !self.is_application_focus_eligible(selected)
            || (current.state.is_fullscreen
                && crate::config::CONFIG.load().behavior().lock_fullscreen)
        {
            return None;
        }
        let state = self.scrolling_state_for_monitor(mon_key)?;
        let eligible = |&key: &ClientKey| key != selected && self.is_tiled_and_visible(key);
        let target = match step {
            FocusStep::Column => {
                // A floating dialog doesn't move the strip. Continue from
                // the column actually centered behind it, not column zero.
                let index = if current.state.is_floating {
                    state.focused_column_index()?
                } else {
                    state
                        .columns
                        .iter()
                        .position(|col| col.contains(&selected))?
                };
                neighbor(state.columns.len(), index, direction, |i| {
                    state
                        .target_for_column(i)
                        .filter(eligible)
                        .or_else(|| state.columns[i].iter().copied().find(eligible))
                })
            }
            FocusStep::Row => {
                if current.state.is_floating {
                    return None;
                }
                let (column, row) = state.columns.iter().find_map(|column| {
                    column
                        .iter()
                        .position(|&key| key == selected)
                        .map(|i| (column, i))
                })?;
                neighbor(column.len(), row, direction, |i| {
                    eligible(&column[i]).then_some(column[i])
                })
            }
        }?;
        Some((mon_key, target))
    }

    pub(crate) fn scrolling_default_column_width_for_client(
        &self,
        client_key: ClientKey,
    ) -> Option<f32> {
        let client = self.state.clients.get(client_key)?;
        scrolling_column_width_rule_for_window(
            &client.name,
            &client.class,
            &client.instance,
            &crate::config::CONFIG
                .load()
                .behavior()
                .scrolling_column_width_rules,
        )
    }

    /// Focus the column to the left/right of the current one
    pub(crate) fn scrolling_focus_column(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if let Some((mon_key, target)) = self.scrolling_focus_target(FocusStep::Column, arg) {
            // focus() records column history only after the backend accepts.
            self.focus(backend, Some(target))?;
            self.arrange(backend, Some(mon_key));
            self.broadcast_visible_window_states_on_monitor(backend, mon_key);
            self.broadcast_monitor_bar_ipc(backend, mon_key);
        }
        Ok(())
    }

    /// Move the current column left/right
    pub(crate) fn scrolling_move_column(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if !self.is_scrolling_layout() {
            return Ok(());
        }
        let direction = match *arg {
            WMArgEnum::Int(i) if i != 0 => i,
            _ => return Ok(()),
        };

        let mon_key = match self.state.sel_mon {
            Some(k) => k,
            None => return Ok(()),
        };

        let sel = self.state.monitors.get(mon_key).and_then(|m| m.sel);
        let state = match self.scrolling_state_for_monitor_mut(mon_key) {
            Some(s) => s,
            None => return Ok(()),
        };
        let cur_col = match sel.and_then(|k| state.columns.iter().position(|col| col.contains(&k)))
        {
            Some(c) => c,
            None => return Ok(()),
        };

        let n_cols = state.columns.len();
        let new_col = if direction > 0 {
            if cur_col + 1 >= n_cols {
                return Ok(());
            }
            cur_col + 1
        } else {
            if cur_col == 0 {
                return Ok(());
            }
            cur_col - 1
        };

        state.swap_columns(cur_col, new_col);
        self.arrange(backend, Some(mon_key));
        self.broadcast_visible_window_states_on_monitor(backend, mon_key);
        self.broadcast_monitor_bar_ipc(backend, mon_key);
        Ok(())
    }

    /// Resize only the focused column. This gives scrolling layout an extra
    /// dimension of control beyond the global layout ratio.
    pub(crate) fn scrolling_set_column_width(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if !self.is_scrolling_layout() {
            return Ok(());
        }
        let delta = match *arg {
            WMArgEnum::Float(f) if f.is_finite() => f,
            _ => return Ok(()),
        };

        let mon_key = match self.state.sel_mon {
            Some(k) => k,
            None => return Ok(()),
        };

        let sel = self.state.monitors.get(mon_key).and_then(|m| m.sel);
        let state = match self.scrolling_state_for_monitor_mut(mon_key) {
            Some(s) => s,
            None => return Ok(()),
        };

        let cur_col = match sel.and_then(|k| state.columns.iter().position(|col| col.contains(&k)))
        {
            Some(c) => c,
            None => return Ok(()),
        };

        state.ensure_column_metadata();

        let current = state.column_width_factors[cur_col];
        let new_factor = if delta.abs() < 0.0001 {
            1.0
        } else {
            (current + delta).clamp(0.25, 2.5)
        };

        if (new_factor - current).abs() > 0.0001 {
            state.column_width_factors[cur_col] = new_factor;
            self.clear_current_layout_resize();
            self.arrange(backend, Some(mon_key));
            self.broadcast_visible_window_states_on_monitor(backend, mon_key);
            self.broadcast_monitor_bar_ipc(backend, mon_key);
        }

        Ok(())
    }

    /// Toggle whether newly-opened windows attach to the focused column.
    pub(crate) fn scrolling_toggle_attach_mode(
        &mut self,
        _backend: &mut dyn Backend,
        _arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mon_key = match self.state.sel_mon {
            Some(k) => k,
            None => return Ok(()),
        };

        let sel = self.state.monitors.get(mon_key).and_then(|m| m.sel);
        let state = match self.scrolling_state_for_monitor_mut_or_default(mon_key) {
            Some(state) => state,
            None => return Ok(()),
        };
        if let Some(sel_key) = sel {
            state.remember_focus(sel_key);
        }
        state.attach_new_windows_to_focused_column = !state.attach_new_windows_to_focused_column;
        let enabled = state.attach_new_windows_to_focused_column;

        self.broadcast_ipc_event(
            "scrolling/attach_mode",
            serde_json::json!({
                "enabled": enabled,
            }),
        );

        Ok(())
    }

    /// Consume: merge the focused window into the adjacent column
    pub(crate) fn scrolling_consume(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if !self.is_scrolling_layout() {
            return Ok(());
        }
        let direction = match *arg {
            WMArgEnum::Int(i) if i != 0 => i,
            _ => return Ok(()),
        };

        let mon_key = match self.state.sel_mon {
            Some(k) => k,
            None => return Ok(()),
        };

        let sel_key = match self.state.monitors.get(mon_key).and_then(|m| m.sel) {
            Some(k) => k,
            None => return Ok(()),
        };

        let state = match self.scrolling_state_for_monitor_mut(mon_key) {
            Some(s) => s,
            None => return Ok(()),
        };
        state.remember_focus(sel_key);

        // Find column and position of selected client
        let (cur_col, cur_pos) = match state
            .columns
            .iter()
            .enumerate()
            .find_map(|(ci, col)| col.iter().position(|&k| k == sel_key).map(|pos| (ci, pos)))
        {
            Some(v) => v,
            None => return Ok(()),
        };

        let target_col = if direction > 0 {
            if cur_col + 1 >= state.columns.len() {
                return Ok(());
            }
            cur_col + 1
        } else {
            if cur_col == 0 {
                return Ok(());
            }
            cur_col - 1
        };

        // Remove from current column
        state.take_tile(cur_col, cur_pos);
        // Add to target column
        state.columns[target_col].push(sel_key);
        state.remember_focus(sel_key);
        state.retain_non_empty_columns();

        self.arrange(backend, Some(mon_key));
        self.broadcast_visible_window_states_on_monitor(backend, mon_key);
        self.broadcast_monitor_bar_ipc(backend, mon_key);
        Ok(())
    }

    /// Expel: take the focused window out of its column into a new standalone column
    pub(crate) fn scrolling_expel(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if !self.is_scrolling_layout() {
            return Ok(());
        }
        let direction = match *arg {
            WMArgEnum::Int(i) if i != 0 => i,
            _ => return Ok(()),
        };

        let mon_key = match self.state.sel_mon {
            Some(k) => k,
            None => return Ok(()),
        };

        let sel_key = match self.state.monitors.get(mon_key).and_then(|m| m.sel) {
            Some(k) => k,
            None => return Ok(()),
        };

        let state = match self.scrolling_state_for_monitor_mut(mon_key) {
            Some(s) => s,
            None => return Ok(()),
        };

        // Find column of selected client
        let (cur_col, cur_pos) = match state
            .columns
            .iter()
            .enumerate()
            .find_map(|(ci, col)| col.iter().position(|&k| k == sel_key).map(|pos| (ci, pos)))
        {
            Some(v) => v,
            None => return Ok(()),
        };

        // Only expel if the column has more than one window
        if state.columns[cur_col].len() <= 1 {
            return Ok(());
        }

        state.ensure_column_metadata();

        // Remove from current column
        state.take_tile(cur_col, cur_pos);
        let cur_width = state
            .column_width_factors
            .get(cur_col)
            .copied()
            .unwrap_or(1.0);

        // Insert as new column in the given direction
        let insert_idx = if direction > 0 { cur_col + 1 } else { cur_col };
        state.insert_column(insert_idx, sel_key, cur_width);

        self.arrange(backend, Some(mon_key));
        self.broadcast_visible_window_states_on_monitor(backend, mon_key);
        self.broadcast_monitor_bar_ipc(backend, mon_key);
        Ok(())
    }

    /// Focus the window above/below within the current column
    pub(crate) fn scrolling_focus_window(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if let Some((mon_key, target)) = self.scrolling_focus_target(FocusStep::Row, arg) {
            self.focus(backend, Some(target))?;
            self.arrange(backend, Some(mon_key));
            // Column focus rearrange moves sibling geometries; focus() only
            // emits focus flips, so broadcast the new rects here.
            self.broadcast_visible_window_states_on_monitor(backend, mon_key);
            self.broadcast_monitor_bar_ipc(backend, mon_key);
        }
        Ok(())
    }
}

pub(crate) fn scrolling_column_width_rule_for_window(
    name: &str,
    class: &str,
    instance: &str,
    rules: &[String],
) -> Option<f32> {
    rules.iter().find_map(|rule| {
        let (factor, pattern) = rule.split_once(':')?;
        let factor = factor.trim().parse::<f32>().ok()?;
        if !factor.is_finite() {
            return None;
        }
        let pattern = pattern.trim();
        if pattern.is_empty() {
            return None;
        }
        if name.contains(pattern) || class.contains(pattern) || instance.contains(pattern) {
            Some(factor.clamp(0.25, 2.5))
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::scrolling_column_width_rule_for_window;
    use crate::backend::common_define::WindowId;
    use crate::core::layout::LayoutEnum;
    use crate::core::master_resize::ResizeContext;
    use crate::core::models::{MonitorKey, ScrollingState, WMClient};
    use crate::jwm::Jwm;
    use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};
    use crate::jwm::types::{WMArgEnum, WMFuncType};
    use std::rc::Rc;

    fn scrolling_command_fixture() -> (Jwm, DisplaySpyBackend, MonitorKey) {
        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").expect("test JWM");
        let monitor = jwm.state.monitor_order[0];
        jwm.state.monitors[monitor].lt = Rc::new(LayoutEnum::SCROLLING);
        let tags = jwm.state.monitors[monitor].get_active_tags();
        let [a, b, c] = [0x5f10, 0x5f11, 0x5f12].map(|id| {
            let mut client = WMClient::new(WindowId::from_raw(id));
            client.mon = Some(monitor);
            client.state.tags = tags;
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, monitor);
            key
        });
        jwm.state.monitors[monitor].set_selected_client_for_current_tag(Some(c));
        let mut state = ScrollingState::new();
        state.columns = vec![vec![a], vec![b, c]];
        state.column_width_factors = vec![0.75, 1.25];
        state.focused_clients = vec![Some(a), Some(c)];
        state.focused_column = Some(1);
        state.viewport_x = 123.0;
        jwm.scrolling_states.insert((monitor, tags), state);
        (jwm, backend, monitor)
    }

    fn assert_scrolling_command_is_noop(
        command: WMFuncType,
        argument: WMArgEnum,
        layout: LayoutEnum,
    ) {
        let (mut jwm, mut backend, monitor) = scrolling_command_fixture();
        jwm.state.monitors[monitor].lt = Rc::new(layout);
        let selected = jwm.get_selected_client_key();
        let before = jwm.scrolling_state_for_monitor(monitor).unwrap().clone();
        let client_rects: Vec<_> = jwm
            .state
            .clients
            .iter()
            .map(|(key, c)| (key, c.geometry.clone()))
            .collect();
        command(&mut jwm, &mut backend, &argument).expect("command");
        let after = jwm.scrolling_state_for_monitor(monitor).unwrap();
        assert_eq!(after.columns, before.columns);
        assert_eq!(after.column_width_factors, before.column_width_factors);
        assert_eq!(after.focused_clients, before.focused_clients);
        assert_eq!(after.focused_column, before.focused_column);
        assert_eq!(after.viewport_x, before.viewport_x);
        assert_eq!(jwm.get_selected_client_key(), selected);
        for (key, geometry) in client_rects {
            assert_eq!(jwm.state.clients[key].geometry, geometry);
        }
    }

    #[test]
    fn scrolling_arrows_use_the_centered_column_behind_a_floating_dialog() {
        for (direction, expected) in [(-1, 0), (1, 2)] {
            let (mut jwm, mut backend, mon) = scrolling_command_fixture();
            let keys = jwm.get_monitor_clients(mon).to_vec();
            let state = jwm.scrolling_state_for_monitor_mut(mon).unwrap();
            state.columns = keys.iter().map(|&key| vec![key]).collect();
            state.remember_focus(keys[1]);
            let mut dialog = WMClient::new(WindowId::from_raw(0x5f19));
            dialog.mon = Some(mon);
            dialog.state.tags = jwm.state.monitors[mon].get_active_tags();
            dialog.state.is_floating = true;
            let floating = jwm.insert_client(dialog);
            jwm.attach_to_monitor(floating, mon);
            jwm.focus(&mut backend, Some(floating)).unwrap();
            jwm.focusstack(&mut backend, &WMArgEnum::Int(-1)).unwrap();
            assert_eq!(jwm.get_selected_client_key(), Some(floating));

            jwm.scrolling_focus_column(&mut backend, &WMArgEnum::Int(direction))
                .unwrap();
            assert_eq!(jwm.get_selected_client_key(), Some(keys[expected]));
            assert_eq!(
                jwm.scrolling_state_for_monitor(mon).unwrap().focused_column,
                Some(expected)
            );
        }
    }

    #[test]
    fn scrolling_skips_stale_rows_and_uses_a_live_peer_of_the_remembered_window() {
        for across in [false, true] {
            let (mut jwm, mut backend, mon) = scrolling_command_fixture();
            let before = jwm.scrolling_state_for_monitor(mon).unwrap().clone();
            let (a, b, c) = (
                before.columns[0][0],
                before.columns[1][0],
                before.columns[1][1],
            );
            jwm.state.clients[b].state.is_hidden = true;
            let state = jwm.scrolling_state_for_monitor_mut(mon).unwrap();
            if across {
                state.columns = vec![vec![a, b], vec![c]];
                state.focused_clients[0] = Some(b);
                jwm.scrolling_focus_column(&mut backend, &WMArgEnum::Int(-1))
                    .unwrap();
            } else {
                state.columns = vec![vec![a, b, c]];
                jwm.focusstack(&mut backend, &WMArgEnum::Int(-1)).unwrap();
            }
            assert_eq!(jwm.get_selected_client_key(), Some(a));
            let strip = jwm.scrolling_state_for_monitor(mon).unwrap();
            assert_eq!(strip.target_for_column(0), Some(a));
            assert!(!strip.columns.iter().flatten().any(|&key| key == b));
        }
    }

    #[test]
    fn scrolling_does_not_redirect_focus_or_history_to_a_foreign_output() {
        let mut backend = DisplaySpyBackend::new(vec![
            output(1, 0, 0, 1920, 1080),
            output(2, 1920, 0, 1280, 720),
        ]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(left);
        jwm.state.monitors[left].lt = Rc::new(LayoutEnum::SCROLLING);
        let [local, moved] = [left, right].map(|mon| {
            let mut client =
                WMClient::new(WindowId::from_raw(0x62a0 + jwm.state.clients.len() as u64));
            client.mon = Some(mon);
            client.state.tags = jwm.state.monitors[mon].get_active_tags();
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, mon);
            key
        });
        jwm.state.monitors[left].set_selected_client_for_current_tag(Some(local));
        let state = jwm
            .scrolling_state_for_monitor_mut_or_default(left)
            .unwrap();
        state.columns = vec![vec![local], vec![moved]];
        state.remember_focus(local);
        jwm.scrolling_focus_column(&mut backend, &WMArgEnum::Int(1))
            .unwrap();
        assert_eq!(jwm.state.sel_mon, Some(left));
        assert_eq!(jwm.get_selected_client_key(), Some(local));
        assert_eq!(
            jwm.scrolling_state_for_monitor(left)
                .unwrap()
                .focused_column,
            Some(0)
        );
    }

    #[test]
    fn scrolling_navigation_respects_fullscreen_lock_on_both_axes() {
        let (mut jwm, mut backend, mon) = scrolling_command_fixture();
        let current = jwm.get_selected_client_key().unwrap();
        jwm.state.clients[current].state.is_fullscreen = true;
        let before = jwm.scrolling_state_for_monitor(mon).unwrap().clone();
        jwm.scrolling_focus_column(&mut backend, &WMArgEnum::Int(-1))
            .unwrap();
        jwm.focusstack(&mut backend, &WMArgEnum::Int(-1)).unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(current));
        let after = jwm.scrolling_state_for_monitor(mon).unwrap();
        assert_eq!(after.focused_clients, before.focused_clients);
        assert_eq!(after.focused_column, before.focused_column);
        assert_eq!(after.viewport_x, before.viewport_x);
    }

    #[test]
    fn scrolling_suspended_rows_rejoin_their_column_behind_other_tiles() {
        let (mut jwm, mut backend, mon) = scrolling_command_fixture();
        let original = jwm.scrolling_state_for_monitor(mon).unwrap().clone();
        let a = original.columns[0][0];
        let [b, c] = original.columns[1][..] else {
            panic!("fixture must have two rows");
        };
        jwm.arrangemon(&mut backend, mon);
        jwm.setfullscreen(&mut backend, c, true).unwrap();
        // Fullscreen bypasses arrange. The shell must see the same live
        // membership both immediately and after later work-area changes.
        let state = jwm.scrolling_state_for_monitor(mon).unwrap();
        assert_eq!(state.columns, [vec![a], vec![b]]);
        for _ in 0..2 {
            jwm.arrangemon(&mut backend, mon);
            let state = jwm.scrolling_state_for_monitor(mon).unwrap();
            assert_eq!(state.columns, [vec![a], vec![b]]);
            assert_eq!(state.column_width_factors, [0.75, 1.25]);
        }
        jwm.setfullscreen(&mut backend, c, false).unwrap();
        jwm.arrangemon(&mut backend, mon);
        let state = jwm.scrolling_state_for_monitor(mon).unwrap();
        assert_eq!(state.columns, original.columns);
        assert_eq!(state.column_width_factors, original.column_width_factors);

        // Minimize the first row and change the *live* column width.
        // Returning must neither append the row nor undo the user's edit.
        jwm.state.clients[b].state.is_hidden = true;
        jwm.arrangemon(&mut backend, mon);
        jwm.scrolling_set_column_width(&mut backend, &WMArgEnum::Float(0.25))
            .unwrap();
        jwm.state.clients[b].state.is_hidden = false;
        jwm.arrangemon(&mut backend, mon);
        let state = jwm.scrolling_state_for_monitor(mon).unwrap();
        assert_eq!(state.columns, original.columns);
        assert_eq!(state.column_width_factors, [0.75, 1.5]);
        assert_eq!(state.focused_clients, [Some(a), Some(c)]);
    }

    #[test]
    fn scrolling_picture_in_picture_returns_to_the_same_row() {
        let (mut jwm, mut backend, mon) = scrolling_command_fixture();
        jwm.arrangemon(&mut backend, mon);
        let original = jwm.scrolling_state_for_monitor(mon).unwrap().clone();
        let key = original.columns[1][0];
        assert!(jwm.set_client_pip(&mut backend, key, true).unwrap());
        jwm.arrangemon(&mut backend, mon);
        let state = jwm.scrolling_state_for_monitor(mon).unwrap();
        assert_eq!(state.columns[1], [original.columns[1][1]]);
        assert!(jwm.set_client_pip(&mut backend, key, false).unwrap());
        jwm.arrangemon(&mut backend, mon);
        let state = jwm.scrolling_state_for_monitor(mon).unwrap();
        assert_eq!(state.columns, original.columns);
        assert_eq!(state.column_width_factors, original.column_width_factors);
    }

    #[test]
    fn scrolling_promoted_tile_keeps_its_column_through_nested_modes() {
        use crate::backend::api::MaximizeAxes;
        use crate::core::maximize::MaximizeOrigin;

        for nested in [None, Some(false), Some(true)] {
            let (mut jwm, mut backend, mon) = scrolling_command_fixture();
            jwm.arrangemon(&mut backend, mon);
            let original = jwm.scrolling_state_for_monitor(mon).unwrap().clone();
            let key = original.columns[0][0];
            jwm.set_client_maximized(&mut backend, key, MaximizeAxes::BOTH, MaximizeOrigin::User)
                .unwrap();
            assert!(jwm.state.clients[key].state.maximize_restore_tiled);
            jwm.arrangemon(&mut backend, mon);
            if let Some(pip) = nested {
                for active in [true, false] {
                    if pip {
                        jwm.set_client_pip(&mut backend, key, active).unwrap();
                    } else {
                        jwm.setfullscreen(&mut backend, key, active).unwrap();
                    }
                    jwm.arrangemon(&mut backend, mon);
                    let state = jwm.scrolling_state_for_monitor(mon).unwrap();
                    assert_eq!(state.columns, original.columns[1..]);
                    assert_eq!(state.column_width_factors, [1.25]);
                }
            }
            jwm.set_client_maximized(&mut backend, key, MaximizeAxes::NONE, MaximizeOrigin::User)
                .unwrap();
            jwm.arrangemon(&mut backend, mon);
            let state = jwm.scrolling_state_for_monitor(mon).unwrap();
            assert_eq!(state.columns, original.columns, "nested={nested:?}");
            assert_eq!(state.column_width_factors, original.column_width_factors);
        }
    }

    #[test]
    fn scrolling_swallowed_terminal_keeps_its_slot_only_on_the_same_workspace() {
        for moved in [false, true] {
            let (mut jwm, mut backend, mon) = scrolling_command_fixture();
            let original = jwm.scrolling_state_for_monitor(mon).unwrap().clone();
            let key = original.columns[0][0];
            let tags = jwm.state.clients[key].state.tags;
            jwm.state.clients[key].state.is_swallowed = true;
            jwm.arrangemon(&mut backend, mon);
            if moved {
                jwm.state.clients[key].state.tags = 2;
                assert_eq!(tags & 2, 0);
                jwm.arrangemon(&mut backend, mon);
                jwm.state.clients[key].state.tags = tags;
            }
            assert_eq!(
                jwm.scrolling_state_for_monitor(mon).unwrap().columns,
                original.columns[1..]
            );
            jwm.state.clients[key].state.is_swallowed = false;
            jwm.arrangemon(&mut backend, mon);
            let state = jwm.scrolling_state_for_monitor(mon).unwrap();
            if moved {
                assert_eq!(state.columns[1], [key]);
                assert_eq!(state.column_width_factors, [1.25, 1.0]);
            } else {
                assert_eq!(state.columns, original.columns);
                assert_eq!(state.column_width_factors, original.column_width_factors);
            }
        }
    }

    #[test]
    fn moving_one_visible_tile_leaves_minimized_rows_in_their_own_column() {
        for swap in [false, true] {
            let (mut jwm, mut backend, mon) = scrolling_command_fixture();
            let original = jwm.scrolling_state_for_monitor(mon).unwrap();
            let a = original.columns[0][0];
            let [b, c] = original.columns[1][..] else {
                panic!("fixture must have two rows");
            };
            jwm.state.clients[b].state.is_hidden = true;
            jwm.arrangemon(&mut backend, mon);
            jwm.scrolling_set_column_width(&mut backend, &WMArgEnum::Float(0.25))
                .unwrap();
            if swap {
                jwm.swap_direction(&mut backend, &WMArgEnum::StringVec(vec!["left".into()]))
                    .unwrap();
            } else {
                jwm.scrolling_consume(&mut backend, &WMArgEnum::Int(-1))
                    .unwrap();
            }
            jwm.state.clients[b].state.is_hidden = false;
            jwm.arrangemon(&mut backend, mon);
            let state = jwm.scrolling_state_for_monitor(mon).unwrap();
            if swap {
                assert_eq!(state.columns, [vec![c], vec![b, a]]);
            } else {
                assert_eq!(state.columns, [vec![a, c], vec![b]]);
            }
            assert_eq!(state.column_width_factors, [0.75, 1.5]);
            assert_eq!(state.target_for_column(0), Some(c));
            assert_eq!(jwm.get_selected_client_key(), Some(c));
        }
    }

    #[test]
    fn scrolling_suspended_column_returns_before_a_survivor_without_stealing_focus() {
        let (mut jwm, mut backend, mon) = scrolling_command_fixture();
        let original = jwm.scrolling_state_for_monitor(mon).unwrap().clone();
        let a = original.columns[0][0];
        jwm.state.clients[a].state.is_hidden = true;
        jwm.arrangemon(&mut backend, mon);
        let state = jwm.scrolling_state_for_monitor_mut(mon).unwrap();
        assert_eq!(state.columns, original.columns[1..]);
        assert_eq!(state.focused_column, Some(0));
        state.attach_new_windows_to_focused_column = true;
        jwm.state.clients[a].state.is_hidden = false;
        jwm.arrangemon(&mut backend, mon);
        let state = jwm.scrolling_state_for_monitor(mon).unwrap();
        assert_eq!(state.columns, original.columns);
        assert_eq!(state.column_width_factors, original.column_width_factors);
        assert_eq!(state.focused_column, original.focused_column);
        assert!(state.attach_new_windows_to_focused_column);
    }

    #[test]
    fn scrolling_deiconify_centers_the_returning_tile_before_focus_commits() {
        let (mut jwm, mut backend, mon) = scrolling_command_fixture();
        let selected = jwm.get_selected_client_key();
        let state = jwm.scrolling_state_for_monitor_mut(mon).unwrap();
        let [a, b, c] = [
            state.columns[0][0],
            state.columns[1][0],
            state.columns[1][1],
        ];
        state.columns = vec![vec![a], vec![b], vec![c]];
        state.column_width_factors = vec![1.25, 1.0, 1.0];
        jwm.state.clients[a].state.is_hidden = true;
        jwm.arrange(&mut backend, Some(mon));
        jwm.state.clients[a].state.is_hidden = false;
        jwm.arrange_monitors_for(&mut backend, &[mon], Some(a));

        let state = jwm.scrolling_state_for_monitor(mon).unwrap();
        assert_eq!(state.columns, [vec![a], vec![b], vec![c]]);
        assert_eq!(state.focused_column, Some(0));
        let geometry = &jwm.state.clients[a].geometry;
        assert!(geometry.x + geometry.w > 0 && geometry.x < 1920);
        assert_eq!(jwm.get_selected_client_key(), selected);
        // A failed backend check rolls the client back. The normal arrange
        // must use the prior selection again, with no lingering hint.
        jwm.state.clients[a].state.is_hidden = true;
        jwm.arrange(&mut backend, Some(mon));
        let state = jwm.scrolling_state_for_monitor(mon).unwrap();
        assert_eq!(state.columns, [vec![b], vec![c]]);
        assert_eq!(state.focused_column, Some(1));
    }

    #[test]
    fn scrolling_last_tile_retains_width_across_fullscreen_and_minimize() {
        let (mut jwm, mut backend, mon) = scrolling_command_fixture();
        let current = jwm.get_selected_client_key().unwrap();
        for (key, client) in jwm.state.clients.iter_mut() {
            client.state.is_floating = key != current;
        }
        jwm.arrangemon(&mut backend, mon);
        jwm.setfullscreen(&mut backend, current, true).unwrap();
        let status = jwm.query_scrolling_status();
        assert_eq!(status["monitors"][0]["column_count"], 0);
        jwm.arrangemon(&mut backend, mon);
        jwm.setfullscreen(&mut backend, current, false).unwrap();
        jwm.state.clients[current].state.is_hidden = true;
        jwm.arrangemon(&mut backend, mon);
        jwm.state.clients[current].state.is_hidden = false;
        jwm.arrangemon(&mut backend, mon);
        let state = jwm.scrolling_state_for_monitor(mon).unwrap();
        assert_eq!(state.columns, [vec![current]]);
        assert_eq!(state.column_width_factors, [1.25]);
    }

    #[test]
    fn scrolling_empty_view_retires_stale_ipc_columns_but_keeps_attach_mode() {
        let (mut jwm, mut backend, mon) = scrolling_command_fixture();
        jwm.scrolling_state_for_monitor_mut(mon)
            .unwrap()
            .attach_new_windows_to_focused_column = true;
        for client in jwm.state.clients.values_mut() {
            client.state.is_floating = true;
        }
        jwm.arrangemon(&mut backend, mon);
        let status = jwm.query_scrolling_status();
        let view = &status["monitors"][0];
        assert_eq!(view["column_count"], 0);
        assert_eq!(view["overview_strip"]["visible"], false);
        assert!(view["focused_column"].is_null());
        assert_eq!(view["viewport_x"], 0.0);
        assert_eq!(view["attach_new_windows_to_focused_column"], true);
        let current = jwm.get_selected_client_key();
        jwm.scrolling_focus_column(&mut backend, &WMArgEnum::Int(1))
            .unwrap();
        assert_eq!(jwm.get_selected_client_key(), current);
    }

    #[test]
    fn scrolling_commands_preserve_cached_columns_in_other_layouts() {
        for layout in [LayoutEnum::TILE, LayoutEnum::MONOCLE, LayoutEnum::FLOAT] {
            for command in [
                Jwm::scrolling_focus_column as WMFuncType,
                Jwm::scrolling_move_column,
                Jwm::scrolling_consume,
                Jwm::scrolling_expel,
                Jwm::scrolling_focus_window,
            ] {
                assert_scrolling_command_is_noop(command, WMArgEnum::Int(-1), layout.clone());
            }
            assert_scrolling_command_is_noop(
                Jwm::scrolling_set_column_width,
                WMArgEnum::Float(0.25),
                layout,
            );
        }
    }

    #[test]
    fn scrolling_direction_commands_treat_zero_as_noop() {
        for command in [
            Jwm::scrolling_focus_column as WMFuncType,
            Jwm::scrolling_move_column,
            Jwm::scrolling_consume,
            Jwm::scrolling_expel,
            Jwm::scrolling_focus_window,
        ] {
            assert_scrolling_command_is_noop(command, WMArgEnum::Int(0), LayoutEnum::SCROLLING);
        }
    }

    #[test]
    fn unchanged_column_width_keeps_manual_size_even_through_setmfact() {
        for (factor, argument) in [
            (1.0, WMArgEnum::Float(0.0)),
            (2.5, WMArgEnum::Float(1.0)),
            (0.25, WMArgEnum::Float(-1.0)),
            (1.25, WMArgEnum::Float(f32::NAN)),
            (1.25, WMArgEnum::Float(f32::INFINITY)),
            (1.25, WMArgEnum::Int(0)),
        ] {
            let (mut jwm, mut backend, monitor) = scrolling_command_fixture();
            let state = jwm.scrolling_state_for_monitor_mut(monitor).unwrap();
            state.column_width_factors[1] = factor;
            let before = state.clone();
            let scope = jwm.layout_resize_scope(monitor).unwrap();
            let resize = ResizeContext {
                preparing: true,
                ..ResizeContext::default()
            };
            jwm.state.monitors[monitor]
                .layout_resizes
                .insert(scope, resize.clone());

            jwm.setmfact(&mut backend, &argument)
                .expect("unchanged column width");

            let after = jwm.scrolling_state_for_monitor(monitor).unwrap();
            assert_eq!(after.columns, before.columns);
            assert_eq!(after.column_width_factors, before.column_width_factors);
            assert_eq!(after.viewport_x, before.viewport_x);
            assert_eq!(
                jwm.state.monitors[monitor].layout_resizes.get(&scope),
                Some(&resize)
            );
        }
    }

    #[test]
    fn changed_column_width_replaces_manual_size() {
        let (mut jwm, mut backend, monitor) = scrolling_command_fixture();
        let scope = jwm.layout_resize_scope(monitor).unwrap();
        jwm.state.monitors[monitor]
            .layout_resizes
            .insert(scope, ResizeContext::default());
        jwm.setmfact(&mut backend, &WMArgEnum::Float(0.25))
            .expect("change width");
        assert!(
            !jwm.state.monitors[monitor]
                .layout_resizes
                .contains_key(&scope)
        );
        assert_eq!(
            jwm.scrolling_state_for_monitor(monitor)
                .unwrap()
                .column_width_factors[1],
            1.5
        );
    }

    #[test]
    fn scrolling_commands_move_and_resize_the_active_column() {
        let (mut jwm, mut backend, monitor) = scrolling_command_fixture();
        let before = jwm.scrolling_state_for_monitor(monitor).unwrap().clone();
        let selected = jwm.get_selected_client_key();

        jwm.scrolling_move_column(&mut backend, &WMArgEnum::Int(-1))
            .expect("move left");
        let moved = jwm.scrolling_state_for_monitor(monitor).unwrap();
        assert_eq!(
            moved.columns,
            vec![before.columns[1].clone(), before.columns[0].clone()]
        );
        assert_eq!(moved.column_width_factors, vec![1.25, 0.75]);
        assert_eq!(moved.focused_column, Some(0));
        assert_eq!(moved.focused_clients[0], selected);

        jwm.scrolling_move_column(&mut backend, &WMArgEnum::Int(1))
            .expect("move right");
        let restored = jwm.scrolling_state_for_monitor(monitor).unwrap();
        assert_eq!(restored.columns, before.columns);
        assert_eq!(restored.column_width_factors, before.column_width_factors);
        assert_eq!(restored.focused_column, Some(1));

        jwm.scrolling_set_column_width(&mut backend, &WMArgEnum::Float(0.25))
            .expect("widen focused column");
        assert_eq!(
            jwm.scrolling_state_for_monitor(monitor)
                .unwrap()
                .column_width_factors,
            vec![0.75, 1.5]
        );
        jwm.scrolling_set_column_width(&mut backend, &WMArgEnum::Float(0.0))
            .expect("reset focused column width");
        assert_eq!(
            jwm.scrolling_state_for_monitor(monitor)
                .unwrap()
                .column_width_factors,
            vec![0.75, 1.0]
        );
        assert_eq!(jwm.get_selected_client_key(), selected);
    }

    #[test]
    fn directional_swap_keeps_scrolling_widths_and_swaps_only_the_target_row() {
        let (mut jwm, mut backend, mon) = scrolling_command_fixture();
        let state = jwm.scrolling_state_for_monitor(mon).unwrap();
        let (a, b, c) = (
            state.columns[0][0],
            state.columns[1][0],
            state.columns[1][1],
        );
        let order = jwm.get_monitor_clients(mon).to_vec();
        let stack = jwm.get_monitor_stack(mon).to_vec();
        for (direction, columns, focus, index) in [
            ("left", vec![vec![c], vec![b, a]], [Some(c), Some(a)], 0),
            ("right", vec![vec![a], vec![b, c]], [Some(a), Some(c)], 1),
            ("up", vec![vec![a], vec![c, b]], [Some(a), Some(c)], 1),
            ("up", vec![vec![a], vec![c, b]], [Some(a), Some(c)], 1),
            ("down", vec![vec![a], vec![b, c]], [Some(a), Some(c)], 1),
        ] {
            jwm.swap_direction(&mut backend, &WMArgEnum::StringVec(vec![direction.into()]))
                .unwrap();
            let state = jwm.scrolling_state_for_monitor(mon).unwrap();
            assert_eq!(state.columns, columns);
            assert_eq!(state.column_width_factors, [0.75, 1.25]);
            assert_eq!(state.focused_clients, focus);
            assert_eq!(state.focused_column, Some(index));
            assert_eq!(jwm.get_monitor_clients(mon), order);
            assert_eq!(jwm.get_monitor_stack(mon), stack);
            assert_eq!(jwm.get_selected_client_key(), Some(c));
        }
    }

    #[test]
    fn scrolling_commands_consume_and_expel_in_the_active_layout() {
        let (mut jwm, mut backend, monitor) = scrolling_command_fixture();
        let before = jwm.scrolling_state_for_monitor(monitor).unwrap().clone();
        let a = before.columns[0][0];
        let b = before.columns[1][0];
        let c = before.columns[1][1];

        jwm.scrolling_consume(&mut backend, &WMArgEnum::Int(-1))
            .expect("merge selected window into left column");
        let merged = jwm.scrolling_state_for_monitor(monitor).unwrap();
        assert_eq!(merged.columns, vec![vec![a, c], vec![b]]);
        assert_eq!(merged.column_width_factors, vec![0.75, 1.25]);
        assert_eq!(merged.focused_column, Some(0));
        assert_eq!(merged.focused_clients[0], Some(c));

        jwm.scrolling_expel(&mut backend, &WMArgEnum::Int(1))
            .expect("split selected window into a new right column");
        let split = jwm.scrolling_state_for_monitor(monitor).unwrap();
        assert_eq!(split.columns, vec![vec![a], vec![c], vec![b]]);
        assert_eq!(split.column_width_factors, vec![0.75, 0.75, 1.25]);
        assert_eq!(split.focused_column, Some(1));
        assert_eq!(split.focused_clients[1], Some(c));
        assert_eq!(jwm.get_selected_client_key(), Some(c));
    }

    #[test]
    fn scrolling_column_width_rule_matches_class_name_or_instance() {
        let rules = vec![
            "1.35:Firefox".to_string(),
            "0.75:scratch".to_string(),
            "bad:Alacritty".to_string(),
        ];

        assert_eq!(
            scrolling_column_width_rule_for_window("", "Firefox", "", &rules),
            Some(1.35)
        );
        assert_eq!(
            scrolling_column_width_rule_for_window("scratch term", "Alacritty", "term", &rules),
            Some(0.75)
        );
        assert_eq!(
            scrolling_column_width_rule_for_window("Terminal", "Alacritty", "term", &rules),
            None
        );
    }

    #[test]
    fn scrolling_column_width_rule_clamps_factor() {
        assert_eq!(
            scrolling_column_width_rule_for_window("", "Huge", "", &["8.0:Huge".to_string()]),
            Some(2.5)
        );
        assert_eq!(
            scrolling_column_width_rule_for_window("", "Tiny", "", &["0.01:Tiny".to_string()]),
            Some(0.25)
        );
    }

    #[test]
    fn scrolling_column_width_rule_rejects_non_finite_factors() {
        for factor in ["NaN", "inf", "-inf"] {
            assert_eq!(
                scrolling_column_width_rule_for_window(
                    "",
                    "Browser",
                    "",
                    &[format!("{factor}:Browser")],
                ),
                None
            );
        }
    }
}
