//! A modal continuation of the shared split handle. Keep the initiating
//! identities until dismissal and only commit on a matching physical release.
use super::{Backend, Jwm, Mods, Result, SnapPair, WMArgEnum, contains};
use crate::backend::{
    api::{PairAction, PairPalette},
    common_define::keys,
    compositor_common::pair_palette,
};
use PairAction::{Detach, Minimize, Ratio, Recall, Save, Swap, Undo};

#[derive(Debug)]
pub(super) struct Menu {
    pair: SnapPair,
    model: PairPalette,
    decision: Option<Decision>,
    previous: Option<i32>,
    navigated: bool,
}

#[derive(Clone, Copy, Debug)]
enum Decision {
    Key(u8, Option<PairAction>),
    Pointer(u8, Option<PairAction>),
}

impl Menu {
    pub(super) fn owns(&self, pair: SnapPair) -> bool {
        self.pair.members() == pair.members()
            && self.pair.windows() == pair.windows()
            && self.pair.layout() == pair.layout()
            && !pair.minimized()
    }

    fn step(&mut self, direction: isize) {
        let Some(g) = pair_palette::geometry(&self.model) else {
            return;
        };
        if let Some(current) = g
            .actions
            .iter()
            .position(|(a, _)| *a == self.model.selected)
        {
            self.navigated = true;
            let next = (current as isize + direction).rem_euclid(g.actions.len() as isize);
            self.model.selected = g.actions[next as usize].0;
        }
    }

    fn selection(&mut self, key: u32, reverse: bool) -> Option<Option<PairAction>> {
        use crate::backend::api::ExposeNavDirection::{Down, Left, Right, Up};
        Some(match key {
            keys::KEY_Escape => None,
            keys::KEY_Return | keys::KEY_KP_Enter | keys::KEY_space => Some(self.model.selected),
            keys::KEY_1..=keys::KEY_3 => Some(Ratio((key - keys::KEY_1) as u8)),
            keys::KEY_s => Some(Swap),
            keys::KEY_m => Some(Minimize),
            keys::KEY_d => Some(Detach),
            keys::KEY_k if self.model.can_save => Some(Save),
            keys::KEY_r if self.model.can_recall => Some(Recall),
            keys::KEY_u if self.model.can_undo => Some(Undo),
            _ => {
                match key {
                    keys::KEY_Tab | keys::KEY_ISO_Left_Tab => {
                        self.step(if reverse || key == keys::KEY_ISO_Left_Tab {
                            -1
                        } else {
                            1
                        })
                    }
                    keys::KEY_Left | keys::KEY_Right | keys::KEY_Up | keys::KEY_Down => {
                        let dir = match key {
                            keys::KEY_Left => Left,
                            keys::KEY_Right => Right,
                            keys::KEY_Up => Up,
                            _ => Down,
                        };
                        if let Some(next) = pair_palette::geometry(&self.model)
                            .and_then(|g| g.neighbor(self.model.selected, dir))
                        {
                            self.model.selected = next;
                        }
                    }
                    keys::KEY_Home => self.model.selected = Ratio(0),
                    keys::KEY_End => {
                        if let Some((action, _)) =
                            pair_palette::geometry(&self.model)?.actions.last()
                        {
                            self.model.selected = *action;
                        }
                    }
                    _ => return None,
                }
                self.navigated = true;
                return None;
            }
        })
    }

    fn paint(&self, backend: &mut dyn Backend) {
        let mut model = self.model.clone();
        let action = model
            .pressed
            .or(model.hovered)
            .or_else(|| self.navigated.then_some(model.selected));
        let layout = self.pair.layout();
        model.divider.proposed_x = match action {
            Some(Ratio(i @ 0..=2)) => Some(preset_x(layout.work.x, layout.work.w, i) as f32),
            Some(Undo) => self.previous.map(|x| x as f32),
            _ => None,
        };
        backend.compositor_set_pair_palette(Some(model));
        backend.request_render();
    }
}

