//! Confirmed split pairs use pixel boundaries. Window identities, visibility
//! and the previous committed rectangles fence every subsequent operation.
use super::*;

impl SnapPairLayout {
    /// Global boundary coordinate between the left and right slots.
    pub(crate) fn split_x(self) -> i32 {
        if self.anchor_left {
            self.partner_rect.x
        } else {
            self.anchor_rect.x
        }
    }

    /// A pure pointer proposal. Presets share the exact integer boundaries
    /// used by snapping, including the extra pixel on odd output widths.
    pub(crate) fn with_split(mut self, pointer_x: i32) -> Self {
        let width = i64::from(self.work.w);
        let mut left =
            (i64::from(pointer_x) - i64::from(self.work.x)).clamp((width + 3) / 4, width * 3 / 4);
        let stops = [width / 3, width / 2, width * 2 / 3];
        if let Some(stop) = stops.into_iter().min_by_key(|stop| (left - stop).abs())
            && (left - stop).abs() <= 10
        {
            left = stop;
        }
        self.left_share = match stops
            .into_iter()
            .enumerate()
            .min_by_key(|(_, stop)| (left - stop).abs())
            .map(|(i, _)| i)
            .unwrap_or(1)
        {
            0 => SnapPairRatio::LeftThird,
            2 => SnapPairRatio::RightThird,
            _ => SnapPairRatio::Equal,
        };
        let left = left as i32;
        let first = Rect::new(self.work.x, self.work.y, left, self.work.h);
        let second = Rect::new(
            self.work.x + left,
            self.work.y,
            self.work.w - left,
            self.work.h,
        );
        [self.anchor_rect, self.partner_rect] = if self.anchor_left {
            [first, second]
        } else {
            [second, first]
        };
        self
    }
}

impl SnapPair {
    pub(crate) fn layout(self) -> SnapPairLayout {
        self.layout
    }
    /// Members in spatial left-to-right order, regardless of who was first.
    pub(crate) fn members(self) -> [ClientKey; 2] {
        if self.layout.anchor_left {
            [self.layout.anchor, self.partner]
        } else {
            [self.partner, self.layout.anchor]
        }
    }
    pub(crate) fn windows(self) -> [WindowId; 2] {
        if self.layout.anchor_left {
            [self.layout.anchor_window, self.partner_window]
        } else {
            [self.partner_window, self.layout.anchor_window]
        }
    }
    pub(crate) fn minimized(self) -> bool {
        self.minimized
    }
}

impl Jwm {
    pub(super) fn snap_pair_valid(&self, pair: &SnapPair, backend: &dyn Backend) -> bool {
        if !crate::config::CONFIG.load().behavior().snap_assist
            || self.maximize_work_area(pair.layout.monitor) != Some(pair.layout.work)
            || self.monitor_key_is_locked(pair.layout.monitor)
        {
            return false;
        }
        let identities = [
            (
                pair.layout.anchor,
                pair.layout.anchor_window,
                pair.layout.anchor_origin,
            ),
            (pair.partner, pair.partner_window, pair.partner_origin),
        ];
        let mut overlap = None;
        for (key, window, origin) in identities {
            let Some(client) = self.state.clients.get(key) else {
                return false;
            };
            if !ordinary_pair_client(client, pair.minimized)
                || client.state.is_hidden != pair.minimized
                || client.win != window
                || self.wintoclient(window) != Some(key)
                || client.mon != Some(pair.layout.monitor)
                || self.scratchpads.values().any(|&k| k == key)
            {
                return false;
            }
            let current = if pair.minimized {
                client
                    .geometry
                    .hidden_restore_rect
                    .unwrap_or_else(|| live_rect(client))
            } else {
                live_rect(client)
            };
            if current != origin {
                return false;
            }
            let monitor = &self.state.monitors[pair.layout.monitor];
            let tags = client.state.tags & monitor.get_active_tags();
            if tags == 0 {
                return false;
            }
            overlap = Some(overlap.map_or(tags, |old| old & tags));
            let outer = if key == pair.layout.anchor {
                pair.layout.anchor_rect
            } else {
                pair.layout.partner_rect
            };
            if content_rect(outer, client.geometry.border_w, backend.has_compositor())
                != Some(origin)
            {
                return false;
            }
        }
        overlap.is_some_and(|tags| tags != 0)
    }

    pub(crate) fn snap_pair_current(&self, backend: &dyn Backend) -> Option<SnapPair> {
        self.features
            .snap_pair
            .filter(|pair| self.snap_pair_valid(pair, backend))
    }

    /// Reconcile ownership separately from reads used by the renderer.
    pub(crate) fn reconcile_snap_pair(&mut self, backend: &dyn Backend) -> bool {
        let stale = self.features.snap_pair.is_some() && self.snap_pair_current(backend).is_none();
        if stale {
            self.features.snap_pair = None;
        }
        stale
    }

    pub(crate) fn preview_snap_pair(
        &self,
        backend: &dyn Backend,
        pointer_x: i32,
    ) -> Option<SnapPairLayout> {
        let pair = self.snap_pair_current(backend)?;
        (!pair.minimized).then(|| pair.layout.with_split(pointer_x))
    }

