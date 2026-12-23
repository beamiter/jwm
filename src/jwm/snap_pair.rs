//! Interaction state for the last confirmed pair. The geometry planner is
//! shared with Snap Assist and owns validation and the two-window commit.
mod memory;
mod menu;
use super::{
    Jwm,
    layout::{SnapPair, SnapPairLayout},
    layout_feedback::outer_rect,
    types::WMArgEnum,
};
use crate::{
    backend::{
        api::{Backend, PairDivider},
        common_define::{EventMaskBits, Mods, WindowId},
        compositor_common::pair_divider,
    },
    core::models::ClientKey,
};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Debug, Clone, Copy)]
struct Drag {
    members: [WindowId; 2],
    layout: SnapPairLayout,
    start_x: i32,
    proposal: SnapPairLayout,
    moved: bool,
}

#[derive(Debug, Default)]
pub(crate) struct PairInput {
    memory: memory::SplitMemory,
    menu: Option<menu::Menu>,
    drag: Option<Drag>,
    retired: bool,
    last_click: Option<([WindowId; 2], Instant)>,
    restore_focus: Option<ClientKey>,
    published: Option<PairDivider>,
}

impl PairInput {
    pub(crate) fn menu_open(&self) -> bool {
        self.menu.is_some()
    }

    pub(crate) fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    pub(crate) fn covers(&self, point: (f64, f64)) -> bool {
        self.published
            .as_ref()
            .and_then(pair_divider::geometry)
            .is_some_and(|g| contains(g.hit, point))
    }
}

fn contains(rect: [f32; 4], point: (f64, f64)) -> bool {
    let [x, y, w, h] = rect;
    let (px, py) = (point.0 as f32, point.1 as f32);
    px >= x && px < x + w && py >= y && py < y + h
}

impl Jwm {
    pub(super) fn snap_pair_summary(&self, backend: &dyn Backend) -> serde_json::Value {
        let pair = self.snap_pair_current(backend);
        let layout = pair.map(SnapPair::layout);
        let drag = self
            .features
            .pair_input
            .drag
            .filter(|d| Some(d.layout) == layout);
        serde_json::json!({
            "active":pair.is_some(),
            "memory":self.split_memory_summary(backend),
            "menu":self.features.pair_input.menu_open(),
            "previous_split_x":self.snap_pair_previous_split(backend),
            "switcher_member":self.selected_pair_member(backend),
            "dragging":drag.is_some(),
            "minimized":pair.is_some_and(SnapPair::minimized),
            "split_x":layout.map(SnapPairLayout::split_x),
            "left_width":layout.map(|p|p.split_x()-p.work.x),
            "proposed_x":drag.map(|d|d.proposal.split_x()),
        })
    }

    fn visible_pair(&self, backend: &dyn Backend) -> Option<SnapPair> {
        if self.other_grab_holding_mode().is_some()
            || self.drag_ctl.is_some()
            || self.wallpaper_drag.is_some()
            || self.tab_drag.is_some()
            || self.shortcut_passthrough_owner.is_some()
            || !backend.has_snap_preview_renderer()
        {
            return None;
        }
        let pair = self.snap_pair_current(backend)?;
        (!pair.minimized() && pair.members().contains(&self.get_selected_client_key()?))
            .then_some(pair)
    }

    /// Only an on-screen handle owns pointer input. Hide both the visual and
    /// its native hit region during modal panels, locks and unrelated drags.
    pub(super) fn sync_pair_divider(&mut self, backend: &mut dyn Backend) {
        if self.features.snap_pair.is_none()
            && self.features.pair_input.published.is_none()
            && !self.features.pair_input.dragging()
            && !self.features.pair_input.menu_open()
        {
            return;
        }
        self.reconcile_snap_pair(backend);
        let pair = self.visible_pair(backend);
        if let Some(menu) = &self.features.pair_input.menu
            && !pair.is_some_and(|p| menu.owns(p))
        {
            self.close_pair_menu(backend);
        }
        if let Some(drag) = self.features.pair_input.drag
            && !pair.is_some_and(|p| p.layout() == drag.layout && p.windows() == drag.members)
        {
            self.cancel_pair_drag(backend);
        }
        let next = pair.and_then(|p| {
            let drag = self.features.pair_input.drag;
            let layout = p.layout();
            let mut state = PairDivider {
                work_area: outer_rect(layout.work),
                split_x: layout.split_x() as f32,
                proposed_x: drag.map(|d| d.proposal.split_x() as f32),
                hovered: false,
                dragging: drag.is_some(),
            };
            state.hovered = contains(pair_divider::geometry(&state)?.hit, self.last_mouse_root);
            Some(state)
        });
        if next != self.features.pair_input.published {
            self.features.pair_input.published = next;
            backend.compositor_set_pair_divider(next);
            let hit = next
                .filter(|d| !d.dragging)
                .and_then(|d| pair_divider::geometry(&d).map(|g| g.hit));
            backend.set_pair_input_region(hit);
            backend.request_render();
        }
    }