fn preset_x(x: i32, width: i32, index: u8) -> i32 {
    x + [width / 3, width / 2, (i64::from(width) * 2 / 3) as i32][index as usize]
}

fn nearest_preset(pair: SnapPair) -> PairAction {
    let plan = pair.layout();
    let left = i64::from(plan.split_x()) - i64::from(plan.work.x);
    let width = i64::from(plan.work.w);
    let (i, _) = [width / 3, width / 2, width * 2 / 3]
        .into_iter()
        .enumerate()
        .min_by_key(|(_, x)| (left - *x).abs())
        .unwrap();
    Ratio(i as u8)
}

impl Jwm {
    pub(crate) fn selected_pair_member(&self, backend: &dyn Backend) -> bool {
        if self.features.snap_assist.is_some() || !self.features.system_ui.is_window_switcher() {
            return false;
        }
        let Some((window, key)) = self.features.system_ui.selected_switcher_target() else {
            return false;
        };
        self.snap_pair_current(backend).is_some_and(|pair| {
            pair.minimized()
                && pair.members().contains(&key)
                && self.live_switcher_client(window, key).is_some()
        })
    }

    pub(crate) fn snap_pair_recall(
        &mut self,
        backend: &mut dyn Backend,
        _: &WMArgEnum,
    ) -> Result<()> {
        self.command_pair(backend)?;
        let changed = self.recall_snap_pair(backend)?;
        self.pair_result(backend, changed)
    }

    pub(crate) fn snap_pair_menu(
        &mut self,
        backend: &mut dyn Backend,
        _: &WMArgEnum,
    ) -> Result<()> {
        if self.close_pair_menu(backend) {
            return Ok(());
        }
        let pair = self
            .visible_pair(backend)
            .ok_or("focus a visible window pair first")?;
        self.open_pair_menu(backend, pair)
    }

    pub(super) fn open_pair_menu(
        &mut self,
        backend: &mut dyn Backend,
        pair: SnapPair,
    ) -> Result<()> {
        self.sync_pair_divider(backend);
        let Some(mut divider) = self.features.pair_input.published else {
            return Ok(());
        };
        divider.hovered = false;
        let [left_title, right_title] = pair.members().map(|key| {
            let c = &self.state.clients[key];
            let title = if c.name.trim().is_empty() {
                &c.class
            } else {
                &c.name
            };
            title
                .chars()
                .filter(|c| !c.is_control())
                .take(160)
                .collect()
        });
        let (memory, can_recall) = self.split_memory_preview(backend);
        let model = PairPalette {
            memory,
            can_recall,
            can_save: self.capture_saved_snap_pair(backend).is_ok(),
            divider,
            left_title,
            right_title,
            selected: nearest_preset(pair),
            hovered: None,
            pressed: None,
            can_undo: self.snap_pair_previous_split(backend).is_some(),
        };
        if pair_palette::geometry(&model).is_none()
            || !self.prepare_system_ui_deferrable(backend, "Split controls")?
        {
            return Ok(());
        }
        self.features.pair_input.last_click = None;
        let menu = Menu {
            pair,
            model,
            decision: None,
            previous: self.snap_pair_previous_split(backend),
            navigated: false,
        };
        menu.paint(backend);
        self.features.pair_input.menu = Some(menu);
        Ok(())
    }

    pub(crate) fn close_pair_menu(&mut self, backend: &mut dyn Backend) -> bool {
        if self.features.pair_input.menu.take().is_none() {
            return false;
        }
        backend.compositor_set_pair_palette(None);
        self.guard_explicit_focus();
        let _ = backend.key_ops().ungrab_keyboard();
        let _ = backend.input_ops().ungrab_pointer();
        backend.request_render();
        true
    }

