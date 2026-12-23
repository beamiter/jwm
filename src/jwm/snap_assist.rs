//! An optional continuation of a completed pointer drop. The first window
//! already owns its slot. Only confirmation can move either window again.
use super::{
    Jwm,
    features::system_ui::{RowData, SystemUiState},
    layout::{SnapPairLayout, SnapPairRatio},
    layout_feedback::outer_rect,
};
use crate::{
    backend::{
        api::{Backend, SnapAssist, SystemUiButton, SystemUiButtonState, SystemUiHitTarget},
        common_define::{Mods, keys},
    },
    config::CONFIG,
    core::models::ClientKey,
};

const RATIOS: [SnapPairRatio; 3] = [
    SnapPairRatio::LeftThird,
    SnapPairRatio::Equal,
    SnapPairRatio::RightThird,
];

fn index(ratio: SnapPairRatio) -> u8 {
    match ratio {
        SnapPairRatio::LeftThird => 0,
        SnapPairRatio::Equal => 1,
        SnapPairRatio::RightThird => 2,
    }
}

fn presentation(plan: SnapPairLayout) -> SnapAssist {
    SnapAssist {
        work_area: outer_rect(plan.work),
        anchor: outer_rect(plan.anchor_rect),
        companion: outer_rect(plan.partner_rect),
        ratio: index(plan.left_share),
    }
}

impl Jwm {
    /// An open picker can lose clients, but cannot accept a new window
    /// merely because its platform ID was reused. Preserve selection by the
    /// managed instance and never replace a target under a held decision.
    pub(super) fn reconcile_snap_assist(&mut self, backend: &mut dyn Backend) -> bool {
        let Some(plan) = self.features.snap_assist else {
            return false;
        };
        let Some((_, rows, _)) = self.features.system_ui.switcher_card_rows() else {
            self.features.snap_assist = None;
            return false;
        };
        if !CONFIG.load().behavior().snap_assist || self.state.sel_mon != Some(plan.monitor) {
            self.close_system_ui(backend);
            return true;
        }
        let valid = |row: &super::features::system_ui::ListRow| {
            matches!(row.data, RowData::WindowSwitcher {window,client_key}
                if self.live_switcher_client(window,client_key).is_some())
        };
        if rows.iter().all(valid) && !rows.is_empty() {
            return false;
        }
        if self.features.system_ui.switcher_decision().is_some() {
            // Confirmation rechecks both identities. Stale slots have
            // neither a title nor a renderable client during the hold.
            return false;
        }
        let flags: Vec<_> = rows.iter().map(valid).collect();
        if !flags.iter().any(|&ok| ok) {
            self.close_system_ui(backend);
            return true;
        }
        if let SystemUiState::ListPanel {
            rows,
            row_icons,
            selected,
            list_scroll,
            ..
        } = &mut self.features.system_ui
        {
            let next = flags.iter().take(*selected).filter(|&&ok| ok).count();
            let mut keep = flags.into_iter();
            rows.retain(|_| keep.next().unwrap_or(false));
            *selected = next.min(rows.len() - 1);
            *list_scroll = None;
            // refresh_switcher_metadata will rebuild icons for the new slice.
            row_icons.clear();
        }
        false
    }