    pub(super) fn begin_pair_drag(
        &mut self,
        backend: &mut dyn Backend,
        button: u8,
        mask: u16,
    ) -> bool {
        if self.features.pair_input.dragging() {
            return true;
        }
        if !matches!(button, 1 | 3) {
            return false;
        }
        self.features.pair_input.retired = false;
        let Some(state) = self.features.pair_input.published else {
            return false;
        };
        let mods = backend.key_ops().clean_mods(mask);
        if !(mods.is_empty() || mods == Mods::ALT)
            || !pair_divider::geometry(&state)
                .is_some_and(|g| contains(g.hit, self.last_mouse_root))
        {
            return false;
        }
        let Some(pair) = self.visible_pair(backend) else {
            return false;
        };
        if button == 3 {
            if let Err(error) = self.open_pair_menu(backend, pair) {
                log::warn!("Cannot open split controls: {error}");
            }
            return true;
        }
        let events = EventMaskBits::BUTTON_PRESS
            | EventMaskBits::BUTTON_RELEASE
            | EventMaskBits::POINTER_MOTION;
        if !matches!(
            backend.input_ops().grab_pointer(events.bits(), None),
            Ok(true)
        ) {
            return true;
        }
        let layout = pair.layout();
        self.features.pair_input.drag = Some(Drag {
            members: pair.windows(),
            layout,
            proposal: layout,
            start_x: self.last_mouse_root.0.floor() as i32,
            moved: false,
        });
        if let Err(e) = self.grabkeys(backend) {
            log::warn!("Cannot register divider cancellation: {e}");
            self.cancel_pair_drag(backend);
        }
        true
    }

    pub(super) fn move_pair_drag(&mut self, backend: &dyn Backend) {
        let Some(mut drag) = self.features.pair_input.drag else {
            return;
        };
        let dx = (self.last_mouse_root.0.floor() as i32).saturating_sub(drag.start_x);
        if !drag.moved && dx.unsigned_abs() < 3 {
            return;
        }
        let target = drag.layout.split_x().saturating_add(dx);
        if let Some(plan) = self.preview_snap_pair(backend, target) {
            drag.proposal = plan;
            drag.moved = true;
            self.features.pair_input.drag = Some(drag);
        }
    }

    fn finish_pair_grab(&mut self, backend: &mut dyn Backend) {
        self.features.pair_input.drag = None;
        // The compositor border can expose a third client while the native
        // input window moves. Its crossing must not steal the pair's focus.
        self.guard_explicit_focus();
        // Restore the small native input region at the final boundary
        // before letting the pointer leave the temporary root grab.
        self.sync_pair_divider(backend);
        let _ = backend.input_ops().ungrab_pointer();
        if let Err(e) = self.grabkeys(backend) {
            log::warn!("Cannot restore shortcuts after divider drag: {e}");
        }
    }

    pub(super) fn cancel_pair_drag(&mut self, backend: &mut dyn Backend) {
        if self.features.pair_input.dragging() {
            self.features.pair_input.retired = true;
            self.features.pair_input.last_click = None;
            self.finish_pair_grab(backend);
        }
    }

    pub(super) fn release_pair_drag(
        &mut self,
        backend: &mut dyn Backend,
        button: u8,
        _time: u32,
    ) -> bool {
        if button == 1 && std::mem::take(&mut self.features.pair_input.retired) {
            return true;
        }
        if !self.features.pair_input.dragging() {
            return false;
        }
        if button != 1 {
            return true;
        }
        self.move_pair_drag(backend);
        let Some(drag) = self.features.pair_input.drag else {
            return false;
        };
        let previous = self.features.pair_input.last_click.take();
        let same_pair = self
            .visible_pair(backend)
            .is_some_and(|p| p.layout() == drag.layout && p.windows() == drag.members);
        let result = if !same_pair {
            Ok(false)
        } else if drag.moved {
            self.commit_snap_pair(backend, &drag.proposal)
        } else if self.features.pair_input.covers(self.last_mouse_root) {
            if previous.is_some_and(|(members, t)| {
                members == drag.members && t.elapsed() <= Duration::from_millis(400)
            }) {
                self.swap_snap_pair(backend)
            } else {
                self.features.pair_input.last_click = Some((drag.members, Instant::now()));
                Ok(true)
            }
        } else {
            Ok(true)
        };
        self.finish_pair_grab(backend);
        if let Err(e) = result {
            log::warn!("Could not update the window pair: {e}");
        }
        true
    }