    fn finish_pair_menu(&mut self, backend: &mut dyn Backend, action: Option<PairAction>) {
        let current = self.visible_pair(backend);
        let valid = self
            .features
            .pair_input
            .menu
            .as_ref()
            .is_some_and(|menu| current.is_some_and(|p| menu.owns(p)));
        self.close_pair_menu(backend);
        let (true, Some(action), Some(pair)) = (valid, action, current) else {
            return;
        };
        let none = WMArgEnum::Int(0);
        let result = match action {
            Ratio(index @ 0..=2) => {
                let plan = pair.layout();
                let split = preset_x(plan.work.x, plan.work.w, index);
                self.commit_snap_pair(backend, &plan.with_split(split))
                    .and_then(|ok| self.pair_result(backend, ok))
            }
            Ratio(_) => return,
            Swap => self.snap_pair_swap(backend, &none),
            Minimize => self.snap_pair_minimize(backend, &none),
            Detach => self.snap_pair_detach(backend, &none),
            Undo => self.snap_pair_recall(backend, &none),
            Save | Recall => {
                // Both actions report their own actionable result.
                let _ = if action == Save {
                    self.snap_pair_save(backend, &none)
                } else {
                    self.snap_pair_load(backend, &none)
                };
                return;
            }
        };
        if let Err(error) = result {
            log::warn!("Cannot update the split: {error}");
            backend.compositor_push_toast(crate::backend::api::ToastNotification {
                title: "Cannot adjust the split".into(),
                body: "Check the two windows and their minimum sizes.".into(),
                timeout_ms: 2400,
                ..Default::default()
            });
        }
    }

    pub(crate) fn pair_menu_key(
        &mut self,
        backend: &mut dyn Backend,
        code: u8,
        mask: u16,
        repeat: bool,
    ) {
        let Some(menu) = &mut self.features.pair_input.menu else {
            return;
        };
        let Ok(key) = backend.key_ops_mut().keysym_from_keycode(code) else {
            return;
        };
        if menu.decision.is_some() {
            if key == keys::KEY_Escape && !repeat {
                menu.decision = Some(Decision::Key(code, None));
                menu.model.pressed = None;
                menu.paint(backend);
            }
            return;
        }
        let mods = backend.key_ops().clean_mods(mask);
        if key != keys::KEY_Escape && mods.intersects(Mods::ALT | Mods::CONTROL | Mods::SUPER) {
            return;
        }
        menu.model.hovered = None;
        if let Some(action) = menu.selection(key, mods.contains(Mods::SHIFT)) {
            if repeat {
                return;
            }
            menu.model.pressed = action;
            menu.model.hovered = action;
            menu.decision = Some(Decision::Key(code, action));
        }
        menu.paint(backend);
    }

    pub(crate) fn pair_menu_key_up(&mut self, backend: &mut dyn Backend, code: u8) {
        if let Some(Decision::Key(start, action)) = self
            .features
            .pair_input
            .menu
            .as_ref()
            .and_then(|m| m.decision)
            && code == start
            && !backend.key_ops().modal_key_still_down(code)
        {
            self.finish_pair_menu(backend, action);
        }
    }

    pub(crate) fn pair_menu_motion(&mut self, backend: &mut dyn Backend) {
        let Some(menu) = &mut self.features.pair_input.menu else {
            return;
        };
        if matches!(menu.decision, Some(Decision::Key(..))) {
            return;
        }
        let (x, y) = self.last_mouse_root;
        let hovered = pair_palette::geometry(&menu.model).and_then(|g| g.hit(x as f32, y as f32));
        if hovered != menu.model.hovered {
            menu.model.hovered = hovered;
            menu.paint(backend);
        }
    }

