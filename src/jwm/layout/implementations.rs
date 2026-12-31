// Concrete layout algorithm implementations
//
// Every layout follows the same three-step pipeline:
//   1. collect  — gather tileable clients and monitor parameters
//   2. compute  — hand them to the pure engine in core::layout
//   3. apply    — write the computed rects back verbatim
//
// The engine's output is authoritative: the shell never clamps or
// second-guesses the rects a layout produced.

use crate::backend::api::Backend;
use crate::config::CONFIG;
use crate::core::layout::{self as core_layout, LayoutClient, LayoutParams, LayoutResult};
use crate::core::models::{ClientKey, MonitorKey, ScrollingState};
use crate::core::types::Rect;
use crate::jwm::Jwm;
use log::debug;
use std::fmt::Write;

impl Jwm {
    /// Step 1 of the layout pipeline: monitor parameters plus the tileable
    /// clients, with smart borders/gaps already applied. `None` means there
    /// is nothing to lay out.
    fn layout_inputs(
        &mut self,
        mon_key: MonitorKey,
    ) -> Option<(LayoutParams, Vec<LayoutClient<ClientKey>>)> {
        let (wx, wy, ww, wh, mfact, nmaster, _monitor_num, _client_y_offset) =
            self.get_monitor_info(mon_key);

        // 优先使用 statusbar 的真实几何
        let screen_area = self
            .monitor_work_area(mon_key)
            .unwrap_or(Rect::new(wx, wy, ww, wh));

        let mut tiles = self.collect_tileable_clients(mon_key);
        if tiles.is_empty() {
            return None;
        }

        let (_effective_border, effective_gap) = self.apply_smart_borders(mon_key, &mut tiles);

        Some((
            LayoutParams {
                screen_area,
                n_master: nmaster,
                m_fact: mfact,
                gap: effective_gap,
            },
            tiles,
        ))
    }

    /// Step 3: apply the engine's rects as computed. The only adjustment is
    /// the user-facing `resize_hints` option (honoured inside
    /// `apply_size_hints_constraints`); positions are never clamped — some
    /// layouts (e.g. scrolling) place windows off-screen by design.
    fn apply_layout_results(
        &mut self,
        backend: &mut dyn Backend,
        mon_key: MonitorKey,
        area: Rect,
        gap: i32,
        results: Vec<LayoutResult<ClientKey>>,
    ) {
        let (results, preconstrained) =
            self.prepare_layout_resize(backend, mon_key, area, gap, results);
        for res in results {
            let (mut w, mut h) = (res.rect.w.max(1), res.rect.h.max(1));
            if !preconstrained {
                let _ = self.apply_size_hints_constraints(backend, res.key, &mut w, &mut h);
            }
            let _ = self.resizeclient(backend, res.key, res.rect.x, res.rect.y, w, h);
        }
    }

    pub(crate) fn tiling_layout_wrapper(
        &mut self,
        backend: &mut dyn Backend,
        mon_key: MonitorKey,
        name: &str,
        calc_fn: fn(&LayoutParams, &[LayoutClient<ClientKey>]) -> Vec<LayoutResult<ClientKey>>,
    ) {
        // A marker, not a diagnostic: one line per monitor per arrange,
        // and the release default filter is `info`. Keep it out of the
        // session log — the same treatment `[arrange]` already got.
        debug!("[{}] via pure layout engine", name);
        let Some((params, tiles)) = self.layout_inputs(mon_key) else {
            return;
        };
        let results = calc_fn(&params, &tiles);
        self.apply_layout_results(backend, mon_key, params.screen_area, params.gap, results);
    }

    pub(crate) fn tile(&mut self, backend: &mut dyn Backend, mon_key: MonitorKey) {
        self.tiling_layout_wrapper(backend, mon_key, "tile", core_layout::calculate_tile);
    }

    pub(crate) fn fibonacci(&mut self, backend: &mut dyn Backend, mon_key: MonitorKey) {
        self.tiling_layout_wrapper(
            backend,
            mon_key,
            "fibonacci",
            core_layout::calculate_fibonacci,
        );
    }

    pub(crate) fn centered_master(&mut self, backend: &mut dyn Backend, mon_key: MonitorKey) {
        self.tiling_layout_wrapper(
            backend,
            mon_key,
            "centered_master",
            core_layout::calculate_centered_master,
        );
    }

    pub(crate) fn bstack(&mut self, backend: &mut dyn Backend, mon_key: MonitorKey) {
        self.tiling_layout_wrapper(backend, mon_key, "bstack", core_layout::calculate_bstack);
    }