    fn command_pair(&self, backend: &dyn Backend) -> Result<SnapPair> {
        if self.features.pair_input.dragging()
            || self.drag_ctl.is_some()
            || self.grab_holding_mode_on_screen().is_some()
        {
            return Err("finish the active gesture or panel first".into());
        }
        self.snap_pair_current(backend)
            .ok_or_else(|| "no current window pair".into())
    }

    fn pair_result(&mut self, backend: &mut dyn Backend, ok: bool) -> Result<()> {
        if ok {
            self.guard_explicit_focus();
        }
        self.sync_pair_divider(backend);
        if ok {
            Ok(())
        } else {
            Err("the current pair cannot use this placement".into())
        }
    }

    pub(crate) fn snap_pair_ratio(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<()> {
        let WMArgEnum::Int(value @ 25..=75) = arg else {
            return Err("expected a percentage from 25 to 75".into());
        };
        let plan = self.command_pair(backend)?.layout();
        let x = plan.work.x + (i64::from(plan.work.w) * i64::from(*value) / 100) as i32;
        let ok = self.commit_snap_pair(backend, &plan.with_split(x))?;
        self.pair_result(backend, ok)
    }
    pub(crate) fn snap_pair_swap(
        &mut self,
        backend: &mut dyn Backend,
        _: &WMArgEnum,
    ) -> Result<()> {
        self.command_pair(backend)?;
        let ok = self.swap_snap_pair(backend)?;
        self.pair_result(backend, ok)
    }
    pub(crate) fn snap_pair_minimize(
        &mut self,
        backend: &mut dyn Backend,
        _: &WMArgEnum,
    ) -> Result<()> {
        let pair = self.command_pair(backend)?;
        if !pair.minimized() {
            self.features.pair_input.restore_focus = self
                .get_selected_client_key()
                .filter(|k| pair.members().contains(k));
        }
        let ok = self.minimize_snap_pair(backend, true)?;
        self.pair_result(backend, ok)
    }
    pub(crate) fn snap_pair_restore(
        &mut self,
        backend: &mut dyn Backend,
        _: &WMArgEnum,
    ) -> Result<()> {
        let pair = self.command_pair(backend)?;
        let ok = self.minimize_snap_pair(backend, false)?;
        if ok && pair.minimized() {
            let selected = self
                .features
                .pair_input
                .restore_focus
                .take()
                .filter(|k| pair.members().contains(k))
                .unwrap_or(pair.members()[0]);
            self.focus(backend, Some(selected))?;
            self.restack(backend, Some(pair.layout().monitor))?;
        }
        self.pair_result(backend, ok)
    }
    pub(crate) fn snap_pair_detach(
        &mut self,
        backend: &mut dyn Backend,
        _: &WMArgEnum,
    ) -> Result<()> {
        self.close_pair_menu(backend);
        self.cancel_pair_drag(backend);
        self.features.snap_pair = None;
        self.features.pair_input.restore_focus = None;
        self.features.pair_input.last_click = None;
        self.sync_pair_divider(backend);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::api::CompositorRect;

    #[test]
    fn snap_pair_only_the_visible_handle_is_interactive() {
        let mut input = PairInput::default();
        assert!(!input.covers((-500., 330.)));
        let divider = PairDivider {
            work_area: CompositorRect::new(-1000., 30., 1000., 600.),
            split_x: -500.,
            proposed_x: None,
            hovered: false,
            dragging: false,
        };
        input.published = Some(divider);
        let [x, y, w, h] = pair_divider::geometry(&divider).unwrap().hit;
        assert!(input.covers((-500., 330.)));
        assert!(input.covers((x as f64, y as f64)));
        assert!(!input.covers(((x + w) as f64, 330.)));
        assert!(!input.covers((-500., (y + h) as f64)));
        assert!(!input.covers((f64::NAN, 330.)));
    }
}
