//! Overview 模式 - Alt+Ctrl+Tab 3D 棱镜轮播视图

use crate::backend::api::Backend;
use crate::core::models::ClientKey;
use crate::jwm::double_click::DoubleClick;
use crate::jwm::features::overview_plan::{ActivationPlan, CyclePlan, plan_activation, plan_steps};
use crate::jwm::{Jwm, WMArgEnum};

#[derive(Debug, Clone)]
enum PointerPress {
    // A lone window can be confirmed, but has no neighbour to turn to.
    Primary(Option<Turn>),
    Cancel,
}

/// Horizontal travel in face units. Keep the unspent fraction relative
/// to the selected window so wrapping and sliding the subset stay seamless.
#[derive(Debug, Clone)]
struct Turn {
    last_x: f64,
    pixels_per_face: f64,
    offset: f64,
}

impl Turn {
    fn new(x: f64, width: f64) -> Self {
        Self {
            last_x: x,
            pixels_per_face: (width / 6.).clamp(72., 480.),
            offset: 0.,
        }
    }

    fn drag_to(&mut self, x: f64) -> Option<(isize, f32)> {
        if !x.is_finite() || x == self.last_x {
            return None;
        }
        // Pull the front face left to reveal its right-hand neighbour.
        let travel = self.offset + (self.last_x - x) / self.pixels_per_face;
        if travel.abs() > i32::MAX as f64 {
            return None;
        }
        self.last_x = x;
        // Switch at 55% in either direction. Crossing back requires 10%
        // of deliberate movement, so a shaky hand cannot chatter at 50%.
        let steps = (travel.abs() + 0.45).floor().copysign(travel);
        self.offset = travel - steps;
        Some((steps as isize, self.offset as f32))
    }
}

/// Overview 模式状态（3D 窗口切换器）
#[derive(Debug, Default, Clone)]
pub struct OverviewState {
    /// Overview 模式是否激活
    pub active: bool,
    /// X11 may already have a pointer grab. Keep keyboard navigation
    /// available in that case and release only grabs we actually took.
    pub(crate) pointer_grabbed: bool,
    /// The work area and grab belong to the opening monitor, even when a
    /// pointer event crosses a seam or a hotplug moves the visible clients.
    pub(super) owner: Option<crate::jwm::MonitorKey>,
    /// A replacement face after a withdrawal is only a preview. Enter from
    /// the same event batch must not focus it without an explicit choice.
    pub(super) replacement: bool,
    press: Option<PointerPress>,
    confirm: DoubleClick<ClientKey>,
    /// 当前选中的窗口索引
    pub index: usize,
    /// 参与 overview 的客户端列表
    pub clients: Vec<ClientKey>,
    /// 滑动窗口偏移（用于超过6个客户端时）
    pub slide_offset: usize,
}

impl OverviewState {
    pub fn new() -> Self {
        Self::default()
    }

    /// 激活 overview 模式，并返回首帧合成器子集计划。
    pub fn activate(
        &mut self,
        clients: Vec<ClientKey>,
        focused_index: Option<usize>,
    ) -> Option<ActivationPlan> {
        let Some(plan) = plan_activation(clients.len(), focused_index) else {
            self.deactivate();
            return None;
        };
        self.owner = None;
        self.replacement = false;
        self.active = true;
        self.press = None;
        self.confirm.clear();
        self.clients = clients;
        self.index = plan.index;
        self.slide_offset = plan.window_start;
        Some(plan)
    }

    /// 退出 overview 模式
    pub fn deactivate(&mut self) {
        self.owner = None;
        self.replacement = false;
        self.active = false;
        self.pointer_grabbed = false;
        self.press = None;
        self.confirm.clear();
        self.clients.clear();
        self.index = 0;
        self.slide_offset = 0;
    }

    /// 切换到下一个窗口
    pub fn next(&mut self) {
        self.step(1);
    }

    /// 切换到上一个窗口
    pub fn previous(&mut self) {
        self.step(-1);
    }

    pub(super) fn step(&mut self, steps: isize) -> Option<CyclePlan> {
        let plan = plan_steps(self.index, self.slide_offset, self.clients.len(), steps)?;
        self.confirm.clear();
        self.replacement = false;
        self.index = plan.index;
        self.slide_offset = plan.slide_offset;
        Some(plan)
    }

    /// 获取当前选中的客户端
    pub fn get_selected_client(&self) -> Option<ClientKey> {
        self.clients.get(self.index).copied()
    }

