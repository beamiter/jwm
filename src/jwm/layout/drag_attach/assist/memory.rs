//! Explicit layout memory stores application identities and a relative boundary.
//! Matching is restricted to the selected output's visible floating windows.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct SnapPairIdentity {
    pub class: String,
    pub instance: String,
}

impl SnapPairIdentity {
    fn from_client(client: &WMClient) -> Self {
        Self {
            class: client.class.clone(),
            instance: client.instance.clone(),
        }
    }

    fn valid(&self) -> bool {
        !self.class.trim().is_empty()
            && [&self.class, &self.instance]
                .into_iter()
                .all(|s| s.len() <= 256 && !s.chars().any(char::is_control))
    }

    fn matches(&self, client: &WMClient) -> bool {
        self.class == client.class && self.instance == client.instance
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct SavedSnapPair {
    pub left: SnapPairIdentity,
    pub right: SnapPairIdentity,
    pub left_width: u32,
    pub total_width: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SavedSnapPairError {
    Invalid,
    Unavailable,
    Ambiguous,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SavedSnapPairRestore {
    Restored,
    Invalid,
    Missing,
    Ambiguous,
    Unavailable,
    SizeHints,
}

struct SavedPairPlan {
    layout: SnapPairLayout,
    partner: ClientKey,
    content: [Rect; 2],
}

impl SavedSnapPair {
    pub(crate) fn is_valid(&self) -> bool {
        self.left.valid()
            && self.right.valid()
            && self.left != self.right
            && self.total_width >= 3
            && self.total_width <= i32::MAX as u32
            && u64::from(self.left_width) * 4 >= u64::from(self.total_width)
            && u64::from(self.left_width) * 4 <= u64::from(self.total_width) * 3
    }

    fn projected(&self, work: Rect) -> Option<[Rect; 2]> {
        if !self.is_valid() || !valid_work(work) {
            return None;
        }
        let width = i64::from(work.w);
        let left = (width * i64::from(self.left_width) / i64::from(self.total_width))
            .clamp((width + 3) / 4, width * 3 / 4) as i32;
        Some([
            Rect::new(work.x, work.y, left, work.h),
            Rect::new(work.x + left, work.y, work.w - left, work.h),
        ])
    }
}

impl Jwm {
    fn saved_pair_matches(
        &self,
        identity: &SnapPairIdentity,
        monitor: MonitorKey,
    ) -> Vec<ClientKey> {
        self.state
            .clients
            .iter()
            .filter_map(|(key, client)| {
                (identity.matches(client) && self.snap_assist_live(key, monitor)).then_some(key)
            })
            .take(2)
            .collect()
    }

    pub(crate) fn capture_saved_snap_pair(
        &self,
        backend: &dyn Backend,
    ) -> std::result::Result<SavedSnapPair, SavedSnapPairError> {
        let pair = self
            .snap_pair_current(backend)
            .filter(|pair| !pair.minimized)
            .ok_or(SavedSnapPairError::Unavailable)?;
        let [left, right] = pair
            .members()
            .map(|key| SnapPairIdentity::from_client(&self.state.clients[key]));
        let saved = SavedSnapPair {
            left,
            right,
            left_width: (pair.layout.split_x() - pair.layout.work.x) as u32,
            total_width: pair.layout.work.w as u32,
        };
        if !saved.is_valid() {
            return Err(SavedSnapPairError::Invalid);
        }
        if [&saved.left, &saved.right]
            .into_iter()
            .any(|identity| self.saved_pair_matches(identity, pair.layout.monitor).len() != 1)
        {
            return Err(SavedSnapPairError::Ambiguous);
        }
        Ok(saved)
    }

    fn plan_saved_snap_pair(
        &self,
        backend: &dyn Backend,
        saved: &SavedSnapPair,
    ) -> Result<std::result::Result<SavedPairPlan, SavedSnapPairRestore>> {
        use SavedSnapPairRestore::*;
        if !saved.is_valid() {
            return Ok(Err(Invalid));
        }
        if !crate::config::CONFIG.load().behavior().snap_assist {
            return Ok(Err(Unavailable));
        }
        let Some(monitor) = self
            .state
            .sel_mon
            .filter(|&key| !self.monitor_key_is_locked(key))
        else {
            return Ok(Err(Unavailable));
        };
        let Some(work) = self.maximize_work_area(monitor) else {
            return Ok(Err(Unavailable));
        };
        let Some([left_rect, right_rect]) = saved.projected(work) else {
            return Ok(Err(Unavailable));
        };
        let matches =
            [&saved.left, &saved.right].map(|identity| self.saved_pair_matches(identity, monitor));
        if matches.iter().any(|keys| keys.len() > 1) {
            return Ok(Err(Ambiguous));
        }
        let [Some(&left), Some(&right)] = matches.each_ref().map(|keys| keys.first()) else {
            return Ok(Err(Missing));
        };
        if left == right {
            return Ok(Err(Ambiguous));
        }
        let active = self.state.monitors[monitor].get_active_tags();
        if self.state.clients[left].state.tags & self.state.clients[right].state.tags & active == 0
        {
            return Ok(Err(Unavailable));
        }
        let Some(first) = self.snap_assist_content(backend, left, left_rect)? else {
            return Ok(Err(SizeHints));
        };
        let Some(second) = self.snap_assist_content(backend, right, right_rect)? else {
            return Ok(Err(SizeHints));
        };
        let layout = SnapPairLayout {
            monitor,
            anchor: left,
            anchor_window: self.state.clients[left].win,
            anchor_left: true,
            left_share: SnapPairRatio::Equal,
            work,
            anchor_rect: left_rect,
            partner_rect: right_rect,
            anchor_origin: first,
        }
        .with_split(left_rect.x + left_rect.w);
        // Preserve the projected continuous boundary while reusing preset
        // recognition for the palette's ratio indicator.
        let layout = SnapPairLayout {
            anchor_rect: left_rect,
            partner_rect: right_rect,
            ..layout
        };
        Ok(Ok(SavedPairPlan {
            layout,
            partner: right,
            content: [first, second],
        }))
    }

    /// Readiness and execution share one read-only plan. Property failures
    /// are reported in the log and remain errors during actual execution.
    pub(crate) fn preview_saved_snap_pair(
        &self,
        backend: &dyn Backend,
        saved: &SavedSnapPair,
    ) -> SavedSnapPairRestore {
        match self.plan_saved_snap_pair(backend, saved) {
            Ok(Ok(_)) => SavedSnapPairRestore::Restored,
            Ok(Err(reason)) => reason,
            Err(error) => {
                log::warn!("Saved split preview unavailable: {error}");
                SavedSnapPairRestore::Unavailable
            }
        }
    }

    /// Both clients and their constraints are planned before any mutation.
    pub(crate) fn restore_saved_snap_pair(
        &mut self,
        backend: &mut dyn Backend,
        saved: &SavedSnapPair,
    ) -> Result<SavedSnapPairRestore> {
        let plan = match self.plan_saved_snap_pair(backend, saved)? {
            Ok(plan) => plan,
            Err(reason) => return Ok(reason),
        };
        let left = plan.layout.anchor;
        let right = plan.partner;
        let [first, second] = plan.content;
        let old = [left, right].map(|key| (key, self.state.clients[key].geometry.clone()));
        for (key, rect) in [(left, first), (right, second)] {
            if let Err(error) = self.resizeclient(backend, key, rect.x, rect.y, rect.w, rect.h) {
                self.restore_snap_assist_geometry(backend, &old);
                return Err(error);
            }
        }
        self.features.snap_pair = Some(SnapPair {
            layout: plan.layout,
            partner: right,
            partner_window: self.state.clients[right].win,
            partner_origin: second,
            minimized: false,
            previous_split: None,
        });
        for (key, _) in old {
            self.snap_restore_guards.remove(&key);
            let g = &mut self.state.clients[key].geometry;
            (g.floating_x, g.floating_y, g.floating_w, g.floating_h) = (g.x, g.y, g.w, g.h);
            self.broadcast_window_state_ipc(backend, key);
        }
        Ok(SavedSnapPairRestore::Restored)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::setup;
    use super::*;

    fn remembered() -> (
        Jwm,
        crate::jwm::monitor::test_support::DisplaySpyBackend,
        [ClientKey; 2],
        SavedSnapPair,
    ) {
        let (mut jwm, mut backend, left, right) = setup();
        jwm.state.clients[left].class = "Editor".into();
        jwm.state.clients[left].instance = "editor".into();
        jwm.state.clients[right].class = "Browser".into();
        jwm.state.clients[right].instance = "browser".into();
        let plan = jwm.snap_assist_plan(&backend, left).unwrap();
        assert!(
            jwm.apply_snap_assist_pair(&mut backend, &plan, right, SnapPairRatio::Equal)
                .unwrap()
        );
        assert!(jwm.remember_snap_pair(&backend, left, right));
        let saved = jwm.capture_saved_snap_pair(&backend).unwrap();
        (jwm, backend, [left, right], saved)
    }

    #[test]
    fn memory_survives_lost_pair_and_restores_a_continuous_boundary() {
        let (mut jwm, mut backend, keys, _) = remembered();
        let pair = jwm.snap_pair_current(&backend).unwrap();
        let plan = pair.layout.with_split(pair.layout.work.x + 431);
        assert!(jwm.commit_snap_pair(&mut backend, &plan).unwrap());
        let saved = jwm.capture_saved_snap_pair(&backend).unwrap();
        let json = serde_json::to_string(&saved).unwrap();
        let saved: SavedSnapPair = serde_json::from_str(&json).unwrap();
        assert!(!json.contains("window"));
        assert!(!json.contains("name"));
        jwm.features.snap_pair = None;
        for key in keys {
            jwm.state.clients[key].geometry.x += 11;
        }
        assert_eq!(
            jwm.preview_saved_snap_pair(&backend, &saved),
            SavedSnapPairRestore::Restored
        );
        assert_eq!(
            jwm.restore_saved_snap_pair(&mut backend, &saved).unwrap(),
            SavedSnapPairRestore::Restored
        );
        let restored = jwm.snap_pair_current(&backend).unwrap();
        assert_eq!(restored.layout.split_x(), plan.split_x());
        assert_eq!(restored.members(), keys);
    }

    #[test]
    fn memory_reprojects_after_output_geometry_changes() {
        let (mut jwm, mut backend, keys, saved) = remembered();
        let monitor = jwm.state.sel_mon.unwrap();
        backend.output_ops.outputs = vec![crate::jwm::monitor::test_support::output(
            1, 41, -17, 1281, 800,
        )];
        assert!(jwm.updategeom(&mut backend));
        let work = jwm.maximize_work_area(monitor).unwrap();
        let expected = saved.projected(work).unwrap();
        assert_eq!(
            jwm.restore_saved_snap_pair(&mut backend, &saved).unwrap(),
            SavedSnapPairRestore::Restored
        );
        let pair = jwm.snap_pair_current(&backend).unwrap();
        assert_eq!(pair.members(), keys);
        assert_eq!(
            [pair.layout.anchor_rect, pair.layout.partner_rect],
            expected
        );
    }

    #[test]
    fn memory_round_trips_both_quarter_limits_on_odd_widths() {
        for pointer in [i32::MIN, i32::MAX] {
            let (mut jwm, mut backend, _, _) = remembered();
            let pair = jwm.snap_pair_current(&backend).unwrap();
            let proposal = pair.layout.with_split(pointer);
            assert!(jwm.commit_snap_pair(&mut backend, &proposal).unwrap());
            let saved = jwm.capture_saved_snap_pair(&backend).unwrap();
            assert!(saved.is_valid());
            jwm.features.snap_pair = None;
            assert_eq!(
                jwm.preview_saved_snap_pair(&backend, &saved),
                SavedSnapPairRestore::Restored
            );
            assert_eq!(
                jwm.restore_saved_snap_pair(&mut backend, &saved).unwrap(),
                SavedSnapPairRestore::Restored
            );
            assert_eq!(
                jwm.snap_pair_current(&backend).unwrap().layout.split_x(),
                proposal.split_x()
            );
        }
    }

    #[test]
    fn memory_projects_fraction_on_odd_negative_origin_outputs() {
        let (_, _, _, mut saved) = remembered();
        saved.left_width = 2;
        saved.total_width = 5;
        let work = Rect::new(-741, 31, 741, 619);
        let [left, right] = saved.projected(work).unwrap();
        assert_eq!(left, Rect::new(-741, 31, 296, 619));
        assert_eq!(right, Rect::new(-445, 31, 445, 619));
        saved.total_width = u32::MAX;
        assert!(saved.projected(work).is_none());
        saved.total_width = 0;
        assert!(!saved.is_valid());
    }

    #[test]
    fn memory_missing_and_ambiguous_matches_do_not_touch_geometry() {
        let (mut jwm, mut backend, keys, saved) = remembered();
        let before = keys.map(|key| jwm.state.clients[key].geometry.clone());
        let pair = jwm.features.snap_pair;
        jwm.state.clients[keys[1]].class = "Other".into();
        assert_eq!(
            jwm.preview_saved_snap_pair(&backend, &saved),
            SavedSnapPairRestore::Missing
        );
        assert_eq!(
            jwm.restore_saved_snap_pair(&mut backend, &saved).unwrap(),
            SavedSnapPairRestore::Missing
        );
        jwm.state.clients[keys[1]].class = "Browser".into();
        let mut duplicate = jwm.state.clients[keys[0]].clone();
        duplicate.win = WindowId::from_raw(0xa162);
        let monitor = duplicate.mon.unwrap();
        let duplicate = jwm.insert_client(duplicate);
        jwm.attach_to_monitor(duplicate, monitor);
        assert_eq!(
            jwm.capture_saved_snap_pair(&backend),
            Err(SavedSnapPairError::Ambiguous)
        );
        assert_eq!(
            jwm.preview_saved_snap_pair(&backend, &saved),
            SavedSnapPairRestore::Ambiguous
        );
        assert_eq!(
            jwm.restore_saved_snap_pair(&mut backend, &saved).unwrap(),
            SavedSnapPairRestore::Ambiguous
        );
        assert_eq!(
            keys.map(|key| jwm.state.clients[key].geometry.clone()),
            before
        );
        assert_eq!(jwm.features.snap_pair, pair);
    }

    #[test]
    fn memory_size_constraints_and_off_workspace_candidates_are_rejected() {
        let (mut jwm, mut backend, keys, saved) = remembered();
        let before = keys.map(|key| jwm.state.clients[key].geometry.clone());
        jwm.state.clients[keys[1]].size_hints.min_w = saved.total_width as i32;
        assert_eq!(
            jwm.preview_saved_snap_pair(&backend, &saved),
            SavedSnapPairRestore::SizeHints
        );
        assert_eq!(
            jwm.restore_saved_snap_pair(&mut backend, &saved).unwrap(),
            SavedSnapPairRestore::SizeHints
        );
        jwm.state.clients[keys[1]].size_hints.min_w = 0;
        jwm.state.clients[keys[1]].state.tags = 0;
        assert_eq!(
            jwm.restore_saved_snap_pair(&mut backend, &saved).unwrap(),
            SavedSnapPairRestore::Missing
        );
        assert_eq!(
            keys.map(|key| jwm.state.clients[key].geometry.clone()),
            before
        );
    }

    #[test]
    fn memory_rejects_ambiguous_identities_and_untrusted_serialized_values() {
        let (mut jwm, mut backend, keys, mut saved) = remembered();
        let before = keys.map(|key| jwm.state.clients[key].geometry.clone());
        saved.right = saved.left.clone();
        assert!(!saved.is_valid());
        assert_eq!(
            jwm.restore_saved_snap_pair(&mut backend, &saved).unwrap(),
            SavedSnapPairRestore::Invalid
        );
        saved.right.class = "Browser\n".into();
        assert!(!saved.is_valid());
        saved.right.class = "".into();
        assert!(!saved.is_valid());
        assert!(serde_json::from_str::<SavedSnapPair>(r#"{"left":{"class":"A","instance":""},"right":{"class":"B","instance":""},"left_width":1,"total_width":2,"title":"private"}"#).is_err());
        assert_eq!(
            keys.map(|key| jwm.state.clients[key].geometry.clone()),
            before
        );
    }
}