    pub(super) fn offer_snap_assist(&mut self, backend: &mut dyn Backend, anchor: ClientKey) {
        if !CONFIG.load().behavior().snap_assist
            || !backend.has_system_ui_renderer()
            || self.features.system_ui.is_active()
            || self.grab_holding_mode_on_screen().is_some()
            || self.features.deferred_grab.is_some()
        {
            return;
        }
        let Some(plan) = self.snap_assist_plan(backend, anchor) else {
            return;
        };
        if self.state.sel_mon != Some(plan.monitor)
            || self.is_popup_like(backend, anchor)
            || backend
                .property_ops()
                .transient_for(plan.anchor_window)
                .is_some()
        {
            return;
        }
        let candidates: Vec<_> = self
            .window_switcher_snapshot()
            .into_iter()
            .filter(|entry| {
                self.snap_assist_candidate(&plan, entry.client_key)
                    && !self.is_popup_like(backend, entry.client_key)
                    && backend
                        .property_ops()
                        .transient_for(self.state.clients[entry.client_key].win)
                        .is_none()
            })
            .collect();
        if candidates.is_empty() {
            return;
        }
        // A busy pointer, a lock or an unavailable renderer must never turn
        // the successful drop into a deferred or invisible modal.
        match self.prepare_system_ui_deferrable(backend, "Snap Assist") {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                log::debug!("Cannot show Snap Assist after the drop: {error}");
                return;
            }
        }
        self.features.window_switcher_mods = Mods::empty();
        self.features.snap_assist = Some(plan);
        self.features.snap_pair = None;
        self.install_window_cards(backend, &candidates, false, 0);
    }

    pub(super) fn snap_assist_overlay(&self) -> Option<SnapAssist> {
        self.features.snap_assist.map(presentation)
    }

    pub(super) fn snap_assist_summary(&self) -> serde_json::Value {
        let plan = self.features.snap_assist;
        let candidates = plan
            .and_then(|_| self.features.system_ui.switcher_card_rows())
            .map_or(0, |(_, rows, _)| rows.len());
        serde_json::json!({
            "active": plan.is_some(),
            "ratio":plan.map(|p|index(p.left_share)),
            "candidates":candidates,
        })
    }

    pub(super) fn choose_snap_ratio(&mut self, backend: &mut dyn Backend, choice: u8) {
        let (Some(proposal), Some(&ratio)) =
            (self.features.snap_assist, RATIOS.get(choice as usize))
        else {
            return;
        };
        if ratio != proposal.left_share {
            self.features.snap_assist = Some(proposal.with_ratio(ratio));
            self.sync_system_ui(backend);
        }
    }

    pub(super) fn snap_assist_key(&mut self, backend: &mut dyn Backend, key: u32) -> bool {
        let Some(plan) = self.features.snap_assist else {
            return false;
        };
        if self.features.system_ui_button_down.is_some() {
            return true;
        }
        let current = index(plan.left_share);
        let choice = match key {
            keys::KEY_bracketleft => current.saturating_sub(1),
            keys::KEY_bracketright => (current + 1).min(2),
            // This is a placement choice. No input here closes a client.
            keys::KEY_BackSpace | keys::KEY_Delete => return true,
            _ => return false,
        };
        self.choose_snap_ratio(backend, choice);
        true
    }

    pub(super) fn snap_assist_press(&mut self, backend: &mut dyn Backend, button: u8) -> bool {
        if self.features.snap_assist.is_none() {
            return false;
        }
        if self.features.system_ui_button_down.is_some() || button == 2 {
            return true;
        }
        if button != 1 || self.features.system_ui.switcher_decision().is_some() {
            return false;
        }
        let (x, y) = self.last_mouse_root;
        if let SystemUiHitTarget::SnapRatio(i) = backend.compositor_system_ui_hit_test(x, y) {
            let target = Some(SystemUiButton::SnapRatio(i));
            self.features.system_ui_button_down = target;
            backend.compositor_set_system_ui_buttons(SystemUiButtonState {
                hovered: target,
                pressed: target,
            });
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratio_indices_are_left_to_right_independent_of_anchor_side() {
        for (i, ratio) in RATIOS.into_iter().enumerate() {
            assert_eq!(usize::from(index(ratio)), i);
        }
    }
}

#[cfg(test)]
mod interaction_tests {
    use super::*;
    use crate::{
        backend::common_define::WindowId,
        core::models::WMClient,
        jwm::monitor::test_support::{DisplaySpyBackend, output},
    };

    fn fixture() -> (Jwm, DisplaySpyBackend, [ClientKey; 3]) {
        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1280, 800)]);
        let mut wm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = wm.state.monitor_order[0];
        let work = wm.maximize_work_area(monitor).unwrap();
        let keys = [11u64, 12, 13].map(|id| {
            let mut c = WMClient::new(WindowId::from_raw(id));
            c.name = format!("Candidate {id}");
            c.mon = Some(monitor);
            c.state.is_floating = true;
            c.state.tags = wm.state.monitors[monitor].get_active_tags();
            c.size_hints.hints_valid = true;
            let g = &mut c.geometry;
            g.x = work.x;
            g.y = work.y;
            g.w = if id == 11 { work.w / 2 } else { 360 };
            g.h = if id == 11 { work.h } else { 250 };
            let key = wm.insert_client(c);
            wm.attach_to_monitor(key, monitor);
            key
        });
        wm.state.monitors[monitor].set_selected_client_for_current_tag(Some(keys[0]));
        let plan = wm.snap_assist_plan(&backend, keys[0]).unwrap();
        let candidates: Vec<_> = wm
            .window_switcher_snapshot()
            .into_iter()
            .filter(|e| wm.snap_assist_candidate(&plan, e.client_key))
            .collect();
        wm.features.snap_assist = Some(plan);
        wm.install_window_cards(&mut backend, &candidates, false, 0);
        (wm, backend, keys)
    }

    #[test]
    fn browsing_then_skipping_never_changes_windows_or_closes_a_client() {
        let (mut wm, mut backend, keys) = fixture();
        let initial = keys.map(|k| wm.state.clients[k].geometry.clone());
        assert_eq!(wm.snap_assist_summary()["candidates"], 2);
        assert_eq!(wm.snap_assist_overlay().unwrap().ratio, 1);
        assert!(wm.snap_assist_key(&mut backend, keys::KEY_bracketleft));
        assert_eq!(wm.snap_assist_overlay().unwrap().ratio, 0);
        assert!(wm.snap_assist_key(&mut backend, keys::KEY_Delete));
        assert!(wm.snap_assist_key(&mut backend, keys::KEY_BackSpace));
        assert!(wm.snap_assist_press(&mut backend, 2));
        wm.cancel_window_switcher(&mut backend);
        assert!(wm.snap_assist_overlay().is_none());
        assert!(!wm.features.system_ui.is_active());
        assert!(wm.features.snap_pair.is_none());
        assert_eq!(keys.map(|k| wm.state.clients[k].geometry.clone()), initial);
    }

    #[test]
    fn a_lost_partner_preserves_the_surviving_choice_and_never_substitutes_a_new_one() {
        let (mut wm, mut backend, keys) = fixture();
        let selected = wm.features.system_ui.selected_switcher_target().unwrap();
        let other = if selected.1 == keys[1] {
            keys[2]
        } else {
            keys[1]
        };
        wm.state.clients[other].state.is_hidden = true;
        wm.sync_system_ui(&mut backend);
        assert_eq!(wm.snap_assist_summary()["candidates"], 1);
        assert_eq!(
            wm.features.system_ui.selected_switcher_target(),
            Some(selected)
        );
        wm.state.clients[other].state.is_hidden = false;
        wm.state.clients[selected.1].state.is_hidden = true;
        wm.sync_system_ui(&mut backend);
        assert!(wm.snap_assist_overlay().is_none());
        assert!(!wm.features.system_ui.is_active());
    }

    #[test]
    fn moving_the_anchor_invalidates_the_proposal_without_repositioning_the_partner() {
        let (mut wm, mut backend, keys) = fixture();
        let partner = wm.features.system_ui.selected_switcher_target().unwrap().1;
        let original = wm.state.clients[partner].geometry.clone();
        wm.state.clients[keys[0]].geometry.x += 1;
        wm.commit_window_switcher(&mut backend).unwrap();
        assert!(!wm.features.system_ui.is_active());
        assert!(wm.features.snap_pair.is_none());
        assert_eq!(wm.state.clients[partner].geometry, original);
    }
}