    fn click_target(&self, (x, y): (f64, f64)) -> Option<(i32, i32, ClientKey)> {
        let client = self.get_selected_client()?;
        (x.is_finite() && y.is_finite()).then_some((x.round() as i32, y.round() as i32, client))
    }

    /// 获取当前窗口数量
    pub fn client_count(&self) -> usize {
        self.clients.len()
    }

    /// 获取可见窗口范围（用于棱镜渲染）
    /// 最多显示 6 个窗口，当前选中的在中间
    pub fn get_visible_range(&self) -> (usize, usize) {
        use crate::jwm::features::overview_plan::{MAX_VISIBLE, window_start};

        let count = self.clients.len();
        let start = window_start(self.index, count);
        (start, (start + MAX_VISIBLE).min(count))
    }

    /// 调整滑动偏移以保持当前选中窗口可见
    fn adjust_slide_offset(&mut self) {
        self.slide_offset =
            crate::jwm::features::overview_plan::window_start(self.index, self.clients.len());
    }

    /// 跳转到指定索引
    pub fn jump_to(&mut self, index: usize) {
        if index < self.clients.len() {
            self.confirm.clear();
            self.replacement = false;
            self.index = index;
            self.adjust_slide_offset();
        }
    }

    /// 获取客户端在可见范围内的相对位置
    pub fn get_relative_position(&self, client_key: ClientKey) -> Option<usize> {
        self.clients
            .iter()
            .position(|&c| c == client_key)
            .and_then(|pos| {
                let (start, end) = self.get_visible_range();
                if pos >= start && pos < end {
                    Some(pos - start)
                } else {
                    None
                }
            })
    }
}

impl Jwm {
    pub(crate) fn press_overview_pointer(
        &mut self,
        backend: &mut dyn Backend,
        button: u8,
        time: u32,
    ) {
        let overview = &mut self.features.overview;
        if button != 1 || overview.press.is_some() {
            overview.confirm.clear();
        }
        if !overview.pointer_grabbed || overview.press.is_some() {
            return;
        }
        match button {
            1 => {
                let Some((x, y, client)) = overview.click_target(self.last_mouse_root) else {
                    overview.confirm.clear();
                    return;
                };
                overview.confirm.press(time, x, y, client);
                let turn = self
                    .state
                    .sel_mon
                    .and_then(|key| self.state.monitors.get(key))
                    .filter(|_| overview.client_count() > 1)
                    .map(|mon| Turn::new(self.last_mouse_root.0, mon.geometry.w_w as f64));
                if turn.is_some() {
                    backend.compositor_set_overview_drag(Some((0, 0.)));
                }
                overview.press = Some(PointerPress::Primary(turn));
            }
            3 => overview.press = Some(PointerPress::Cancel),
            _ => {}
        }
    }

    pub(crate) fn move_overview_pointer(&mut self, backend: &mut dyn Backend) {
        let overview = &mut self.features.overview;
        if let Some((x, y, client)) = overview.click_target(self.last_mouse_root) {
            overview.confirm.track_pointer(x, y, client);
        } else {
            overview.confirm.clear();
        }
        let Some(PointerPress::Primary(Some(turn))) = &mut overview.press else {
            return;
        };
        let Some((steps, offset)) = turn.drag_to(self.last_mouse_root.0) else {
            return;
        };
        if steps != 0 {
            self.step_overview(backend, steps);
            // Stepping also prunes windows that vanished during the drag.
            if self.features.overview.client_count() < 2 {
                self.cancel_overview_pointer(backend);
                return;
            }
        }
        backend.compositor_set_overview_drag(Some((steps, offset)));
    }

    pub(crate) fn release_overview_pointer(
        &mut self,
        backend: &mut dyn Backend,
        button: u8,
        time: u32,
    ) {
        // Nested Host::focus(false) retires modal holds with an offscreen
        // release. Its endpoint is neither a swipe nor a right click. The
        // same coordinates can be real on a multi-output desktop.
        if time == 0
            && self.last_mouse_root == (-1., -1.)
            && matches!(
                self.runtime_backend.as_str(),
                "wayland-winit" | "wayland-x11"
            )
        {
            self.cancel_overview_pointer(backend);
            return;
        }
        match (button, &self.features.overview.press) {
            (1, Some(PointerPress::Primary(_))) => {
                // A fast swipe may deliver the final position only on release.
                self.move_overview_pointer(backend);
                self.finish_overview_press(backend);
                let overview = &mut self.features.overview;
                if let Some((x, y, client)) = overview.click_target(self.last_mouse_root)
                    && overview.confirm.release(time, x, y, client)
                {
                    overview.replacement = false;
                    if let Err(error) = self.toggle_overview(backend, &WMArgEnum::Int(0)) {
                        log::error!("Could not confirm overview selection: {error}");
                    }
                }
            }
            (3, Some(PointerPress::Cancel)) => self.close_overview(backend),
            _ => {}
        }
    }