    pub(crate) fn pair_menu_button(&mut self, backend: &mut dyn Backend, button: u8, down: bool) {
        let Some(menu) = &mut self.features.pair_input.menu else {
            return;
        };
        let Some(g) = pair_palette::geometry(&menu.model) else {
            self.close_pair_menu(backend);
            return;
        };
        let (x, y) = self.last_mouse_root;
        let target = g.hit(x as f32, y as f32);
        if down {
            if menu.decision.is_some() {
                return;
            }
            if matches!(button, 4 | 5) {
                menu.model.hovered = None;
                menu.step(if button == 4 { -1 } else { 1 });
            } else if button == 3 || !contains(g.panel, (x, y)) {
                menu.decision = Some(Decision::Pointer(button, None));
            } else if button == 1 && target.is_some() {
                menu.model.hovered = target;
                menu.model.pressed = target;
                menu.decision = Some(Decision::Pointer(button, target));
            }
            menu.paint(backend);
        } else if let Some(Decision::Pointer(held, origin)) = menu.decision
            && held == button
        {
            if origin.is_none() || origin == target {
                self.finish_pair_menu(backend, origin);
            } else {
                menu.decision = None;
                menu.model.pressed = None;
                menu.model.hovered = target;
                menu.paint(backend);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        backend::common_define::WindowId,
        core::models::WMClient,
        jwm::monitor::test_support::{DisplaySpyBackend, output},
    };

    fn setup() -> (Jwm, DisplaySpyBackend) {
        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 741, 650)]);
        let mut wm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = wm.state.monitor_order[0];
        let work = wm.maximize_work_area(monitor).unwrap();
        let split = work.w / 2;
        let [first, second] = [0, 1].map(|i| {
            let mut client = WMClient::new(WindowId::from_raw(100 + i));
            client.mon = Some(monitor);
            client.state.tags = wm.state.monitors[monitor].get_active_tags();
            client.state.is_floating = true;
            client.size_hints.hints_valid = true;
            let g = &mut client.geometry;
            g.x = work.x + if i == 0 { 0 } else { split };
            g.y = work.y;
            g.w = if i == 0 { split } else { work.w - split };
            g.h = work.h;
            let key = wm.insert_client(client);
            wm.attach_to_monitor(key, monitor);
            key
        });
        wm.state.monitors[monitor].set_selected_client_for_current_tag(Some(second));
        assert!(wm.remember_snap_pair(&backend, first, second));
        wm.snap_pair_menu(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(wm.features.pair_input.menu_open());
        (wm, backend)
    }

    #[test]
    fn memory_actions_follow_enabled_navigation_and_recheck_before_commit() {
        let (mut wm, mut backend) = setup();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("split-layout.json");
        wm.features.pair_input.memory = super::super::memory::SplitMemory::new(path.clone());
        let menu = wm.features.pair_input.menu.as_mut().unwrap();
        assert_eq!(menu.selection(keys::KEY_r, false), None);
        wm.close_pair_menu(&mut backend);
        let pair = wm.snap_pair_current(&backend).unwrap();
        let [left, right] = pair.members();
        wm.state.clients[left].class = "Text".into();
        wm.state.clients[right].class = "Docs".into();
        let arg = &WMArgEnum::Int(0);
        wm.snap_pair_menu(&mut backend, arg).unwrap();
        let menu = wm.features.pair_input.menu.as_mut().unwrap();
        menu.selection(keys::KEY_End, false);
        assert_eq!(menu.model.selected, Save);
        assert_eq!(menu.selection(keys::KEY_k, false), Some(Some(Save)));
        assert!(!path.exists());
        wm.finish_pair_menu(&mut backend, Some(Save));
        assert!(path.exists());
        use crate::jwm::features::launcher::SplitLayoutAction;
        let mut detail = crate::backend::api::PickerDetail::default();
        wm.describe_split_action(&backend, SplitLayoutAction::Restore, &mut detail);
        assert_eq!(detail.caption, "Enter to restore");
        assert!(detail.body.contains("50%   Text") && detail.body.contains("50%   Docs"));
        wm.describe_split_action(&backend, SplitLayoutAction::Save, &mut detail);
        assert_eq!(detail.caption, "Enter to update");
        wm.snap_pair_ratio(&mut backend, &WMArgEnum::Int(40))
            .unwrap();
        wm.snap_pair_menu(&mut backend, arg).unwrap();
        let menu = wm.features.pair_input.menu.as_mut().unwrap();
        menu.selection(keys::KEY_End, false);
        assert_eq!(menu.model.selected, Recall);
        assert_eq!(menu.selection(keys::KEY_r, false), Some(Some(Recall)));
        assert!(wm.snap_pair_forget(&mut backend, arg).is_err());
        let changed = wm.snap_pair_current(&backend).unwrap().layout();
        wm.state.clients[right].class = "Other".into();
        wm.describe_split_action(&backend, SplitLayoutAction::Restore, &mut detail);
        assert_eq!(detail.caption, "Unavailable");
        assert!(detail.body.contains("floating windows"));
        wm.finish_pair_menu(&mut backend, Some(Recall));
        assert_eq!(wm.snap_pair_current(&backend).unwrap().layout(), changed);
        wm.state.clients[right].class = "Docs".into();
        wm.snap_pair_detach(&mut backend, arg).unwrap();
        wm.snap_pair_load(&mut backend, arg).unwrap();
        let restored = wm.snap_pair_current(&backend).unwrap();
        assert_eq!(restored.layout().split_x(), pair.layout().split_x());
        assert_eq!(restored.members(), [left, right]);
        wm.snap_pair_forget(&mut backend, arg).unwrap();
        assert!(!path.exists());
        assert_eq!(
            wm.snap_pair_current(&backend).unwrap().layout(),
            restored.layout()
        );
    }

