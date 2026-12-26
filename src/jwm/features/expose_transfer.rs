//! A transfer owns the original client and the exact published destinations.
//! Neither a focus change nor an asynchronous refresh can retarget a release.
use super::{expose_compare::Step, expose_plan, tags_overview};
use crate::backend::api::Backend;
use crate::backend::common_define::{Mods, WindowId, keys};
use crate::backend::compositor_common::{
    expose::{
        TransferCue,
        search::{CompareControl, SearchBar},
        shelf::Shelf,
    },
    tags_grid,
};
use crate::config::CONFIG;
use crate::core::models::{ClientKey, MonitorKey};
use crate::jwm::{Jwm, types::WMArgEnum};
use std::sync::Arc;

#[derive(Clone, Copy, Debug)]
pub(super) struct Source {
    key: ClientKey,
    window: WindowId,
    monitor: MonitorKey,
    tags: u32,
    index: usize,
    sticky: bool,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Gesture {
    SearchInput,
    CompareButton(CompareControl, Option<WindowId>),
    CompareCell(WindowId),
    ClickTag(usize),
    Pointer {
        source: Source,
        start: [f32; 2],
        dragging: bool,
    },
    Keyboard {
        source: Source,
        target: usize,
    },
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

impl Jwm {
    pub(super) fn publish_expose_shelf(&mut self, backend: &mut dyn Backend) {
        if self.comparing_expose_windows() {
            backend.compositor_set_expose_shelf(None);
            return;
        }
        let config = CONFIG.load();
        let Some(monitor) = self
            .state
            .sel_mon
            .filter(|&mk| !self.monitor_key_is_locked(mk))
        else {
            backend.compositor_set_expose_shelf(None);
            return;
        };
        let snapshot = self.tags_overview_state(monitor);
        let font = crate::backend::compositor_font::ui_font_pixel_size(config.system_ui_font());
        let live = tags_overview::live_cells(&snapshot);
        let mut shelf = Shelf::new(
            self.system_ui_viewport().rect(),
            snapshot.cells,
            config.tags_length(),
            font,
        );
        let grid = &mut self.features.expose_client_keys;
        if let Some(shelf) = &mut shelf {
            let indices: std::collections::HashMap<_, _> = grid
                .order
                .iter()
                .enumerate()
                .map(|(i, &window)| (window, i))
                .collect();
            for cell in live {
                let frame = shelf.geometry.cells[cell.cell].frame;
                for (window, norm) in cell.windows {
                    if let Some(&index) = indices.get(&window) {
                        shelf.live.push((
                            index,
                            crate::backend::compositor_common::layout_strip::window_rect(
                                frame, norm,
                            ),
                        ));
                    }
                }
            }
        }
        let shelf = shelf.map(Arc::new);
        grid.shelf = shelf.clone();
        grid.outputs = snapshot.output_geometry;
        grid.destinations = snapshot.targets;
        backend.compositor_set_expose_shelf(shelf);
    }

    fn expose_source(&self, window: WindowId) -> Option<Source> {
        let grid = &self.features.expose_client_keys;
        let key = self.live_expose_client(window)?;
        let client = self.state.clients.get(key)?;
        Some(Source {
            key,
            window,
            monitor: client.mon?,
            tags: client.state.tags,
            index: grid.order.iter().position(|w| *w == window)?,
            sticky: client.state.is_sticky,
        })
    }

    fn current_expose_source(&self, source: Source) -> bool {
        if self.live_expose_client(source.window) != Some(source.key) {
            return false;
        }
        let c = &self.state.clients[source.key];
        !source.sticky
            && !c.state.is_sticky
            && !c.state.is_hidden
            && !c.state.is_swallowed
            && c.mon == Some(source.monitor)
            && c.state.tags == source.tags
            && !self.monitor_key_is_locked(source.monitor)
    }

    fn expose_destination(&self, index: usize) -> Option<(MonitorKey, u32)> {
        let grid = &self.features.expose_client_keys;
        let (monitor, tag) = *grid.destinations.get(index)?;
        let count = CONFIG.load().tags_length();
        if count.checked_mul(grid.outputs.len()) != Some(grid.destinations.len())
            || self.monitor_key_is_locked(monitor)
        {
            return None;
        }
        let outputs = self
            .state
            .monitor_order
            .iter()
            .copied()
            .filter(|mk| !self.monitor_key_is_locked(*mk))
            .filter_map(|mk| {
                let g = &self.state.monitors.get(mk)?.geometry;
                Some((mk, [g.m_x, g.m_y, g.m_w, g.m_h, g.w_x, g.w_y, g.w_w, g.w_h]))
            });
        if outputs.ne(grid.outputs.iter().copied()) {
            return None;
        }
        Some((monitor, tags_overview::commit_mask(tag, count)?))
    }

    fn expose_cell(&self, [x, y]: [f32; 2]) -> Option<usize> {
        let shelf = self.features.expose_client_keys.shelf.as_deref()?;
        tags_grid::cell_at(&shelf.geometry, None, x, y)
    }

    pub(crate) fn start_expose_press(
        &mut self,
        backend: &mut dyn Backend,
        window: WindowId,
        point: [f32; 2],
    ) -> bool {
        if !self.features.expose_active || !point.iter().all(|v| v.is_finite()) {
            return false;
        }
        let Some(source) = self.expose_source(window) else {
            return false;
        };
        if self.features.expose_client_keys.shelf.is_none() {
            return false;
        }
        self.features.expose_client_keys.transfer = Some(Gesture::Pointer {
            source,
            start: point,
            dragging: false,
        });
        backend.compositor_expose_select(Some(window));
        true
    }

    pub(crate) fn start_expose_compare_press(&mut self, window: WindowId) {
        self.features.expose_client_keys.transfer = Some(Gesture::CompareCell(window));
    }

    fn expose_header(&self, backend: &mut dyn Backend) -> Option<SearchBar> {
        let (w, h) = backend
            .compositor_expose_size()
            .unwrap_or((self.s_w as u32, self.s_h as u32));
        let font =
            crate::backend::compositor_font::ui_font_pixel_size(CONFIG.load().system_ui_font());
        SearchBar::new([0., 0., w as f32, h as f32], font)
    }

    fn expose_compare_hit(&self, bar: &SearchBar, point: [f32; 2]) -> Option<CompareControl> {
        let grid = &self.features.expose_client_keys;
        let search = grid.search.as_ref()?;
        bar.compare_controls(
            search.comparison.map(|pair| (pair.position, pair.total)),
            grid.order.len() > 1 && search.application.is_none(),
        )
        .find_map(|(control, [x, y, w, h])| {
            (point[0] >= x && point[0] < x + w && point[1] >= y && point[1] < y + h)
                .then_some(control)
        })
    }

    pub(crate) fn intercept_expose_press(
        &mut self,
        backend: &mut dyn Backend,
        button: u8,
        point: [f32; 2],
    ) -> bool {
        let grid = &self.features.expose_client_keys;
        if grid.transfer.is_some() || grid.decision.is_some() {
            return true;
        }
        let comparing = self.comparing_expose_windows();
        if comparing && (4..=7).contains(&button) {
            self.step_expose_comparison(
                backend,
                if button == 4 || button == 6 {
                    Step::Previous
                } else {
                    Step::Next
                },
            );
            return true;
        }
        if let Some(bar) = self.expose_header(backend) {
            let [x, y, w, h] = bar.rect;
            if point[0] >= x && point[0] < x + w && point[1] >= y && point[1] < y + h {
                if button == 1 {
                    if let Some(control) = self.expose_compare_hit(&bar, point) {
                        self.features.expose_client_keys.transfer = Some(Gesture::CompareButton(
                            control,
                            backend.compositor_expose_selected(),
                        ));
                        return true;
                    }
                    if comparing {
                        return true;
                    }
                    if grid
                        .search
                        .as_ref()
                        .is_some_and(|s| s.application.is_some())
                        && let Some([x, y, w, h]) = bar.application_rect()
                        && point[0] >= x
                        && point[0] < x + w
                        && point[1] >= y
                        && point[1] < y + h
                    {
                        self.toggle_expose_application(backend, None);
                    } else if let Some(search) = &mut self.features.expose_client_keys.search {
                        if !search.editing && search.query.is_empty() {
                            search.origin = backend.compositor_expose_selected();
                        }
                        search.editing = true;
                    }
                    self.features.expose_client_keys.transfer = Some(Gesture::SearchInput);
                    self.publish_expose_search(backend);
                }
                return true;
            }
        }
        if comparing {
            if button == 1
                && let Some(window) = backend.compositor_expose_click(point[0], point[1])
            {
                self.features.expose_client_keys.transfer = Some(Gesture::CompareCell(window));
            }
            return true;
        }
        if let Some(shelf) = &grid.shelf
            && tags_grid::panel_contains(&shelf.geometry, point[0], point[1])
        {
            if button == 1 {
                self.features.expose_client_keys.transfer =
                    self.expose_cell(point).map(Gesture::ClickTag);
            }
            return true;
        }
        false
    }

    fn dragged(start: [f32; 2], point: [f32; 2]) -> bool {
        let threshold = CONFIG.load().drag_threshold_px().max(1) as f32;
        (point[0] - start[0]).hypot(point[1] - start[1]) >= threshold
    }

    pub(crate) fn move_expose_pointer(&mut self, backend: &mut dyn Backend, point: [f32; 2]) {
        let Some(Gesture::Pointer {
            source,
            start,
            dragging,
        }) = self.features.expose_client_keys.transfer
        else {
            return;
        };
        if !point.iter().all(|v| v.is_finite()) {
            self.cancel_expose_transfer(backend);
            return;
        }
        if !dragging && !Self::dragged(start, point) {
            return;
        }
        if !self.current_expose_source(source) {
            self.cancel_expose_transfer(backend);
            return;
        }
        self.features.expose_client_keys.transfer = Some(Gesture::Pointer {
            source,
            start,
            dragging: true,
        });
        let target = self.expose_cell(point);
        if !dragging {
            backend.compositor_expose_select(Some(source.window));
        }
        backend.compositor_set_expose_transfer(Some(TransferCue {
            source: source.index,
            target,
            pointer: Some(point),
        }));
    }

    fn cancel_expose_transfer(&mut self, backend: &mut dyn Backend) {
        let Some(gesture) = self.features.expose_client_keys.transfer.take() else {
            return;
        };
        backend.compositor_set_expose_transfer(None);
        if let Gesture::Pointer { source, .. } | Gesture::Keyboard { source, .. } = gesture {
            backend.compositor_expose_select(
                self.live_expose_client(source.window)
                    .map(|_| source.window),
            );
        }
    }

    pub(crate) fn release_expose_press(
        &mut self,
        backend: &mut dyn Backend,
        point: [f32; 2],
    ) -> Result<()> {
        match self.features.expose_client_keys.transfer {
            Some(Gesture::CompareButton(control, window)) => {
                self.cancel_expose_transfer(backend);
                if self
                    .expose_header(backend)
                    .and_then(|bar| self.expose_compare_hit(&bar, point))
                    == Some(control)
                {
                    match control {
                        CompareControl::Back | CompareControl::Open => {
                            self.toggle_expose_comparison(backend, window);
                        }
                        CompareControl::Previous => {
                            self.step_expose_comparison(backend, Step::Previous)
                        }
                        CompareControl::Next => self.step_expose_comparison(backend, Step::Next),
                    }
                }
            }
            Some(Gesture::CompareCell(id)) => {
                self.cancel_expose_transfer(backend);
                if backend.compositor_expose_click(point[0], point[1]) == Some(id)
                    && self.live_expose_client(id).is_some()
                {
                    if !self.comparing_expose_windows() {
                        self.toggle_expose_comparison(backend, Some(id));
                    } else {
                        self.apply_expose_action(backend, expose_plan::plan_click(Some(id)))?;
                    }
                }
            }
            Some(Gesture::SearchInput) => {
                self.cancel_expose_transfer(backend);
            }
            None | Some(Gesture::Keyboard { .. }) => {}
            Some(Gesture::ClickTag(index)) => {
                self.cancel_expose_transfer(backend);
                if self.expose_cell(point) == Some(index)
                    && let Some((monitor, mask)) = self.expose_destination(index)
                {
                    self.apply_expose_action(backend, expose_plan::plan_escape())?;
                    self.switch_to_monitor(backend, monitor)?;
                    self.view(backend, &WMArgEnum::UInt(mask))?;
                }
            }
            Some(Gesture::Pointer {
                source,
                start,
                dragging,
            }) => {
                self.cancel_expose_transfer(backend);
                if dragging || Self::dragged(start, point) {
                    if let Some(index) = self.expose_cell(point) {
                        self.finish_expose_transfer(backend, source, index)?;
                    }
                } else if backend.compositor_expose_click(point[0], point[1]) == Some(source.window)
                {
                    self.apply_expose_action(
                        backend,
                        expose_plan::plan_click(Some(source.window)),
                    )?;
                }
            }
        }
        Ok(())
    }

    fn finish_expose_transfer(
        &mut self,
        backend: &mut dyn Backend,
        source: Source,
        index: usize,
    ) -> Result<()> {
        let Some((monitor, mask)) = self.expose_destination(index) else {
            return Ok(());
        };
        if !self.current_expose_source(source)
            || (monitor == source.monitor && source.tags & mask != 0)
            || !self.expose_search_accepts_action(backend, source.key)
        {
            return Ok(());
        }
        self.move_client_to_monitor_tag(backend, source.key, monitor, mask)?;
        if self.live_expose_client(source.window).is_none() {
            self.retire_expose_search_window(source.window);
        }
        if self.expose_search_filtered() {
            self.refresh_expose_search(backend);
            if !self.expose_search_has_windows() {
                return self.apply_expose_action(backend, expose_plan::plan_escape());
            }
            return Ok(());
        }
        // Keep the published order even after arrange changes the stack.
        // An active tag on a different display may keep the moved client visible.
        let windows =
            expose_plan::grid_windows(self.features.expose_client_keys.order.iter().filter_map(
                |&window| {
                    self.live_expose_client(window)
                        .map(|key| self.expose_candidate(key))
                },
            ));
        if windows.is_empty() {
            backend.compositor_set_expose_mode(true, Vec::new());
            return self.apply_expose_action(backend, expose_plan::plan_escape());
        }
        let select = windows
            .iter()
            .find(|w| w.0 == source.window)
            .unwrap_or(&windows[source.index.min(windows.len() - 1)])
            .0;
        self.remember_expose_grid(backend, windows.iter().map(|w| w.0));
        backend.compositor_set_expose_mode(true, windows);
        backend.compositor_expose_select(Some(select));
        Ok(())
    }

    pub(crate) fn expose_transfer_key(
        &mut self,
        backend: &mut dyn Backend,
        key: u32,
        mods: Mods,
        repeat: bool,
    ) -> Result<bool> {
        let grid = &self.features.expose_client_keys;
        let Some(shelf) = grid.shelf.as_ref() else {
            return Ok(false);
        };
        if grid.transfer.is_some() && key == keys::KEY_Escape {
            self.cancel_expose_transfer(backend);
            return Ok(true);
        }
        // Holding the confirmation key must not also activate the survivor.
        if repeat
            && matches!(
                key,
                keys::KEY_Return | keys::KEY_KP_Enter | keys::KEY_Escape
            )
        {
            return Ok(true);
        }
        if mods.intersects(Mods::ALT | Mods::SUPER | Mods::CONTROL) {
            // Keep the user's Exposé toggle available without letting a
            // modified close or commit act on an in-progress transfer.
            return Ok(grid.transfer.is_some()
                && matches!(
                    key,
                    keys::KEY_Delete
                        | keys::KEY_BackSpace
                        | keys::KEY_Return
                        | keys::KEY_KP_Enter
                        | keys::KEY_Left
                        | keys::KEY_Right
                        | keys::KEY_Down
                        | keys::KEY_Up
                ));
        }
        let (source, target) =
            match grid.transfer {
                None if key == keys::KEY_m && !repeat => {
                    let Some(source) = backend
                        .compositor_expose_selected()
                        .and_then(|w| self.expose_source(w))
                        .filter(|s| !s.sticky)
                    else {
                        return Ok(true);
                    };
                    let Some(target) = grid.destinations.iter().position(|&(mk, tag)| {
                        mk == source.monitor && source.tags & (1 << tag) != 0
                    }) else {
                        return Ok(true);
                    };
                    (source, target)
                }
                None => return Ok(false),
                Some(Gesture::Keyboard { source, target }) => {
                    if matches!(key, keys::KEY_Return | keys::KEY_KP_Enter) {
                        if !repeat {
                            self.cancel_expose_transfer(backend);
                            self.finish_expose_transfer(backend, source, target)?;
                        }
                        return Ok(true);
                    }
                    let next = match key {
                        keys::KEY_Home => 0,
                        keys::KEY_End => grid.destinations.len() - 1,
                        keys::KEY_Left | keys::KEY_Right | keys::KEY_Up | keys::KEY_Down => {
                            use crate::backend::api::ExposeNavDirection::*;
                            let dir = match key {
                                keys::KEY_Left => Left,
                                keys::KEY_Right => Right,
                                keys::KEY_Up => Up,
                                _ => Down,
                            };
                            shelf.neighbor(target, dir).unwrap_or(target)
                        }
                        _ => return Ok(true),
                    };
                    (source, next)
                }
                Some(_) => return Ok(true),
            };
        self.features.expose_client_keys.transfer = Some(Gesture::Keyboard { source, target });
        backend.compositor_set_expose_transfer(Some(TransferCue {
            source: source.index,
            target: Some(target),
            pointer: None,
        }));
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::WMClient;
    use crate::jwm::features::monitor_lock::test_support::{LockSpyBackend, jwm_on_two_monitors};

    #[test]
    fn expose_drop_checks_source_and_both_displays_before_committing() {
        for change in [
            "none",
            "active",
            "output",
            "membership",
            "hidden",
            "sticky",
            "locked",
        ] {
            let mut backend = LockSpyBackend::new();
            let mut jwm = jwm_on_two_monitors(&mut backend);
            let (left, right) = (jwm.state.monitor_order[0], jwm.state.monitor_order[1]);
            jwm.state.sel_mon = Some(left);
            let win = WindowId::from_raw(789);
            let mut client = WMClient::new(win);
            client.mon = Some(left);
            client.state.tags = 1;
            client.geometry.w = 420;
            client.geometry.h = 220;
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, left);
            jwm.features.expose_active = true;
            jwm.remember_expose_grid(&mut backend, std::iter::once(win));
            let grid = &jwm.features.expose_client_keys;
            let destination = usize::from(change != "active");
            let target = grid
                .destinations
                .iter()
                .position(|&pair| pair == (right, destination))
                .unwrap();
            let shelf = grid.shelf.as_ref().unwrap();
            let [x, y, w, h] = shelf.geometry.cells[target].cell;
            let end = [x + w / 2., y + h / 2.];
            assert!(jwm.start_expose_press(&mut backend, win, [100., 100.]));
            jwm.move_expose_pointer(&mut backend, end);
            match change {
                "output" => jwm.state.monitors[right].geometry.w_w -= 1,
                "membership" => jwm.state.clients[key].state.tags = 5,
                "hidden" => jwm.state.clients[key].state.is_hidden = true,
                "sticky" => jwm.state.clients[key].state.is_sticky = true,
                "locked" => {
                    jwm.features.monitor_lock.lock(1, (1920, 0, 1920, 1080));
                }
                _ => {}
            }
            let previous = jwm.state.clients[key].state.tags;
            jwm.release_expose_press(&mut backend, end).unwrap();
            let moved = matches!(change, "none" | "active");
            assert_eq!(
                jwm.state.clients[key].mon,
                Some(if moved { right } else { left }),
                "{change}"
            );
            assert_eq!(
                jwm.state.clients[key].state.tags,
                if moved { 1 << destination } else { previous },
                "{change}"
            );
            assert_eq!(jwm.state.monitors[left].get_active_tags(), 1);
            assert_eq!(jwm.state.monitors[right].get_active_tags(), 1);
            assert!(jwm.features.expose_client_keys.transfer.is_none());
            if change == "active" {
                assert!(jwm.features.expose_active);
                assert_eq!(jwm.features.expose_client_keys.order, [win]);
            }
        }
    }
}