    /// Both clients are constrained before either is configured. A changed
    /// anchor or partner invalidates the old proposal rather than retargeting.
    pub(crate) fn commit_snap_pair(
        &mut self,
        backend: &mut dyn Backend,
        plan: &SnapPairLayout,
    ) -> Result<bool> {
        let Some(pair) = self.snap_pair_current(backend).filter(|p| !p.minimized) else {
            return Ok(false);
        };
        if plan.monitor != pair.layout.monitor
            || plan.anchor != pair.layout.anchor
            || plan.anchor_window != pair.layout.anchor_window
            || plan.anchor_origin != pair.layout.anchor_origin
            || plan.work != pair.layout.work
            || plan.anchor_left != pair.layout.anchor_left
        {
            return Ok(false);
        }
        let check = pair.layout.with_split(plan.split_x());
        if check.anchor_rect != plan.anchor_rect || check.partner_rect != plan.partner_rect {
            return Ok(false);
        }
        let Some(first) =
            self.snap_assist_content(backend, pair.layout.anchor, plan.anchor_rect)?
        else {
            return Ok(false);
        };
        let Some(second) = self.snap_assist_content(backend, pair.partner, plan.partner_rect)?
        else {
            return Ok(false);
        };
        let old = [pair.layout.anchor, pair.partner]
            .map(|key| (key, self.state.clients[key].geometry.clone()));
        for (key, rect) in [(pair.layout.anchor, first), (pair.partner, second)] {
            if let Err(e) = self.resizeclient(backend, key, rect.x, rect.y, rect.w, rect.h) {
                self.restore_snap_assist_geometry(backend, &old);
                return Err(e);
            }
        }
        let mut updated = *plan;
        updated.anchor_origin = first;
        self.features.snap_pair = Some(SnapPair {
            layout: updated,
            partner_origin: second,
            previous_split: if updated.split_x() != pair.layout.split_x() {
                Some(pair.layout.split_x())
            } else {
                pair.previous_split
            },
            ..pair
        });
        for (key, _) in old {
            self.snap_restore_guards.remove(&key);
            let g = &mut self.state.clients[key].geometry;
            (g.floating_x, g.floating_y, g.floating_w, g.floating_h) = (g.x, g.y, g.w, g.h);
            self.broadcast_window_state_ipc(backend, key);
        }
        Ok(true)
    }

    /// History is exposed only while both original members still own their
    /// confirmed frames. A minimized pair retains it for its next restore.
    pub(crate) fn snap_pair_previous_split(&self, backend: &dyn Backend) -> Option<i32> {
        self.snap_pair_current(backend)?.previous_split
    }

    /// Repeated recall toggles between the two most recently confirmed
    /// boundaries. Rejected size hints never consume the saved choice.
    pub(crate) fn recall_snap_pair(&mut self, backend: &mut dyn Backend) -> Result<bool> {
        let Some(pair) = self
            .snap_pair_current(backend)
            .filter(|pair| !pair.minimized)
        else {
            return Ok(false);
        };
        let Some(split) = pair.previous_split else {
            return Ok(false);
        };
        self.commit_snap_pair(backend, &pair.layout.with_split(split))
    }

    pub(crate) fn swap_snap_pair(&mut self, backend: &mut dyn Backend) -> Result<bool> {
        let Some(pair) = self.snap_pair_current(backend).filter(|p| !p.minimized) else {
            return Ok(false);
        };
        let mut plan = pair.layout;
        plan.anchor_left = !plan.anchor_left;
        [plan.anchor_rect, plan.partner_rect] = [plan.partner_rect, plan.anchor_rect];
        let Some(first) = self.snap_assist_content(backend, plan.anchor, plan.anchor_rect)? else {
            return Ok(false);
        };
        let Some(second) = self.snap_assist_content(backend, pair.partner, plan.partner_rect)?
        else {
            return Ok(false);
        };
        let old =
            [plan.anchor, pair.partner].map(|key| (key, self.state.clients[key].geometry.clone()));
        for (key, rect) in [(plan.anchor, first), (pair.partner, second)] {
            if let Err(e) = self.resizeclient(backend, key, rect.x, rect.y, rect.w, rect.h) {
                self.restore_snap_assist_geometry(backend, &old);
                return Err(e);
            }
        }
        plan.anchor_origin = first;
        self.features.snap_pair = Some(SnapPair {
            layout: plan,
            partner_origin: second,
            ..pair
        });
        for (key, _) in old {
            let g = &mut self.state.clients[key].geometry;
            (g.floating_x, g.floating_y, g.floating_w, g.floating_h) = (g.x, g.y, g.w, g.h);
            self.broadcast_window_state_ipc(backend, key);
        }
        Ok(true)
    }

    pub(crate) fn minimize_snap_pair(
        &mut self,
        backend: &mut dyn Backend,
        minimized: bool,
    ) -> Result<bool> {
        let Some(pair) = self.snap_pair_current(backend) else {
            return Ok(false);
        };
        if pair.minimized == minimized {
            return Ok(true);
        }
        let [first, second] = pair.members();
        self.features.snap_pair = None;
        if let Err(error) = self.set_client_minimized(backend, first, minimized) {
            self.features.snap_pair = Some(pair);
            return Err(error);
        }
        if self
            .state
            .clients
            .get(first)
            .is_none_or(|client| client.state.is_hidden != minimized)
        {
            self.features.snap_pair = self.snap_pair_valid(&pair, backend).then_some(pair);
            return Ok(false);
        }
        if let Err(error) = self.set_client_minimized(backend, second, minimized) {
            let _ = self.set_client_minimized(backend, first, !minimized);
            self.features.snap_pair = self.snap_pair_valid(&pair, backend).then_some(pair);
            return Err(error);
        }
        let updated = SnapPair { minimized, ..pair };
        if !self.snap_pair_valid(&updated, backend) {
            let _ = self.set_client_minimized(backend, second, !minimized);
            let _ = self.set_client_minimized(backend, first, !minimized);
            self.features.snap_pair = self.snap_pair_valid(&pair, backend).then_some(pair);
            return Ok(false);
        }
        self.features.snap_pair = Some(updated);
        Ok(true)
    }
}