    #[test]
    fn opening_controls_preserves_the_split_and_skip_cannot_record_history() {
        let (mut wm, mut backend) = setup();
        let initial = wm.snap_pair_current(&backend).unwrap().layout();
        let menu = wm.features.pair_input.menu.as_mut().unwrap();
        assert_eq!(menu.selection(keys::KEY_u, false), None);
        menu.selection(keys::KEY_Left, false);
        assert_eq!(menu.model.selected, Ratio(0));
        menu.selection(keys::KEY_Tab, true);
        assert_eq!(menu.model.selected, Detach);
        menu.selection(keys::KEY_Tab, false);
        assert_eq!(menu.model.selected, Ratio(0));
        assert!(wm.close_pair_menu(&mut backend));
        assert!(!wm.close_pair_menu(&mut backend));
        assert_eq!(wm.snap_pair_current(&backend).unwrap().layout(), initial);
        assert_eq!(wm.snap_pair_previous_split(&backend), None);
    }

    #[test]
    fn a_different_buttons_release_never_commits_an_armed_choice() {
        let (mut wm, mut backend) = setup();
        let initial = wm.snap_pair_current(&backend).unwrap().layout();
        let menu = wm.features.pair_input.menu.as_ref().unwrap();
        let geometry = pair_palette::geometry(&menu.model).unwrap();
        let point = |idx: usize| {
            let [x, y, w, h] = geometry.actions[idx].1;
            ((x + w / 2.) as f64, (y + h / 2.) as f64)
        };
        wm.last_mouse_root = point(0);
        wm.pair_menu_button(&mut backend, 1, true);
        wm.last_mouse_root = point(2);
        wm.pair_menu_button(&mut backend, 1, false);
        assert_eq!(wm.snap_pair_current(&backend).unwrap().layout(), initial);
        assert!(wm.features.pair_input.menu_open());
        wm.pair_menu_button(&mut backend, 1, true);
        wm.pair_menu_button(&mut backend, 1, false);
        assert!(!wm.features.pair_input.menu_open());
        assert_eq!(
            wm.snap_pair_previous_split(&backend),
            Some(initial.split_x())
        );
        wm.snap_pair_recall(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        assert_eq!(
            wm.snap_pair_current(&backend).unwrap().layout().split_x(),
            initial.split_x()
        );
    }

    #[test]
    fn a_lost_member_cannot_leave_an_action_bound_to_a_replacement() {
        let (mut wm, mut backend) = setup();
        let [left, right] = wm.snap_pair_current(&backend).unwrap().members();
        let old = wm.state.clients[right].geometry.clone();
        wm.state.clients[left].state.is_hidden = true;
        wm.sync_pair_divider(&mut backend);
        assert!(!wm.features.pair_input.menu_open());
        assert!(wm.features.snap_pair.is_none());
        assert_eq!(wm.state.clients[right].geometry, old);
    }
}