    pub(crate) fn grid(&mut self, backend: &mut dyn Backend, mon_key: MonitorKey) {
        self.tiling_layout_wrapper(backend, mon_key, "grid", core_layout::calculate_grid);
    }

    pub(crate) fn deck(&mut self, backend: &mut dyn Backend, mon_key: MonitorKey) {
        self.tiling_layout_wrapper(backend, mon_key, "deck", core_layout::calculate_deck);
    }

    pub(crate) fn three_col(&mut self, backend: &mut dyn Backend, mon_key: MonitorKey) {
        self.tiling_layout_wrapper(
            backend,
            mon_key,
            "three_col",
            core_layout::calculate_three_col,
        );
    }

    pub(crate) fn tatami(&mut self, backend: &mut dyn Backend, mon_key: MonitorKey) {
        self.tiling_layout_wrapper(backend, mon_key, "tatami", core_layout::calculate_tatami);
    }

    pub(crate) fn vstack(&mut self, backend: &mut dyn Backend, mon_key: MonitorKey) {
        debug!("[vstack] via pure layout engine");
        let Some((params, tiles)) = self.layout_inputs(mon_key) else {
            return;
        };

        // vstack's design puts the focused client at clients[0] (the main
        // card at the bottom of the V); reorder before handing off.
        let mut ordered = tiles;
        if let Some(selected) = self.state.monitors.get(mon_key).and_then(|m| m.sel)
            && let Some(pos) = ordered.iter().position(|c| c.key == selected)
        {
            ordered[..=pos].rotate_right(1);
        }

        let results = core_layout::calculate_vstack(&params, &ordered);
        self.apply_layout_results(backend, mon_key, params.screen_area, params.gap, results);
    }

    /// Entering fullscreen bypasses the arrange pass. Update membership
    /// without reconfiguring all of the windows behind the fullscreen one.
    pub(in crate::jwm) fn suspend_scrolling_tile(&mut self, mon_key: MonitorKey, key: ClientKey) {
        if self.restart_adoption_in_progress()
            || !self
                .state
                .monitors
                .get(mon_key)
                .is_some_and(|m| *m.lt == core_layout::LayoutEnum::SCROLLING)
            || !self
                .scrolling_state_for_monitor(mon_key)
                .is_some_and(|s| s.columns.iter().any(|column| column.contains(&key)))
        {
            return;
        }
        let tiles = self.collect_tileable_clients(mon_key);
        self.sync_scrolling_columns(mon_key, &tiles);
    }

    fn sync_scrolling_columns(&mut self, mon_key: MonitorKey, tiles: &[LayoutClient<ClientKey>]) {
        let Some(state_key) = self.scrolling_state_key(mon_key) else {
            return;
        };
        let clients = &self.state.clients;
        let suspended = |key| {
            clients.get(key).is_some_and(|client| {
                let c = &client.state;
                // PiP temporarily sets sticky and both PiP and fullscreen
                // borrow old_state. Maximize can sit underneath either one:
                // only windows promoted out of the strip should rejoin it.
                let sticky = if c.is_pip {
                    c.pip_restore_sticky
                } else {
                    c.is_sticky
                };
                client.mon == Some(mon_key)
                    && (sticky || c.tags & state_key.1 != 0)
                    && (c.maximize_restore_tiled
                        || ((c.is_fullscreen || c.is_pip) && !c.old_state)
                        || ((c.is_hidden || c.is_swallowed) && !c.is_floating))
            })
        };
        if tiles.is_empty() {
            // Keep temporary slots and attach mode even when the last tile
            // disappears, but expose no stale columns in the live view.
            if let Some(state) = self.scrolling_states.get_mut(&state_key) {
                state.sync_layout_clients(std::iter::empty(), |_| None, suspended);
                state.viewport_x = 0.0;
            }
            return;
        };
        let config = CONFIG.load();
        let rules = &config.behavior().scrolling_column_width_rules;
        let state = self
            .scrolling_states
            .entry(state_key)
            .or_insert_with(ScrollingState::new);
        state.sync_layout_clients(
            tiles.iter().map(|c| c.key),
            |key| {
                let client = clients.get(key)?;
                super::scrolling::scrolling_column_width_rule_for_window(
                    &client.name,
                    &client.class,
                    &client.instance,
                    rules,
                )
            },
            suspended,
        );
    }

