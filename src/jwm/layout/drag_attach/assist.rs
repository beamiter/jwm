//! Snap Assist reuses the floating-window placement contract. A proposed
//! pair owns no live geometry until both windows pass admission and hints.
use super::{Backend, ClientKey, Jwm, MonitorKey, Rect, SnapDirection, snap_rect};
mod memory;
mod pair;
use crate::{
    backend::common_define::WindowId,
    core::models::{ClientGeometry, SizeHints, WMClient},
};
pub(crate) use memory::{
    SavedSnapPair, SavedSnapPairError, SavedSnapPairRestore, SnapPairIdentity,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Ratio of the left window to the complete usable output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SnapPairRatio {
    LeftThird,
    Equal,
    RightThird,
}

impl SnapPairRatio {
    fn directions(self) -> [SnapDirection; 2] {
        match self {
            Self::LeftThird => [SnapDirection::LeftThird, SnapDirection::RightTwoThirds],
            Self::Equal => [SnapDirection::Left, SnapDirection::Right],
            Self::RightThird => [SnapDirection::LeftTwoThirds, SnapDirection::RightThird],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SnapPairLayout {
    pub monitor: MonitorKey,
    pub anchor: ClientKey,
    pub anchor_window: WindowId,
    pub anchor_left: bool,
    pub left_share: SnapPairRatio,
    pub work: Rect,
    pub anchor_rect: Rect,
    pub partner_rect: Rect,
    // Freeze the anchor's actual geometry separately from ratio previews.
    anchor_origin: Rect,
}

impl SnapPairLayout {
    /// Change only the proposed slots. The anchor still has to occupy its
    /// original rectangle when a candidate is finally confirmed.
    pub(crate) fn with_ratio(mut self, ratio: SnapPairRatio) -> Self {
        let [left, right] = pair_rects(self.work, ratio);
        self.left_share = ratio;
        [self.anchor_rect, self.partner_rect] = if self.anchor_left {
            [left, right]
        } else {
            [right, left]
        };
        self
    }
}

/// One confirmed, generation-fenced pair. Any change to either committed
/// rectangle or eligibility retires its next linked operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SnapPair {
    layout: SnapPairLayout,
    partner: ClientKey,
    partner_window: WindowId,
    partner_origin: Rect,
    minimized: bool,
    /// Previous confirmed left-to-right boundary of this same pair.
    previous_split: Option<i32>,
}

fn ratio_for_direction(direction: SnapDirection, left: bool) -> Option<SnapPairRatio> {
    match (left, direction) {
        (true, SnapDirection::LeftThird) | (false, SnapDirection::RightTwoThirds) => {
            Some(SnapPairRatio::LeftThird)
        }
        (true, SnapDirection::Left) | (false, SnapDirection::Right) => Some(SnapPairRatio::Equal),
        (true, SnapDirection::LeftTwoThirds) | (false, SnapDirection::RightThird) => {
            Some(SnapPairRatio::RightThird)
        }
        _ => None,
    }
}

fn valid_work(work: Rect) -> bool {
    work.w >= 3
        && work.h > 0
        && work.x.checked_add(work.w).is_some()
        && work.y.checked_add(work.h).is_some()
}

fn pair_rects(work: Rect, ratio: SnapPairRatio) -> [Rect; 2] {
    ratio
        .directions()
        .map(|direction| snap_rect(work, direction))
}

fn ordinary_float(client: &WMClient) -> bool {
    ordinary_pair_client(client, false)
}

fn ordinary_pair_client(client: &WMClient, parked: bool) -> bool {
    let state = &client.state;
    state.is_floating
        && !state.is_fixed
        && !state.is_fullscreen
        && !state.maximized_axes().any()
        && !state.is_pip
        && !state.is_dock
        && !state.is_desktop
        && (parked || !state.is_hidden)
        && !state.is_swallowed
        && !state.is_sticky
        && !state.never_focus
        && !state.skip_taskbar
        && (parked || client.geometry.hidden_x.is_none())
        && client.geometry.w > 0
        && client.geometry.h > 0
}

pub(super) fn live_rect(client: &WMClient) -> Rect {
    let g = &client.geometry;
    Rect::new(g.x, g.y, g.w, g.h)
}

pub(super) fn content_rect(outer: Rect, border: i32, composited: bool) -> Option<Rect> {
    let border = border.max(0);
    let padding = border.checked_mul(2)?;
    let w = outer.w.checked_sub(padding)?;
    let h = outer.h.checked_sub(padding)?;
    if w <= 0 || h <= 0 {
        return None;
    }
    let inset = if composited { border } else { 0 };
    Some(Rect::new(
        outer.x.checked_add(inset)?,
        outer.y.checked_add(inset)?,
        w,
        h,
    ))
}

impl Jwm {
    fn snap_assist_live(&self, key: ClientKey, monitor: MonitorKey) -> bool {
        self.state.clients.get(key).is_some_and(|client| {
            ordinary_float(client)
                && client.mon == Some(monitor)
                && self.wintoclient(client.win) == Some(key)
                && self.is_client_visible_by_key(key)
                && !self.scratchpads.values().any(|&scratch| scratch == key)
                && !self.monitor_key_is_locked(monitor)
        })
    }

    /// Recognize the committed full-height edge split. Central thirds and
    /// quarters have no single rectangular complement and do not start a pair.
    pub(crate) fn snap_assist_plan(
        &self,
        backend: &dyn Backend,
        anchor: ClientKey,
    ) -> Option<SnapPairLayout> {
        let client = self.state.clients.get(anchor)?;
        let monitor = client.mon?;
        if !self.snap_assist_live(anchor, monitor) {
            return None;
        }
        let work = self.maximize_work_area(monitor)?;
        if !valid_work(work) {
            return None;
        }
        let origin = live_rect(client);
        for ratio in [
            SnapPairRatio::Equal,
            SnapPairRatio::LeftThird,
            SnapPairRatio::RightThird,
        ] {
            let [left, right] = pair_rects(work, ratio);
            for (anchor_left, outer, remaining) in [(true, left, right), (false, right, left)] {
                if content_rect(outer, client.geometry.border_w, backend.has_compositor())
                    == Some(origin)
                {
                    return Some(SnapPairLayout {
                        monitor,
                        anchor,
                        anchor_window: client.win,
                        anchor_left,
                        left_share: ratio,
                        work,
                        anchor_rect: outer,
                        partner_rect: remaining,
                        anchor_origin: origin,
                    });
                }
            }
        }
        None
    }

    fn snap_assist_plan_current(&self, plan: &SnapPairLayout) -> bool {
        self.snap_assist_live(plan.anchor, plan.monitor)
            && self.maximize_work_area(plan.monitor) == Some(plan.work)
            && self.state.clients.get(plan.anchor).is_some_and(|client| {
                client.win == plan.anchor_window && live_rect(client) == plan.anchor_origin
            })
    }

    /// The frozen ClientKey prevents an old card from accepting a replacement
    /// that happens to reuse the same platform window identifier.
    pub(crate) fn snap_assist_candidate(&self, plan: &SnapPairLayout, key: ClientKey) -> bool {
        if key == plan.anchor
            || !self.snap_assist_plan_current(plan)
            || !self.snap_assist_live(key, plan.monitor)
        {
            return false;
        }
        let candidate = &self.state.clients[key];
        let anchor = &self.state.clients[plan.anchor];
        let active = self.state.monitors[plan.monitor].get_active_tags();
        candidate.state.tags & anchor.state.tags & active != 0
    }

    /// Refresh constraints without arranging either client. Some applications
    /// publish hints after mapping. An incompatible minimum, increment or
    /// aspect ratio leaves the pair uncommitted.
    fn snap_assist_content(
        &self,
        backend: &dyn Backend,
        key: ClientKey,
        outer: Rect,
    ) -> Result<Option<Rect>> {
        let Some(client) = self.state.clients.get(key) else {
            return Ok(None);
        };
        let Some(rect) = content_rect(outer, client.geometry.border_w, backend.has_compositor())
        else {
            return Ok(None);
        };
        let hints = if client.size_hints.hints_valid {
            client.size_hints.clone()
        } else {
            match backend.property_ops().fetch_normal_hints(client.win)? {
                Some(h) => SizeHints {
                    base_w: h.base_w,
                    base_h: h.base_h,
                    inc_w: h.inc_w,
                    inc_h: h.inc_h,
                    max_w: h.max_w,
                    max_h: h.max_h,
                    min_w: h.min_w,
                    min_h: h.min_h,
                    min_aspect: h.min_aspect,
                    max_aspect: h.max_aspect,
                    hints_valid: true,
                },
                None => SizeHints::default(),
            }
        };
        let fixed = hints.max_w > 0
            && hints.max_h > 0
            && hints.max_w == hints.min_w
            && hints.max_h == hints.min_h;
        let constrained = self.calculate_constrained_size(rect.w, rect.h, &hints);
        Ok((!fixed && constrained == (rect.w, rect.h)).then_some(rect))
    }

    /// Confirm a complete pair. Admission and size constraints are checked for
    /// both clients before publishing any target. The controller owns focus.
    pub(crate) fn apply_snap_assist_pair(
        &mut self,
        backend: &mut dyn Backend,
        proposed: &SnapPairLayout,
        partner: ClientKey,
        ratio: SnapPairRatio,
    ) -> Result<bool> {
        if !self.snap_assist_candidate(proposed, partner) {
            return Ok(false);
        }
        let layout = proposed.with_ratio(ratio);
        let Some(anchor_rect) =
            self.snap_assist_content(backend, layout.anchor, layout.anchor_rect)?
        else {
            return Ok(false);
        };
        let Some(partner_rect) = self.snap_assist_content(backend, partner, layout.partner_rect)?
        else {
            return Ok(false);
        };
        if !self.snap_assist_candidate(proposed, partner) {
            return Ok(false);
        }
        let old =
            [layout.anchor, partner].map(|key| (key, self.state.clients[key].geometry.clone()));
        for (key, rect) in [(layout.anchor, anchor_rect), (partner, partner_rect)] {
            if let Err(error) = self.resizeclient(backend, key, rect.x, rect.y, rect.w, rect.h) {
                self.restore_snap_assist_geometry(backend, &old);
                return Err(error);
            }
        }
        for (key, _) in old {
            self.snap_restore_guards.remove(&key);
            if let Some(client) = self.state.clients.get_mut(key) {
                let g = &mut client.geometry;
                (g.floating_x, g.floating_y, g.floating_w, g.floating_h) = (g.x, g.y, g.w, g.h);
            }
            self.broadcast_window_state_ipc(backend, key);
        }
        Ok(true)
    }

    /// Record only an already committed complementary pair. This never moves
    /// a window, and replacement windows cannot inherit the relationship.
    pub(crate) fn remember_snap_pair(
        &mut self,
        backend: &dyn Backend,
        anchor: ClientKey,
        partner: ClientKey,
    ) -> bool {
        self.features.snap_pair = None;
        if !crate::config::CONFIG.load().behavior().snap_assist {
            return false;
        }
        let Some(layout) = self.snap_assist_plan(backend, anchor) else {
            return false;
        };
        if !self.snap_assist_candidate(&layout, partner) {
            return false;
        }
        let client = &self.state.clients[partner];
        let Some(expected) = content_rect(
            layout.partner_rect,
            client.geometry.border_w,
            backend.has_compositor(),
        ) else {
            return false;
        };
        if live_rect(client) != expected {
            return false;
        }
        self.features.snap_pair = Some(SnapPair {
            layout,
            partner,
            partner_window: client.win,
            partner_origin: expected,
            minimized: false,
            previous_split: None,
        });
        true
    }

    /// Only a same-side fractional command can change both members. A move,
    /// retag, unmap, lock, resize or explicit disable returns to independent
    /// placement on the next operation.
    pub(super) fn apply_linked_snap(
        &mut self,
        backend: &mut dyn Backend,
        selected: ClientKey,
        direction: SnapDirection,
    ) -> Result<bool> {
        let Some(pair) = self.features.snap_pair.take() else {
            return Ok(false);
        };
        if !crate::config::CONFIG.load().behavior().snap_assist {
            return Ok(false);
        }
        if !self.snap_assist_candidate(&pair.layout, pair.partner)
            || !self.snap_pair_valid(&pair, backend)
            || self
                .state
                .clients
                .get(pair.partner)
                .is_none_or(|c| c.win != pair.partner_window || live_rect(c) != pair.partner_origin)
        {
            return Ok(false);
        }
        let left = if selected == pair.layout.anchor {
            pair.layout.anchor_left
        } else if selected == pair.partner {
            !pair.layout.anchor_left
        } else {
            self.features.snap_pair = Some(pair);
            return Ok(false);
        };
        let Some(ratio) = ratio_for_direction(direction, left) else {
            return Ok(false);
        };
        // Reuse the continuous commit so every successful ratio change
        // records the same history, including changes from either member.
        self.features.snap_pair = Some(pair);
        let proposed = pair.layout.with_ratio(ratio);
        self.commit_snap_pair(backend, &proposed).map(|_| true)
    }

    fn restore_snap_assist_geometry(
        &mut self,
        backend: &mut dyn Backend,
        old: &[(ClientKey, ClientGeometry); 2],
    ) {
        for (key, saved) in old {
            if let Some(client) = self.state.clients.get_mut(*key) {
                client.geometry.clone_from(saved);
                self.animations.remove(*key);
                let border = if backend.has_compositor() {
                    0
                } else {
                    saved.border_w.max(0) as u32
                };
                let _ = backend.window_ops().configure(
                    client.win,
                    saved.x,
                    saved.y,
                    saved.w as u32,
                    saved.h as u32,
                    border,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};

    fn add(jwm: &mut Jwm, monitor: MonitorKey, id: u64, rect: Rect) -> ClientKey {
        let mut client = WMClient::new(WindowId::from_raw(id));
        client.mon = Some(monitor);
        client.state.tags = jwm.state.monitors[monitor].get_active_tags();
        client.state.is_floating = true;
        client.size_hints.hints_valid = true;
        let g = &mut client.geometry;
        (g.x, g.y, g.w, g.h) = (rect.x, rect.y, rect.w, rect.h);
        (g.floating_x, g.floating_y, g.floating_w, g.floating_h) = (rect.x, rect.y, rect.w, rect.h);
        let key = jwm.insert_client(client);
        jwm.attach_to_monitor(key, monitor);
        key
    }

    pub(super) fn setup() -> (Jwm, DisplaySpyBackend, ClientKey, ClientKey) {
        let mut backend = DisplaySpyBackend::new(vec![output(1, -741, 0, 741, 650)]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let work = jwm.maximize_work_area(monitor).unwrap();
        let anchor = add(
            &mut jwm,
            monitor,
            0xa160,
            snap_rect(work, SnapDirection::Left),
        );
        let partner = add(&mut jwm, monitor, 0xa161, Rect::new(-600, 100, 300, 250));
        (jwm, backend, anchor, partner)
    }

    #[test]
    fn complementary_pairs_cover_odd_negative_origin_work_areas() {
        let work = Rect::new(-741, 37, 741, 613);
        for ratio in [
            SnapPairRatio::LeftThird,
            SnapPairRatio::Equal,
            SnapPairRatio::RightThird,
        ] {
            let [left, right] = pair_rects(work, ratio);
            assert_eq!(left.x, work.x);
            assert_eq!(left.x + left.w, right.x);
            assert_eq!(right.x + right.w, work.x + work.w);
            assert_eq!((left.y, left.h), (work.y, work.h));
            assert_eq!((right.y, right.h), (work.y, work.h));
        }
        assert_eq!(pair_rects(work, SnapPairRatio::Equal)[0].w, 370);
        assert_eq!(pair_rects(work, SnapPairRatio::Equal)[1].w, 371);
        assert_eq!(
            content_rect(work, 3, true),
            Some(Rect::new(-738, 40, 735, 607))
        );
        assert_eq!(
            content_rect(work, 3, false),
            Some(Rect::new(-741, 37, 735, 607))
        );
        assert!(!valid_work(Rect::new(i32::MAX - 100, 0, 741, 650)));
        assert!(content_rect(Rect::new(0, 0, 5, 5), 3, true).is_none());
    }

    #[test]
    fn ratio_previews_are_pure_and_pair_confirmation_is_explicit() {
        let (mut jwm, mut backend, anchor, partner) = setup();
        let plan = jwm.snap_assist_plan(&backend, anchor).unwrap();
        let before = [anchor, partner].map(|k| jwm.state.clients[k].geometry.clone());
        let preview = plan.with_ratio(SnapPairRatio::RightThird);
        assert_ne!(preview.anchor_rect, plan.anchor_rect);
        assert_eq!(
            [anchor, partner].map(|k| jwm.state.clients[k].geometry.clone()),
            before
        );
        assert!(jwm.snap_assist_candidate(&preview, partner));
        assert!(
            jwm.apply_snap_assist_pair(&mut backend, &preview, partner, SnapPairRatio::RightThird)
                .unwrap()
        );
        assert_eq!(live_rect(&jwm.state.clients[anchor]), preview.anchor_rect);
        assert_eq!(live_rect(&jwm.state.clients[partner]), preview.partner_rect);
        assert!(!jwm.snap_assist_candidate(&plan, partner));
        let refreshed = jwm.snap_assist_plan(&backend, anchor).unwrap();
        assert_eq!(refreshed.left_share, SnapPairRatio::RightThird);
    }

    #[test]
    fn restore_snap_does_not_tear_apart_a_confirmed_pair() {
        let (mut jwm, mut backend, anchor, partner) = setup();
        let plan = jwm.snap_assist_plan(&backend, anchor).unwrap();
        assert!(
            jwm.apply_snap_assist_pair(&mut backend, &plan, partner, SnapPairRatio::Equal)
                .unwrap()
        );
        assert!(jwm.remember_snap_pair(&backend, anchor, partner));
        jwm.focus(&mut backend, Some(anchor)).unwrap();
        let before = [anchor, partner].map(|k| live_rect(&jwm.state.clients[k]));
        jwm.remember_float_snap(anchor, plan.monitor, Rect::new(70, 80, 400, 220));
        jwm.restore_snap(&mut backend, &crate::jwm::WMArgEnum::Int(0))
            .unwrap();
        assert_eq!(
            [anchor, partner].map(|k| live_rect(&jwm.state.clients[k])),
            before
        );
        assert!(jwm.snap_pair_current(&backend).is_some());
    }

    #[test]
    fn confirmed_pair_resizes_from_either_side_and_detaches_on_reverse() {
        let (mut jwm, mut backend, anchor, partner) = setup();
        let plan = jwm.snap_assist_plan(&backend, anchor).unwrap();
        assert!(
            jwm.apply_snap_assist_pair(&mut backend, &plan, partner, SnapPairRatio::Equal)
                .unwrap()
        );
        assert!(jwm.remember_snap_pair(&backend, anchor, partner));
        for (key, direction, ratio) in [
            (anchor, SnapDirection::LeftThird, SnapPairRatio::LeftThird),
            (
                partner,
                SnapDirection::RightThird,
                SnapPairRatio::RightThird,
            ),
            (anchor, SnapDirection::Left, SnapPairRatio::Equal),
            (
                partner,
                SnapDirection::RightTwoThirds,
                SnapPairRatio::LeftThird,
            ),
        ] {
            assert!(jwm.apply_linked_snap(&mut backend, key, direction).unwrap());
            let [left, right] = pair_rects(plan.work, ratio);
            assert_eq!(live_rect(&jwm.state.clients[anchor]), left);
            assert_eq!(live_rect(&jwm.state.clients[partner]), right);
            assert!(jwm.features.snap_pair.is_some());
        }
        let before = [anchor, partner].map(|k| jwm.state.clients[k].geometry.clone());
        assert!(
            !jwm.apply_linked_snap(&mut backend, anchor, SnapDirection::Right)
                .unwrap()
        );
        assert!(jwm.features.snap_pair.is_none());
        assert_eq!(
            [anchor, partner].map(|k| jwm.state.clients[k].geometry.clone()),
            before
        );
    }

    #[test]
    fn external_moves_and_tiling_end_the_confirmed_relationship() {
        let (mut jwm, mut backend, anchor, partner) = setup();
        let plan = jwm.snap_assist_plan(&backend, anchor).unwrap();
        assert!(
            jwm.apply_snap_assist_pair(&mut backend, &plan, partner, SnapPairRatio::Equal)
                .unwrap()
        );
        assert!(jwm.remember_snap_pair(&backend, anchor, partner));
        jwm.state.clients[partner].geometry.x += 7;
        let before = [anchor, partner].map(|k| jwm.state.clients[k].geometry.clone());
        assert!(
            !jwm.apply_linked_snap(&mut backend, anchor, SnapDirection::LeftThird)
                .unwrap()
        );
        assert!(jwm.features.snap_pair.is_none());
        assert_eq!(
            [anchor, partner].map(|k| jwm.state.clients[k].geometry.clone()),
            before
        );
        jwm.state.clients[partner].geometry.x -= 7;
        assert!(jwm.remember_snap_pair(&backend, anchor, partner));
        jwm.state.clients[anchor].state.is_floating = false;
        assert!(
            !jwm.apply_linked_snap(&mut backend, partner, SnapDirection::RightThird)
                .unwrap()
        );
        assert!(jwm.features.snap_pair.is_none());
        assert_eq!(jwm.state.clients[partner].geometry.w, plan.partner_rect.w);
    }

    #[test]
    fn incompatible_hints_and_changed_anchor_leave_both_windows_in_place() {
        let (mut jwm, mut backend, anchor, partner) = setup();
        let plan = jwm.snap_assist_plan(&backend, anchor).unwrap();
        let before = [anchor, partner].map(|k| jwm.state.clients[k].geometry.clone());
        jwm.state.clients[partner].size_hints.min_w = plan.work.w;
        assert!(
            !jwm.apply_snap_assist_pair(&mut backend, &plan, partner, SnapPairRatio::Equal)
                .unwrap()
        );
        assert_eq!(
            [anchor, partner].map(|k| jwm.state.clients[k].geometry.clone()),
            before
        );
        jwm.state.clients[partner].size_hints = SizeHints {
            hints_valid: true,
            ..Default::default()
        };
        jwm.state.clients[anchor].geometry.x += 5;
        assert!(!jwm.snap_assist_candidate(&plan, partner));
        assert!(
            !jwm.apply_snap_assist_pair(&mut backend, &plan, partner, SnapPairRatio::Equal)
                .unwrap()
        );
        assert_eq!(jwm.state.clients[partner].geometry, before[1]);
    }

    #[test]
    fn pairing_rejects_hidden_tiled_fixed_sticky_and_reused_clients() {
        let (mut jwm, backend, anchor, partner) = setup();
        let plan = jwm.snap_assist_plan(&backend, anchor).unwrap();
        assert!(jwm.snap_assist_candidate(&plan, partner));
        let original = jwm.state.clients[partner].state.clone();
        for change in 0..7 {
            let state = &mut jwm.state.clients[partner].state;
            *state = original.clone();
            match change {
                0 => state.is_hidden = true,
                1 => state.is_floating = false,
                2 => state.is_fixed = true,
                3 => state.is_sticky = true,
                4 => state.is_pip = true,
                5 => state.is_swallowed = true,
                _ => state.tags = 0,
            }
            assert!(!jwm.snap_assist_candidate(&plan, partner));
        }
        jwm.state.clients[partner].state = original;
        let win = jwm.state.clients[partner].win;
        jwm.state.clients.remove(partner);
        let new = add(&mut jwm, plan.monitor, win.raw(), plan.partner_rect);
        assert_ne!(partner, new);
        assert!(!jwm.snap_assist_candidate(&plan, partner));
        assert!(jwm.snap_assist_candidate(&plan, new));
        jwm.state.clients[anchor].state.is_hidden = true;
        assert!(jwm.snap_assist_plan(&backend, anchor).is_none());
        assert!(!jwm.snap_assist_candidate(&plan, new));
    }

    fn confirmed() -> (Jwm, DisplaySpyBackend, ClientKey, ClientKey) {
        let (mut wm, mut backend, anchor, partner) = setup();
        let plan = wm.snap_assist_plan(&backend, anchor).unwrap();
        assert!(
            wm.apply_snap_assist_pair(&mut backend, &plan, partner, SnapPairRatio::Equal)
                .unwrap()
        );
        assert!(wm.remember_snap_pair(&backend, anchor, partner));
        (wm, backend, anchor, partner)
    }

    #[test]
    fn continuous_divider_preserves_shared_boundaries_and_snap_stops() {
        let (mut wm, mut backend, anchor, partner) = confirmed();
        let original = [anchor, partner].map(|key| wm.state.clients[key].geometry.clone());
        let pair = wm.snap_pair_current(&backend).unwrap();
        let work = pair.layout().work;
        for delta in [-1000, 197, 308, 5000] {
            let preview = wm.preview_snap_pair(&backend, work.x + delta).unwrap();
            assert_eq!(
                [anchor, partner].map(|key| wm.state.clients[key].geometry.clone()),
                original
            );
            assert_eq!(
                preview.anchor_rect.x + preview.anchor_rect.w,
                preview.partner_rect.x
            );
            assert_eq!(
                preview.partner_rect.x + preview.partner_rect.w,
                work.x + work.w
            );
            assert!(preview.anchor_rect.w >= work.w / 4);
            assert!(preview.partner_rect.w >= work.w / 4);
        }
        let plan = wm.preview_snap_pair(&backend, work.x + 308).unwrap();
        assert_eq!(plan.split_x(), work.x + 308);
        assert!(wm.commit_snap_pair(&mut backend, &plan).unwrap());
        assert_eq!(live_rect(&wm.state.clients[anchor]), plan.anchor_rect);
        assert_eq!(live_rect(&wm.state.clients[partner]), plan.partner_rect);
        let next = wm.snap_pair_current(&backend).unwrap();
        assert_eq!(
            next.layout(),
            SnapPairLayout {
                anchor_origin: plan.anchor_rect,
                ..plan
            }
        );
        let preset = wm
            .preview_snap_pair(&backend, work.x + work.w / 3 + 5)
            .unwrap();
        assert_eq!(preset.split_x(), work.x + work.w / 3);
        assert!(wm.commit_snap_pair(&mut backend, &preset).unwrap());
        assert!(
            wm.apply_linked_snap(&mut backend, partner, SnapDirection::Right)
                .unwrap()
        );
        assert_eq!(
            wm.snap_pair_current(&backend).unwrap().layout().split_x(),
            work.x + work.w / 2
        );
    }

    #[test]
    fn invalidated_divider_and_incompatible_hints_cannot_move_either_member() {
        let (mut wm, mut backend, anchor, partner) = confirmed();
        let work = wm.snap_pair_current(&backend).unwrap().layout().work;
        let plan = wm.preview_snap_pair(&backend, work.x + 300).unwrap();
        let original = [anchor, partner].map(|key| wm.state.clients[key].geometry.clone());
        wm.state.clients[partner].size_hints.min_w = work.w;
        assert!(!wm.commit_snap_pair(&mut backend, &plan).unwrap());
        assert_eq!(
            [anchor, partner].map(|key| wm.state.clients[key].geometry.clone()),
            original
        );
        wm.state.clients[partner].size_hints.min_w = 0;
        wm.state.clients[partner].geometry.x += 1;
        assert!(!wm.commit_snap_pair(&mut backend, &plan).unwrap());
        assert!(wm.reconcile_snap_pair(&backend));
        assert!(wm.features.snap_pair.is_none());
        assert_eq!(wm.state.clients[anchor].geometry, original[0]);
    }

    #[test]
    fn swap_is_fenced_and_keeps_member_identity_in_spatial_order() {
        let (mut wm, mut backend, anchor, partner) = confirmed();
        let plan = wm
            .snap_pair_current(&backend)
            .unwrap()
            .layout()
            .with_ratio(SnapPairRatio::LeftThird);
        assert!(wm.commit_snap_pair(&mut backend, &plan).unwrap());
        let before = [anchor, partner].map(|key| wm.state.clients[key].geometry.clone());
        assert!(wm.swap_snap_pair(&mut backend).unwrap());
        let pair = wm.snap_pair_current(&backend).unwrap();
        assert_eq!(pair.members(), [partner, anchor]);
        assert_eq!(
            live_rect(&wm.state.clients[anchor]),
            Rect::new(before[1].x, before[1].y, before[1].w, before[1].h)
        );
        assert_eq!(wm.state.clients[partner].geometry.w, before[0].w);
        assert!(wm.swap_snap_pair(&mut backend).unwrap());
        assert_eq!(
            wm.snap_pair_current(&backend).unwrap().members(),
            [anchor, partner]
        );
        wm.state.clients[partner].state.is_hidden = true;
        assert!(!wm.swap_snap_pair(&mut backend).unwrap());
    }

    #[test]
    fn group_minimize_restores_both_without_inheriting_a_manual_member_restore() {
        let (mut wm, mut backend, anchor, partner) = confirmed();
        let before = [anchor, partner].map(|key| live_rect(&wm.state.clients[key]));
        assert!(wm.minimize_snap_pair(&mut backend, true).unwrap());
        assert!(wm.state.clients[anchor].state.is_hidden);
        assert!(wm.state.clients[partner].state.is_hidden);
        assert!(wm.snap_pair_current(&backend).unwrap().minimized());
        assert!(wm.minimize_snap_pair(&mut backend, false).unwrap());
        assert!(!wm.state.clients[anchor].state.is_hidden);
        assert!(!wm.state.clients[partner].state.is_hidden);
        assert_eq!(
            [anchor, partner].map(|key| live_rect(&wm.state.clients[key])),
            before
        );
        assert!(wm.minimize_snap_pair(&mut backend, true).unwrap());
        wm.set_client_minimized(&mut backend, partner, false)
            .unwrap();
        assert!(wm.snap_pair_current(&backend).is_none());
        assert!(!wm.minimize_snap_pair(&mut backend, false).unwrap());
        assert!(wm.state.clients[anchor].state.is_hidden);
    }
    #[test]
    fn ratio_history_toggles_exactly_and_same_boundary_keeps_the_saved_choice() {
        let (mut wm, mut backend, anchor, partner) = confirmed();
        let start = wm.snap_pair_current(&backend).unwrap().layout();
        assert_eq!(wm.snap_pair_previous_split(&backend), None);
        assert!(!wm.recall_snap_pair(&mut backend).unwrap());
        let changed = start.with_split(start.work.x + 308);
        assert!(wm.commit_snap_pair(&mut backend, &changed).unwrap());
        assert_eq!(wm.snap_pair_previous_split(&backend), Some(start.split_x()));
        let unchanged = wm.snap_pair_current(&backend).unwrap().layout();
        assert!(wm.commit_snap_pair(&mut backend, &unchanged).unwrap());
        assert_eq!(wm.snap_pair_previous_split(&backend), Some(start.split_x()));
        for split in [start.split_x(), changed.split_x(), start.split_x()] {
            assert!(wm.recall_snap_pair(&mut backend).unwrap());
            let pair = wm.snap_pair_current(&backend).unwrap();
            assert_eq!(pair.layout().split_x(), split);
            assert_eq!(
                live_rect(&wm.state.clients[anchor]).x + wm.state.clients[anchor].geometry.w,
                live_rect(&wm.state.clients[partner]).x
            );
        }
    }

    #[test]
    fn recall_preserves_history_through_swap_minimization_and_constraint_refusal() {
        let (mut wm, mut backend, anchor, partner) = confirmed();
        let initial = wm.snap_pair_current(&backend).unwrap().layout();
        let next = initial.with_split(initial.work.x + 308);
        assert!(wm.commit_snap_pair(&mut backend, &next).unwrap());
        assert!(wm.swap_snap_pair(&mut backend).unwrap());
        assert_eq!(
            wm.snap_pair_previous_split(&backend),
            Some(initial.split_x())
        );
        assert!(wm.minimize_snap_pair(&mut backend, true).unwrap());
        assert!(!wm.recall_snap_pair(&mut backend).unwrap());
        assert_eq!(
            wm.snap_pair_previous_split(&backend),
            Some(initial.split_x())
        );
        assert!(wm.minimize_snap_pair(&mut backend, false).unwrap());
        let original = [anchor, partner].map(|key| wm.state.clients[key].geometry.clone());
        wm.state.clients[anchor].size_hints.min_w = initial.work.w;
        assert!(!wm.recall_snap_pair(&mut backend).unwrap());
        assert_eq!(
            wm.snap_pair_previous_split(&backend),
            Some(initial.split_x())
        );
        assert_eq!(
            [anchor, partner].map(|key| wm.state.clients[key].geometry.clone()),
            original
        );
        wm.state.clients[anchor].size_hints.min_w = 0;
        assert!(wm.recall_snap_pair(&mut backend).unwrap());
        assert_eq!(
            wm.snap_pair_current(&backend).unwrap().members(),
            [partner, anchor]
        );
        assert_eq!(
            wm.snap_pair_current(&backend).unwrap().layout().split_x(),
            initial.split_x()
        );
        wm.state.clients[partner].geometry.x += 1;
        assert_eq!(wm.snap_pair_previous_split(&backend), None);
        assert!(!wm.recall_snap_pair(&mut backend).unwrap());
    }

    #[test]
    fn linked_fraction_commands_record_the_previous_confirmed_boundary() {
        let (mut wm, mut backend, anchor, partner) = confirmed();
        let initial = wm.snap_pair_current(&backend).unwrap().layout();
        assert!(
            wm.apply_linked_snap(&mut backend, anchor, SnapDirection::LeftThird)
                .unwrap()
        );
        assert_eq!(
            wm.snap_pair_previous_split(&backend),
            Some(initial.split_x())
        );
        assert!(
            wm.apply_linked_snap(&mut backend, partner, SnapDirection::Right)
                .unwrap()
        );
        assert_eq!(
            wm.snap_pair_previous_split(&backend),
            Some(initial.work.x + initial.work.w / 3)
        );
        assert!(wm.recall_snap_pair(&mut backend).unwrap());
        assert_eq!(
            wm.snap_pair_current(&backend).unwrap().layout().split_x(),
            initial.work.x + initial.work.w / 3
        );
    }

    fn select_minimized_pair_member(wm: &mut Jwm, selected: ClientKey) {
        use crate::jwm::features::system_ui::{ListRow, RowData, SystemUiState};
        let window = wm.state.clients[selected].win.raw();
        wm.features.system_ui = SystemUiState::window_switcher(
            vec![ListRow {
                key: window.to_string(),
                text: "Paired window".into(),
                data: RowData::WindowSwitcher {
                    window,
                    client_key: selected,
                },
            }],
            0,
        );
    }

    #[test]
    fn explicit_switcher_pair_restore_restores_both_while_ordinary_confirmation_restores_one() {
        let (mut wm, mut backend, anchor, partner) = confirmed();
        let initial = wm.snap_pair_current(&backend).unwrap().layout();
        assert!(
            wm.commit_snap_pair(&mut backend, &initial.with_split(initial.work.x + 308))
                .unwrap()
        );
        let positions = [anchor, partner].map(|key| live_rect(&wm.state.clients[key]));
        assert!(wm.minimize_snap_pair(&mut backend, true).unwrap());
        select_minimized_pair_member(&mut wm, partner);
        wm.commit_window_switcher_pair(&mut backend).unwrap();
        assert!(
            !wm.state.clients[anchor].state.is_hidden && !wm.state.clients[partner].state.is_hidden
        );
        assert_eq!(
            [anchor, partner].map(|key| live_rect(&wm.state.clients[key])),
            positions
        );
        assert_eq!(wm.get_selected_client_key(), Some(partner));
        assert!(wm.snap_pair_current(&backend).is_some());
        assert_eq!(
            wm.snap_pair_previous_split(&backend),
            Some(initial.split_x())
        );
        assert!(wm.minimize_snap_pair(&mut backend, true).unwrap());
        select_minimized_pair_member(&mut wm, partner);
        wm.commit_window_switcher(&mut backend).unwrap();
        assert!(!wm.state.clients[partner].state.is_hidden);
        assert!(wm.state.clients[anchor].state.is_hidden);
        assert!(wm.snap_pair_current(&backend).is_none());
    }
}
