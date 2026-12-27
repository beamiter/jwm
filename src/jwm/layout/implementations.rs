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
use crate::core::layout::{
    self as core_layout, LayoutClient, LayoutParams, LayoutResult, ScrollingParams,
};
use crate::core::models::{ClientKey, MonitorKey, ScrollingState};
use crate::core::types::Rect;
use crate::jwm::Jwm;
use log::debug;

impl Jwm {
    /// Step 1 of the layout pipeline: monitor parameters plus the tileable
    /// clients, with smart borders/gaps already applied. `None` means there
    /// is nothing to lay out.
    fn layout_inputs(
        &mut self,
        mon_key: MonitorKey,
    ) -> Option<(LayoutParams, Vec<(ClientKey, f32, i32)>)> {
        let (wx, wy, ww, wh, mfact, nmaster, _monitor_num, _client_y_offset) =
            self.get_monitor_info(mon_key);

        // 优先使用 statusbar 的真实几何
        let screen_area = self
            .monitor_work_area(mon_key)
            .unwrap_or(Rect::new(wx, wy, ww, wh));

        let raw_clients = self.collect_tileable_clients(mon_key);
        if raw_clients.is_empty() {
            return None;
        }

        let (_effective_border, effective_gap) = self.apply_smart_borders(mon_key, &raw_clients);

        Some((
            LayoutParams {
                screen_area,
                n_master: nmaster,
                m_fact: mfact,
                gap: effective_gap,
            },
            raw_clients,
        ))
    }

    /// Convert collected clients into the pure engine's input structure.
    fn to_layout_clients(&self, raw: &[(ClientKey, f32, i32)]) -> Vec<LayoutClient<ClientKey>> {
        let default_border = CONFIG.load().border_px() as i32;
        raw.iter()
            .map(|&(key, factor, _)| LayoutClient {
                key,
                factor,
                border_w: self
                    .state
                    .clients
                    .get(key)
                    .map(|c| c.geometry.border_w)
                    .unwrap_or(default_border),
            })
            .collect()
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
        let Some((params, raw_clients)) = self.layout_inputs(mon_key) else {
            return;
        };
        let layout_clients = self.to_layout_clients(&raw_clients);
        let results = calc_fn(&params, &layout_clients);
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
        let Some((params, raw_clients)) = self.layout_inputs(mon_key) else {
            return;
        };

        // vstack's design puts the focused client at clients[0] (the main
        // card at the bottom of the V); reorder before handing off.
        let sel_key = self.state.monitors.get(mon_key).and_then(|m| m.sel);
        let mut ordered = raw_clients;
        if let Some(sk) = sel_key {
            if let Some(pos) = ordered.iter().position(|&(k, _, _)| k == sk) {
                let item = ordered.remove(pos);
                ordered.insert(0, item);
            }
        }

        let layout_clients = self.to_layout_clients(&ordered);
        let results = core_layout::calculate_vstack(&params, &layout_clients);
        self.apply_layout_results(backend, mon_key, params.screen_area, params.gap, results);
    }

    pub(crate) fn scrolling(&mut self, backend: &mut dyn Backend, mon_key: MonitorKey) {
        debug!("[scrolling] via pure layout engine");
        let Some((params, raw_clients)) = self.layout_inputs(mon_key) else {
            return;
        };

        let Some(state_key) = self.scrolling_state_key(mon_key) else {
            return;
        };
        let config = CONFIG.load();
        let rules = &config.behavior().scrolling_column_width_rules;
        let clients = &self.state.clients;
        let state = self
            .scrolling_states
            .entry(state_key)
            .or_insert_with(ScrollingState::new);
        state.sync_visible_clients(raw_clients.iter().map(|&(key, _, _)| key), |key| {
            let client = clients.get(key)?;
            super::scrolling::scrolling_column_width_rule_for_window(
                &client.name,
                &client.class,
                &client.instance,
                rules,
            )
        });
        if let Some(key) = self.state.monitors.get(mon_key).and_then(|m| m.sel) {
            state.remember_focus(key);
        }
        let focus_col = state.focused_column_index().unwrap_or(0);

        // Borrow the live strip directly. The pure engine only needs the
        // layout fields, not a second owned copy of the nested key vectors.
        let default_border = config.border_px() as i32;
        let columns: Vec<Vec<_>> = state
            .columns
            .iter()
            .map(|column| {
                column
                    .iter()
                    .map(|&key| {
                        let client = clients.get(key);
                        LayoutClient {
                            key,
                            factor: client.map_or(1.0, |c| c.state.client_fact),
                            border_w: client.map_or(default_border, |c| c.geometry.border_w),
                        }
                    })
                    .collect()
            })
            .collect();

        let scroll_params = ScrollingParams {
            screen_area: params.screen_area,
            column_width_ratio: params.m_fact,
            column_width_factors: state.column_width_factors.clone(),
            gap: params.gap,
            viewport_x: state.viewport_x,
        };
        let (results, new_vp_x) =
            core_layout::calculate_scrolling(&scroll_params, &columns, focus_col);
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

        let raw_clients = self.collect_tileable_clients(mon_key);
        if raw_clients.is_empty() {
            return;
        }

        // 全屏模式下 border_w = 0
        for &(key, _, _) in &raw_clients {
            if let Some(client) = self.state.clients.get_mut(key) {
                client.geometry.border_w = 0;
            }
        }
        let layout_clients: Vec<LayoutClient<ClientKey>> = raw_clients
            .iter()
            .map(|&(key, factor, _)| LayoutClient {
                key,
                factor,
                border_w: 0,
            })
            .collect();

        let params = LayoutParams {
            screen_area: Rect::new(mx, my, mw, mh),
            n_master: 0,
            m_fact: 0.0,
            gap: 0,
        };

        let results = core_layout::calculate_fullscreen(&params, &layout_clients);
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
                    .filter(|&&ck| self.is_client_visible_on_monitor(ck, mon_key))
                    .count()
            })
            .unwrap_or(0);
        if visible_count > 0 {
            if let Some(monitor) = self.state.monitors.get_mut(mon_key) {
                monitor.lt_symbol = format!("[{}]", visible_count);
            }
        }

        let raw_clients = self.collect_tileable_clients(mon_key);
        if raw_clients.is_empty() {
            return;
        }
        // apply_smart_borders still sets each client's border_w. Monocle
        // uses no gap by design.
        let (_effective_border, _gap) = self.apply_smart_borders(mon_key, &raw_clients);

        let layout_clients = self.to_layout_clients(&raw_clients);
        let screen_area = self
            .monitor_work_area(mon_key)
            .unwrap_or(Rect::new(wx, wy, ww, wh));
        let params = LayoutParams {
            screen_area,
            n_master: 0, // 不相关
            m_fact: 0.0, // 不相关
            gap: 0,      // monocle 不使用 gap
        };
        let results = core_layout::calculate_monocle(&params, &layout_clients);
        self.apply_layout_results(backend, mon_key, params.screen_area, params.gap, results);
    }
}

#[cfg(test)]
mod tests {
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