    pub(super) fn scrolling(
        &mut self,
        backend: &mut dyn Backend,
        mon_key: MonitorKey,
        reveal: Option<ClientKey>,
    ) {
        debug!("[scrolling] via pure layout engine");
        let Some((params, tiles)) = self.layout_inputs(mon_key) else {
            self.sync_scrolling_columns(mon_key, &[]);
            return;
        };
        self.sync_scrolling_columns(mon_key, &tiles);
        let Some(state_key) = self.scrolling_state_key(mon_key) else {
            return;
        };
        let clients = &self.state.clients;
        let Some(state) = self.scrolling_states.get_mut(&state_key) else {
            return;
        };
        if let Some(key) = self.state.monitors.get(mon_key).and_then(|m| m.sel) {
            state.remember_focus(key);
        }
        if let Some(key) = reveal {
            // A floating dialog has no column. Keep the current viewport in
            // that case and move it only for a tile in the active strip.
            state.remember_focus(key);
        }
        let focus_col = state.focused_column_index().unwrap_or(0);

        // Column order can differ from the monitor list after a move or
        // merge. Resolve keys against the post-decoration client state.
        let (results, new_vp_x) = core_layout::calculate_scrolling_by(
            &params,
            &state.column_width_factors,
            &state.columns,
            focus_col,
            |&key| {
                let client = &clients[key];
                LayoutClient {
                    key,
                    factor: client.state.client_fact,
                    border_w: client.geometry.border_w,
                }
            },
        );
        state.viewport_x = new_vp_x;
        self.apply_layout_results(backend, mon_key, params.screen_area, params.gap, results);
    }

    pub(crate) fn fullscreen_layout(&mut self, backend: &mut dyn Backend, mon_key: MonitorKey) {
        debug!("[fullscreen_layout] via pure layout engine");

        // 使用完整显示器区域 (m_x, m_y, m_w, m_h)，不是 work area
        let (mx, my, mw, mh) = if let Some(monitor) = self.state.monitors.get(mon_key) {
            (
                monitor.geometry.m_x,
                monitor.geometry.m_y,
                monitor.geometry.m_w,
                monitor.geometry.m_h,
            )
        } else {
            return;
        };

        let mut tiles = self.collect_tileable_clients(mon_key);
        if tiles.is_empty() {
            return;
        }

        // 全屏模式下 border_w = 0
        for tile in &mut tiles {
            tile.border_w = 0;
            self.state.clients[tile.key].geometry.border_w = 0;
        }

        let params = LayoutParams {
            screen_area: Rect::new(mx, my, mw, mh),
            n_master: 0,
            m_fact: 0.0,
            gap: 0,
        };

        let results = core_layout::calculate_fullscreen(&params, &tiles);
        self.apply_layout_results(backend, mon_key, params.screen_area, params.gap, results);
    }

    pub(crate) fn monocle(&mut self, backend: &mut dyn Backend, mon_key: MonitorKey) {
        debug!("[monocle] via pure layout engine");
        let (wx, wy, ww, wh, _, _, _monitor_num, _client_y_offset) = self.get_monitor_info(mon_key);

        // The layout symbol counts every visible client, floating included.
        let visible_count = self
            .state
            .monitor_clients
            .get(mon_key)
            .map(|keys| {
                keys.iter()
                    .filter(|&&ck| {
                        self.state.clients.get(ck).and_then(|c| c.mon) == Some(mon_key)
                            && self.is_client_visible_on_monitor(ck, mon_key)
                    })
                    .count()
            })
            .unwrap_or(0);
        if visible_count > 0
            && let Some(monitor) = self.state.monitors.get_mut(mon_key)
        {
            monitor.lt_symbol.clear();
            let _ = write!(monitor.lt_symbol, "[{visible_count}]");
        }

        let mut tiles = self.collect_tileable_clients(mon_key);
        if tiles.is_empty() {
            return;
        }
        // apply_smart_borders still sets each client's border_w. Monocle
        // uses no gap by design.
        let (_effective_border, _gap) = self.apply_smart_borders(mon_key, &mut tiles);

        let screen_area = self
            .monitor_work_area(mon_key)
            .unwrap_or(Rect::new(wx, wy, ww, wh));
        let params = LayoutParams {
            screen_area,
            n_master: 0, // 不相关
            m_fact: 0.0, // 不相关
            gap: 0,      // monocle 不使用 gap
        };
        let results = core_layout::calculate_monocle(&params, &tiles);
        self.apply_layout_results(backend, mon_key, params.screen_area, params.gap, results);
    }
}

