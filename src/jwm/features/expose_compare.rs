//! Compare two live Exposé cells, without activating or arranging their clients.
//! Keep only IDs into the existing generation-checked search snapshot.
use super::{expose_plan::ExposeCandidate, expose_transfer::Gesture};
use crate::backend::{
    api::Backend,
    common_define::{Mods, WindowId, keys},
};
use crate::jwm::Jwm;

#[derive(Clone, Copy, Debug)]
pub(super) struct Comparison {
    anchor: WindowId,
    other: WindowId,
    pub(super) position: usize,
    pub(super) total: usize,
}

#[derive(Clone, Copy)]
pub(super) enum Step {
    Keep,
    Next,
    Previous,
    First,
    Last,
}

impl Comparison {
    /// Walk in opening order starting just after the anchor, wrapping once.
    /// If either published identity is missing, leave the full list intact.
    pub(super) fn project(
        &mut self,
        list: &mut Vec<ExposeCandidate>,
        step: Step,
    ) -> Option<WindowId> {
        let n = list.len();
        let fixed = list.iter().position(|entry| entry.0 == self.anchor)?;
        let active = list.iter().position(|entry| entry.0 == self.other)?;
        if active == fixed {
            return None;
        }
        let count = n - 1;
        let index = (active + n - fixed - 1) % n;
        let next = match step {
            Step::Keep => index,
            Step::Next => (index + 1) % count,
            Step::Previous => (index + count - 1) % count,
            Step::First => 0,
            Step::Last => count - 1,
        };
        list.rotate_left(fixed);
        list.swap(1, next + 1);
        list.truncate(2);
        self.other = list[1].0;
        self.position = next + 1;
        self.total = count;
        Some(self.other)
    }

    pub(super) fn anchor(self) -> WindowId {
        self.anchor
    }
}

impl Jwm {
    pub(crate) fn comparing_expose_windows(&self) -> bool {
        self.features
            .expose_client_keys
            .search
            .as_ref()
            .is_some_and(|s| s.comparison.is_some())
    }

    pub(super) fn toggle_expose_comparison(
        &mut self,
        backend: &mut dyn Backend,
        hit: Option<WindowId>,
    ) {
        let grid = &mut self.features.expose_client_keys;
        if grid.transfer.is_some() || grid.decision.is_some() {
            return;
        }
        let Some(search) = &mut grid.search else {
            return;
        };
        if let Some(pair) = search.comparison.take() {
            self.refresh_expose_selection(backend, Some(pair.anchor), Step::Keep);
            return;
        }
        let Some(anchor) = hit.or_else(|| grid.order.first().copied()) else {
            return;
        };
        let Some(index) = grid.order.iter().position(|id| *id == anchor) else {
            return;
        };
        if grid.order.len() < 2 {
            return;
        }
        search.comparison = Some(Comparison {
            anchor,
            other: grid.order[(index + 1) % grid.order.len()],
            position: 1,
            total: grid.order.len() - 1,
        });
        self.refresh_expose_selection(backend, None, Step::Keep);
    }

    pub(super) fn step_expose_comparison(&mut self, backend: &mut dyn Backend, step: Step) {
        self.refresh_expose_selection(backend, None, step);
    }

    /// A false result passes the key to normal dispatch. While inspecting a
    /// pair don't let close, move, typing or repeat mutate either client.
    pub(crate) fn expose_comparison_key(
        &mut self,
        backend: &mut dyn Backend,
        key: u32,
        mods: Mods,
        repeat: bool,
    ) -> bool {
        let grid = &self.features.expose_client_keys;
        if key == keys::KEY_F2 && mods.is_empty() && self.expose_compare_shortcut() {
            if !repeat {
                let selected = backend.compositor_expose_selected();
                self.toggle_expose_comparison(backend, selected);
            }
            return true;
        }
        if matches!(
            grid.transfer,
            Some(Gesture::CompareButton(..) | Gesture::CompareCell(_))
        ) {
            if key == keys::KEY_Escape {
                self.features.expose_client_keys.transfer = None;
            }
            return true;
        }
        if !self.comparing_expose_windows() {
            return false;
        }
        match key {
            keys::KEY_Escape => {
                if !repeat {
                    self.toggle_expose_comparison(backend, None);
                }
            }
            keys::KEY_Return | keys::KEY_KP_Enter => {
                return repeat || backend.compositor_expose_selected().is_none();
            }
            keys::KEY_Tab | keys::KEY_ISO_Left_Tab
                if !mods.intersects(Mods::CONTROL | Mods::ALT | Mods::SUPER) =>
            {
                let selected = backend.compositor_expose_selected();
                if let Some(&target) = grid.order.iter().find(|&&id| Some(id) != selected)
                    && self.live_expose_client(target).is_some()
                {
                    backend.compositor_expose_select(Some(target));
                }
            }
            keys::KEY_Left | keys::KEY_Up | keys::KEY_Page_Up => {
                self.step_expose_comparison(backend, Step::Previous)
            }
            keys::KEY_Right | keys::KEY_Down | keys::KEY_Page_Down => {
                self.step_expose_comparison(backend, Step::Next)
            }
            keys::KEY_Home => self.step_expose_comparison(backend, Step::First),
            keys::KEY_End => self.step_expose_comparison(backend, Step::Last),
            keys::KEY_BackSpace | keys::KEY_Delete => {}
            _ => {
                return !mods.intersects(Mods::CONTROL | Mods::ALT | Mods::SUPER)
                    && Self::system_ui_char(key, mods).is_some();
            }
        }
        true
    }
}