    pub(crate) fn cancel_overview_pointer(&mut self, backend: &mut dyn Backend) {
        self.features.overview.confirm.clear();
        self.finish_overview_press(backend);
    }

    fn finish_overview_press(&mut self, backend: &mut dyn Backend) {
        if matches!(
            self.features.overview.press.take(),
            Some(PointerPress::Primary(Some(_)))
        ) {
            backend.compositor_set_overview_drag(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_test_keys(count: usize) -> Vec<ClientKey> {
        use slotmap::SlotMap;
        let mut map = SlotMap::new();
        (0..count).map(|_| map.insert(())).collect()
    }

    #[test]
    fn turn_tracks_both_directions_with_hysteresis_and_coalesced_motion() {
        for scale in [0.5, 1., 2.] {
            let mut turn = Turn::new(800. * scale, 1200. * scale);
            assert_eq!(turn.drag_to(f64::NAN), None);
            assert_eq!(turn.drag_to(800. * scale), None);
            for (x, steps, offset) in [
                (740., 0, 0.3),
                (696., 0, 0.52),
                (680., 1, -0.4),
                (704., 0, -0.52),
                (720., -1, 0.4),
                (160., 3, 0.2),
                (1060., -4, -0.3),
            ] {
                let (delta, remainder) = turn.drag_to(x * scale).unwrap();
                assert_eq!(delta, steps);
                assert!((remainder - offset).abs() < 1e-5);
            }
        }
    }

    #[test]
    fn test_overview_navigation() {
        let mut state = OverviewState::new();
        let clients = create_test_keys(5);

        state.activate(clients.clone(), None).unwrap();
        assert!(state.active);
        assert_eq!(state.client_count(), 5);
        assert_eq!(state.index, 0);

        // 向前导航
        state.next();
        assert_eq!(state.index, 1);

        state.next();
        assert_eq!(state.index, 2);

        // 向后导航
        state.previous();
        assert_eq!(state.index, 1);

        // 循环
        state.jump_to(4);
        state.next();
        assert_eq!(state.index, 0);
    }

    #[test]
    fn test_visible_range_small() {
        let mut state = OverviewState::new();
        let clients = create_test_keys(4);

        state.activate(clients, None).unwrap();
        let (start, end) = state.get_visible_range();
        assert_eq!(start, 0);
        assert_eq!(end, 4);
    }

    #[test]
    fn test_visible_range_large() {
        let mut state = OverviewState::new();
        let clients = create_test_keys(10);

        state.activate(clients, None).unwrap();

        // 初始位置
        let (start, end) = state.get_visible_range();
        assert_eq!(end - start, 6);

        // 跳到中间
        state.jump_to(5);
        let (start, end) = state.get_visible_range();
        assert_eq!(end - start, 6);
        assert!(start <= 5 && 5 < end);
    }

    #[test]
    fn test_deactivate() {
        let mut state = OverviewState::new();
        let clients = create_test_keys(3);

        state.activate(clients, None).unwrap();
        state.next();

        state.deactivate();
        assert!(!state.active);
        assert_eq!(state.client_count(), 0);
        assert_eq!(state.index, 0);
    }

    #[test]
    fn activation_keeps_state_and_first_prism_on_the_focused_window() {
        let mut state = OverviewState::new();
        let clients = create_test_keys(10);

        let plan = state.activate(clients.clone(), Some(7)).unwrap();

        assert_eq!(state.index, 7);
        assert_eq!(state.slide_offset, plan.window_start);
        assert_eq!(state.get_selected_client(), Some(clients[7]));
        assert_eq!((plan.window_start, plan.window_end), (4, 10));
        assert_eq!(plan.selected_in_window, 3);
    }

    #[test]
    fn activating_an_empty_list_clears_previous_state() {
        let mut state = OverviewState::new();
        state.activate(create_test_keys(3), Some(1)).unwrap();

        assert_eq!(state.activate(Vec::new(), None), None);
        assert!(!state.active);
        assert!(state.clients.is_empty());
        assert_eq!(state.index, 0);
        assert_eq!(state.slide_offset, 0);
    }
}