#[cfg(test)]
mod tests {
    use crate::backend::common_define::WindowId;
    use crate::core::layout::LayoutEnum;
    use crate::core::models::WMClient;
    use crate::jwm::Jwm;
    use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};
    use std::rc::Rc;

    #[test]
    fn reflow_skips_stale_monitor_entries_and_applies_current_decoration_policy() {
        let mut backend = DisplaySpyBackend::new(vec![
            output(1, 0, 0, 1920, 1080),
            output(2, 1920, 0, 1280, 720),
        ]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        let [local, moved, floating] = [0x5241, 0x5242, 0x5243].map(|id| {
            let mut client = WMClient::new(WindowId::from_raw(id));
            client.mon = Some(left);
            client.state.tags = 1;
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, left);
            key
        });
        jwm.state.clients[floating].state.is_floating = true;
        jwm.state.clients[local].state.no_decorations = true;
        jwm.state.clients[local].state.client_fact = 1.5;
        jwm.state.clients[local].geometry.border_w = 7;
        jwm.state.clients[moved].mon = Some(right);
        jwm.state.clients[moved].geometry.x = 2100;
        jwm.state.clients[moved].geometry.border_w = 11;
        jwm.attach_to_monitor(moved, right);
        // Simulate a delayed detach from an output with matching tag bits.
        jwm.state.monitor_clients[left] = vec![moved, local, floating];
        let untouched = jwm.state.clients[moved].geometry.clone();
        assert_eq!(jwm.nexttiled(left, None), Some(local));
        assert_eq!(jwm.nexttiled(left, Some(local)), None);
        assert_eq!(jwm.nexttiled(right, None), Some(moved));
        let (_, tiles) = jwm.layout_inputs(left).unwrap();
        assert_eq!(tiles.len(), 1);
        assert_eq!(tiles[0].key, local);
        assert_eq!(tiles[0].border_w, 0);
        assert_eq!(tiles[0].factor, 1.5);
        for layout in [
            LayoutEnum::TILE,
            LayoutEnum::SCROLLING,
            LayoutEnum::FULLSCREEN,
            LayoutEnum::MONOCLE,
        ] {
            jwm.state.monitors[left].lt = Rc::new(layout);
            jwm.arrangemon(&mut backend, left);
            assert_eq!(jwm.state.clients[moved].geometry, untouched);
            assert_eq!(jwm.state.clients[local].geometry.border_w, 0);
        }
        // The floating window still counts in the monocle title.
        assert_eq!(jwm.state.monitors[left].lt_symbol, "[2]");
    }

    #[cfg(feature = "alloc-counter")]
    #[test]
    #[ignore = "process-wide allocation counter, run alone with --test-threads=1"]
    fn layout_reflow_allocation_profile() {
        for count in [8, 32, 128] {
            let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
            let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
            let mon = jwm.state.monitor_order[0];
            for id in 0..count {
                let mut client = WMClient::new(WindowId::from_raw(0x5100 + id));
                client.mon = Some(mon);
                client.state.tags = 1;
                client.state.client_fact = 1.0 + (id % 3) as f32 * 0.25;
                let key = jwm.insert_client(client);
                jwm.attach_to_monitor(key, mon);
                jwm.state.monitors[mon].set_selected_client_for_current_tag(Some(key));
            }
            assert_eq!(jwm.collect_tileable_clients(mon).len(), count as usize);
            let mut keys = Vec::new();
            keys.extend_from_slice(jwm.get_monitor_clients(mon));
            for (layout, rows) in [
                (LayoutEnum::TILE, 1),
                (LayoutEnum::VSTACK, 1),
                (LayoutEnum::SCROLLING, 1),
                (LayoutEnum::SCROLLING, 4),
            ] {
                jwm.state.monitors[mon].lt = Rc::new(layout.clone());
                if layout == LayoutEnum::SCROLLING {
                    let strip = jwm.scrolling_state_for_monitor_mut_or_default(mon).unwrap();
                    strip.columns = keys.chunks(rows).map(<[_]>::to_vec).collect();
                    strip.ensure_column_metadata();
                }
                for _ in 0..4 {
                    jwm.arrangemon(&mut backend, mon);
                }
                let before = crate::alloc_counter::current().unwrap();
                for _ in 0..32 {
                    jwm.arrangemon(&mut backend, mon);
                }
                let allocations = crate::alloc_counter::current().unwrap() - before;
                eprintln!(
                    "{} {count} clients ({rows} per column), {allocations} allocations / 32 reflows",
                    layout.0
                );
            }
        }
    }

    #[test]
    fn layout_markers_stay_below_the_default_log_level() {
        // Every layout entry point logs one `via pure layout engine` line,
        // and one of them runs per monitor per arrange — i.e. on every map,
        // unmap, tag switch and focus cycle, against a release default filter
        // of `info`. The needle is assembled at runtime, and the haystack
        // stops at this module, so it cannot match here.
        const SOURCE: &str = include_str!("implementations.rs");
        let body = SOURCE
            .split_once("#[cfg(test)]")
            .expect("the test module")
            .0;
        let needle = format!("{}!(", "info");
        assert!(
            !body.contains(&needle),
            "a layout entry point regained an info-level marker line"
        );
    }
}
