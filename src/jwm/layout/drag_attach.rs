// Drag-and-snap re-attach: dropping a dragged window near a monitor edge
// inserts it back into the current layout at the slot under the pointer,
// instead of leaving it as a floating half-screen window.
//
// The slot is found by simulation: the pure layout calculators take an
// ordered client list, so we insert the dragged client at every possible
// index, run the current layout's calculator, and keep the index whose
// resulting rect contains the pointer. Fibonacci's bottom-right spiral cell,
// grid cells, bstack columns … all fall out of the same mechanism.

mod assist;
mod restore;
pub(crate) use assist::{
    SavedSnapPair, SavedSnapPairError, SavedSnapPairRestore, SnapPair, SnapPairIdentity,
    SnapPairLayout, SnapPairRatio,
};
pub(crate) use restore::SnapReturns;

use super::helpers::tiled_client_border_width;
use crate::backend::api::{Backend, MaximizeAxes, NetWmAction};
use crate::backend::common_define::Mods;
use crate::config::CONFIG;
use crate::core::layout::{
    self as core_layout, LayoutClient, LayoutEnum, LayoutParams, LayoutResult,
};
use crate::core::maximize::{MaximizeOrigin, requested_axes};
use crate::core::models::{ClientKey, MonitorKey};
use crate::core::types::Rect;
use crate::jwm::{Jwm, WMArgEnum};
use log::{error, info};

/// FULLSCREEN layout alone uses the physical output, just like its live arrange.
fn layout_attach_area(layout: &LayoutEnum, work: Rect, physical: Option<Rect>) -> Rect {
    if *layout == LayoutEnum::FULLSCREEN {
        physical.unwrap_or(work)
    } else {
        work
    }
}

/// Match apply's removal of the dragged key and cleanup of empty columns.
/// Read the first remaining client's live span, without reflowing the strip.
fn scrolling_spans_after_removal<K: Copy + PartialEq>(
    columns: &[Vec<K>],
    drag_key: K,
    span_of: impl FnMut(K) -> Option<(i32, i32)>,
) -> Vec<(i32, i32)> {
    columns
        .iter()
        .filter_map(|column| column.iter().copied().find(|&key| key != drag_key))
        .filter_map(span_of)
        .collect()
}

/// Edge-snap targets shared by the mouse drop below and the bindable
/// `snap_window` command: left/right halves, top-edge maximize, and the four
/// corner quarters. There is deliberately no plain `Top`/`Bottom` half — the
/// mouse path never snaps to the bottom edge, and the top edge maximizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SnapDirection {
    Left,
    Right,
    Maximize,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    LeftThird,
    CenterThird,
    RightThird,
    LeftTwoThirds,
    RightTwoThirds,
}

impl SnapDirection {
    /// The names accepted by the `snap_window` command, case-insensitively.
    /// The IPC dispatch in `crate::ipc` validates against the same list;
    /// both sides pin the accepted set in their tests.
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "left" => SnapDirection::Left,
            "right" => SnapDirection::Right,
            "maximize" => SnapDirection::Maximize,
            "top-left" => SnapDirection::TopLeft,
            "top-right" => SnapDirection::TopRight,
            "bottom-left" => SnapDirection::BottomLeft,
            "bottom-right" => SnapDirection::BottomRight,
            "left-third" => SnapDirection::LeftThird,
            "center-third" => SnapDirection::CenterThird,
            "right-third" => SnapDirection::RightThird,
            "left-two-thirds" => SnapDirection::LeftTwoThirds,
            "right-two-thirds" => SnapDirection::RightTwoThirds,
            _ => return None,
        })
    }

    pub(crate) fn as_name(self) -> &'static str {
        match self {
            SnapDirection::Left => "left",
            SnapDirection::Right => "right",
            SnapDirection::Maximize => "maximize",
            SnapDirection::TopLeft => "top-left",
            SnapDirection::TopRight => "top-right",
            SnapDirection::BottomLeft => "bottom-left",
            SnapDirection::BottomRight => "bottom-right",
            SnapDirection::LeftThird => "left-third",
            SnapDirection::CenterThird => "center-third",
            SnapDirection::RightThird => "right-third",
            SnapDirection::LeftTwoThirds => "left-two-thirds",
            SnapDirection::RightTwoThirds => "right-two-thirds",
        }
    }

    /// Parse a `snap_window` binding/IPC argument: exactly one direction
    /// string (a plain config string arrives as a one-element vector).
    /// Anything else is a caller error, never a silent no-op.
    pub(crate) fn from_arg(arg: &WMArgEnum) -> Result<Self, String> {
        let WMArgEnum::StringVec(values) = arg else {
            return Err(format!(
                "snap_window takes a direction string (\"left\", \"right\", \"maximize\", \"top-left\", \"top-right\", \"bottom-left\", \"bottom-right\", \"left-third\", \"center-third\", \"right-third\", \"left-two-thirds\", \"right-two-thirds\"), got {arg:?}"
            ));
        };
        let [name] = values.as_slice() else {
            return Err(format!(
                "snap_window takes exactly one direction, got {}",
                values.len()
            ));
        };
        Self::from_name(name).ok_or_else(|| {
            format!(
                "unknown snap direction {name:?}; expected \"left\", \"right\", \"maximize\", \"top-left\", \"top-right\", \"bottom-left\", \"bottom-right\", \"left-third\", \"center-third\", \"right-third\", \"left-two-thirds\", or \"right-two-thirds\""
            )
        })
    }
}

/// The snap geometry of the classic mouse float snap, extracted so the
/// keyboard command produces the same rect: left/right halves of `area` and
/// the four corner quarters. Callers pass the monitor **work area** (bar,
/// docks and tab bar excluded) so halves and quarters align with maximize.
/// Adjacent partitions share integer boundaries, including on odd-sized
/// work areas, so the right and bottom edges retain the remaining pixels.
///
/// `Maximize` still maps to the full `area` rect for its unit tests, but no
/// caller snaps to it any more: the top-edge drop and `snap_window maximize`
/// are real maximize requests through `Jwm::set_client_maximized`.
pub(crate) fn snap_rect(area: Rect, direction: SnapDirection) -> Rect {
    let half = area.w / 2;
    let height = area.h / 2;
    let third = area.w / 3;
    let two_thirds = ((i64::from(area.w) * 2) / 3) as i32;
    match direction {
        SnapDirection::Left => Rect::new(area.x, area.y, half, area.h),
        SnapDirection::Right => Rect::new(area.x + half, area.y, area.w - half, area.h),
        SnapDirection::Maximize => area,
        SnapDirection::TopLeft => Rect::new(area.x, area.y, half, height),
        SnapDirection::TopRight => Rect::new(area.x + half, area.y, area.w - half, height),
        SnapDirection::BottomLeft => Rect::new(area.x, area.y + height, half, area.h - height),
        SnapDirection::BottomRight => Rect::new(
            area.x + half,
            area.y + height,
            area.w - half,
            area.h - height,
        ),
        SnapDirection::LeftThird => Rect::new(area.x, area.y, third, area.h),
        SnapDirection::CenterThird => Rect::new(area.x + third, area.y, two_thirds - third, area.h),
        SnapDirection::RightThird => {
            Rect::new(area.x + two_thirds, area.y, area.w - two_thirds, area.h)
        }
        SnapDirection::LeftTwoThirds => Rect::new(area.x, area.y, two_thirds, area.h),
        SnapDirection::RightTwoThirds => Rect::new(area.x + third, area.y, area.w - third, area.h),
    }
}

fn precision_snap_direction(
    near: [bool; 4],
    x: i32,
    width: i32,
    shift: bool,
) -> Option<SnapDirection> {
    let [left, right, top, bottom] = near;
    if shift {
        if top {
            let width = width.max(1);
            return Some(if x < width / 3 {
                SnapDirection::LeftThird
            } else if i64::from(x) < i64::from(width) * 2 / 3 {
                SnapDirection::CenterThird
            } else {
                SnapDirection::RightThird
            });
        }
        if left {
            return Some(SnapDirection::LeftTwoThirds);
        }
        if right {
            return Some(SnapDirection::RightTwoThirds);
        }
    }
    float_snap_direction(left, right, top, bottom)
}

/// Map the near-edge booleans of a drop to its classic float-snap direction.
/// The corner hitbox is the overlap of the two near-edge bands: near one
/// horizontal and one vertical edge plans that corner's quarter, a lone edge
/// keeps the round-13 behavior (left/right halves, top maximizes, the bottom
/// edge has no zone). On a monitor smaller than twice the snap distance three
/// or four edges read "near" at once — the check order then keeps the
/// round-13 priority, left before right and top before bottom.
fn float_snap_direction(
    near_left: bool,
    near_right: bool,
    near_top: bool,
    near_bottom: bool,
) -> Option<SnapDirection> {
    if near_left && near_top {
        Some(SnapDirection::TopLeft)
    } else if near_right && near_top {
        Some(SnapDirection::TopRight)
    } else if near_left && near_bottom {
        Some(SnapDirection::BottomLeft)
    } else if near_right && near_bottom {
        Some(SnapDirection::BottomRight)
    } else if near_left {
        Some(SnapDirection::Left)
    } else if near_right {
        Some(SnapDirection::Right)
    } else if near_top {
        Some(SnapDirection::Maximize)
    } else {
        None
    }
}

/// Secondary targets from the same layout calculation used by a drop.
pub(crate) struct TilePreview {
    pub slot: usize,
    pub total: usize,
    pub peers: Vec<Rect>,
}

/// What a drop at the current pointer position would do.
pub(crate) enum DragSnapPlan {
    /// Keep the window floating and give it this rect (float layout, or a
    /// window that was floating before the drag started).
    Float { mon_key: MonitorKey, rect: Rect },
    /// Top-edge float drop: a real maximize (BOTH, MaximizeOrigin::User) of the
    /// dragged client on `mon_key`; `rect` is that monitor's outer work area,
    /// used only as the preview.
    Maximize { mon_key: MonitorKey, rect: Rect },
    /// Re-tile the window into the monitor's layout at this position in the
    /// tiled client order.
    Attach {
        mon_key: MonitorKey,
        tiled_index: usize,
        rect: Rect,
    },
    /// Scrolling layout: insert the window as a new column at this index.
    AttachScrolling {
        mon_key: MonitorKey,
        column_index: usize,
        rect: Rect,
    },
}

impl DragSnapPlan {
    pub(crate) fn preview_rect(&self) -> Rect {
        match self {
            DragSnapPlan::Float { rect, .. }
            | DragSnapPlan::Maximize { rect, .. }
            | DragSnapPlan::Attach { rect, .. }
            | DragSnapPlan::AttachScrolling { rect, .. } => *rect,
        }
    }

    /// The monitor a `Maximize` plan maximizes on. This module is private to
    /// `layout`, so policy tests elsewhere cannot name the variant.
    #[cfg(test)]
    pub(crate) fn maximize_monitor(&self) -> Option<MonitorKey> {
        match self {
            DragSnapPlan::Maximize { mon_key, .. } => Some(*mon_key),
            _ => None,
        }
    }
}

/// Among candidate (index, rect) slots, pick the one the pointer is in.
/// Containing rects win over non-containing ones; among containing rects the
/// smallest wins (fibonacci/tatami nest small cells inside the master's
/// bounding area, deck stacks previews), otherwise nearest center wins.
fn pick_best_candidate(candidates: &[(usize, Rect)], px: i32, py: i32) -> Option<(usize, Rect)> {
    candidates.iter().copied().min_by_key(|&(_, r)| {
        let (px, py) = (i64::from(px), i64::from(py));
        let (x, y) = (i64::from(r.x), i64::from(r.y));
        let contains =
            px >= x && px < x + i64::from(r.w.max(1)) && py >= y && py < y + i64::from(r.h.max(1));
        if contains {
            (false, i128::from(r.w) * i128::from(r.h))
        } else {
            let cx = x + i64::from(r.w / 2);
            let cy = y + i64::from(r.h / 2);
            let dx = i128::from(px - cx);
            let dy = i128::from(py - cy);
            // Keep priority separate from distance: even squared differences
            // across the full coordinate range cannot outrank containment.
            (true, dx * dx + dy * dy)
        }
    })
}

/// The layout calculators that share the plain (params, clients) signature.
fn layout_calc_fn(
    layout: &LayoutEnum,
) -> Option<fn(&LayoutParams, &[LayoutClient<ClientKey>]) -> Vec<LayoutResult<ClientKey>>> {
    Some(match *layout {
        LayoutEnum::TILE => core_layout::calculate_tile,
        LayoutEnum::MONOCLE => core_layout::calculate_monocle,
        LayoutEnum::FIBONACCI => core_layout::calculate_fibonacci,
        LayoutEnum::CENTERED_MASTER => core_layout::calculate_centered_master,
        LayoutEnum::BSTACK => core_layout::calculate_bstack,
        LayoutEnum::GRID => core_layout::calculate_grid,
        LayoutEnum::DECK => core_layout::calculate_deck,
        LayoutEnum::THREE_COL => core_layout::calculate_three_col,
        LayoutEnum::TATAMI => core_layout::calculate_tatami,
        LayoutEnum::FULLSCREEN => core_layout::calculate_fullscreen,
        LayoutEnum::VSTACK => core_layout::calculate_vstack,
        _ => return None,
    })
}

impl Jwm {
    pub(crate) fn float_snap_hint(
        &self,
        plan: &DragSnapPlan,
        monitor: MonitorKey,
    ) -> Option<crate::backend::api::SnapHint> {
        if !matches!(
            plan,
            DragSnapPlan::Float { .. } | DragSnapPlan::Maximize { .. }
        ) {
            return None;
        }
        let target = plan.preview_rect();
        let work = self.maximize_work_area(monitor)?;
        use crate::backend::api::{CompositorRect, SnapHint};
        Some(SnapHint {
            target: CompositorRect::new(
                target.x as f32,
                target.y as f32,
                target.w as f32,
                target.h as f32,
            ),
            work_area: CompositorRect::new(
                work.x as f32,
                work.y as f32,
                work.w as f32,
                work.h as f32,
            ),
        })
    }

    /// Modifier changes update the same plan while the pointer stays still.
    pub(crate) fn refresh_precision_snap_preview(&mut self, backend: &mut dyn Backend, mods: Mods) {
        let Some(ctl) = self.drag_ctl.filter(|ctl| {
            ctl.activated
                && matches!(
                    ctl.mode,
                    crate::jwm::mouse_handler::DragMode::MoveFloat
                        | crate::jwm::mouse_handler::DragMode::ClientMove
                )
        }) else {
            return;
        };
        if !backend.has_snap_preview_renderer() {
            return;
        }
        let (x, y) = self.last_mouse_root;
        if self.header_tag_drop(x, y).is_some() {
            return;
        }
        let (px, py) = (x.floor() as i32, y.floor() as i32);
        let plan = self.recttomon(backend, px, py).and_then(|monitor| {
            self.plan_drag_snap_with_mods(ctl.client, monitor, px, py, mods)
                .map(|plan| (monitor, plan))
        });
        if let Some((monitor, plan)) = plan {
            // Tiling insertion retains its own peer preview and policy.
            if matches!(
                plan,
                DragSnapPlan::Float { .. } | DragSnapPlan::Maximize { .. }
            ) {
                let rect = plan.preview_rect();
                backend.compositor_set_snap_preview(Some((
                    rect.x as f32,
                    rect.y as f32,
                    rect.w as f32,
                    rect.h as f32,
                )));
                backend.compositor_set_snap_hint(self.float_snap_hint(&plan, monitor));
            }
        } else {
            backend.compositor_set_snap_preview(None);
            backend.compositor_set_snap_hint(None);
        }
    }
    /// Plan what releasing the selected client's drag at root position
    /// (px, py) on `mon_key` should do. See [`Self::plan_drag_snap_for`].
    #[cfg(test)]
    pub(crate) fn plan_drag_snap(
        &self,
        mon_key: MonitorKey,
        px: i32,
        py: i32,
    ) -> Option<DragSnapPlan> {
        self.plan_drag_snap_for(self.get_selected_client_key()?, mon_key, px, py)
    }

    /// Plan what releasing `drag_key`'s drag at root position (px, py) on
    /// `mon_key` should do. Returns None when the pointer is outside every
    /// snap zone, i.e. the window simply stays floating where the user
    /// dropped it, when the client no longer exists, or when `mon_key` is
    /// behind a lock shade.
    ///
    /// Keyed by the dragged client rather than the selection: the keyboard
    /// stays free during a drag, and a mapped window or an activation can
    /// take focus from the window the user is still holding. The drop must
    /// still snap the held window, not the newly selected one.
    #[cfg(test)]
    pub(crate) fn plan_drag_snap_for(
        &self,
        drag_key: ClientKey,
        mon_key: MonitorKey,
        px: i32,
        py: i32,
    ) -> Option<DragSnapPlan> {
        self.plan_drag_snap_with_mods(drag_key, mon_key, px, py, Mods::empty())
    }

    pub(crate) fn plan_drag_snap_with_mods(
        &self,
        drag_key: ClientKey,
        mon_key: MonitorKey,
        px: i32,
        py: i32,
        mods: Mods,
    ) -> Option<DragSnapPlan> {
        self.state.clients.get(drag_key)?;
        // A drag begun on an unlocked output can be released over a shade.
        // Every snap moves the window onto that monitor, and maximize and
        // attach also select it there: focus would land on a window nobody
        // can see. No zone, and no preview, over a locked monitor.
        if self.monitor_key_is_locked(mon_key) {
            return None;
        }
        let snap_dist = CONFIG.load().snap() as i32;

        let (mx, my, mw, mh) = self.monitor_rect(mon_key);
        let mw = mw as i32;
        let mh = mh as i32;

        let near_left = px - mx < snap_dist;
        let near_right = (mx + mw) - px < snap_dist;
        let near_top = py - my < snap_dist;
        let near_bottom = (my + mh) - py < snap_dist;

        let attach_eligible = self
            .state
            .clients
            .get(drag_key)
            .map(|c| {
                // Mirror reclaim_drag_floating: only drag-induced floats go
                // back to tiling; design floats keep the classic float snap.
                c.state.is_drag_floating
                    && !c.state.is_fixed
                    && !c.state.is_fullscreen
                    && !c.state.is_pip
                    && !c.state.is_dock
                    && !c.state.is_sticky
                    && !c.state.is_swallowed
            })
            .unwrap_or(false);

        let layout = self.state.monitors.get(mon_key).map(|m| (*m.lt).clone())?;

        if attach_eligible && layout.is_tile() {
            // All four edges (and thus corners) are attach zones.
            if !(near_left || near_right || near_top || near_bottom) {
                return None;
            }
            if layout == LayoutEnum::SCROLLING {
                return self.plan_scrolling_attach(mon_key, drag_key, px);
            }
            return self.plan_layout_attach(mon_key, drag_key, &layout, px, py);
        }

        // Classic float snap: left/right halves, top edge maximizes, and a
        // corner drop (near one horizontal and one vertical edge) plans that
        // corner's quarter. The bottom edge alone has no zone.
        let direction = precision_snap_direction(
            [near_left, near_right, near_top, near_bottom],
            px.saturating_sub(mx),
            mw,
            mods.contains(Mods::SHIFT),
        )?;
        if direction == SnapDirection::Maximize {
            // Only a window a user maximize can take gets the zone, so the
            // preview never promises what the drop will not do: a fixed-size
            // window or a dock refuses the maximize, and a PiP window would
            // stay small with the maximized state published on it (and its
            // PiP return slot retargeted to the work area). Those drops
            // leave the window where it was released.
            let maximizable = self.state.clients.get(drag_key).is_some_and(|c| {
                !c.state.is_pip && !c.state.is_fixed && !c.state.is_dock && !c.state.is_fullscreen
            });
            if !maximizable {
                return None;
            }
            // A real maximize, so the window fills the work area (not the
            // bar's pixels), carries the EWMH/xdg maximized state, and a
            // later unmaximize returns it to the pre-drop rect. The preview
            // is the outer work area the maximized window will cover.
            return Some(DragSnapPlan::Maximize {
                mon_key,
                rect: self.maximize_work_area(mon_key)?,
            });
        }
        // Edge hit-tests stay on the outer monitor (`m_*` above); the settled
        // half/quarter fills the work area so it does not cover the bar.
        let area = self.maximize_work_area(mon_key)?;
        let rect = snap_rect(area, direction);
        Some(DragSnapPlan::Float { mon_key, rect })
    }

    /// Plan a reorder drop for a window that stayed tiled through its drag:
    /// the whole monitor is a drop zone and the plan is always an attach at
    /// the layout slot under the pointer. Returns None when the monitor's
    /// layout is not a tiling one, the client cannot be re-slotted, or the
    /// monitor is behind a lock shade (see [`Self::plan_drag_snap_for`]).
    pub(crate) fn plan_drag_reorder(
        &self,
        drag_key: ClientKey,
        mon_key: MonitorKey,
        px: i32,
        py: i32,
    ) -> Option<DragSnapPlan> {
        if self.monitor_key_is_locked(mon_key) {
            return None;
        }
        let eligible = self
            .state
            .clients
            .get(drag_key)
            .map(|c| {
                !c.state.is_floating
                    && !c.state.is_fixed
                    && !c.state.is_fullscreen
                    && !c.state.is_pip
                    && !c.state.is_dock
                    && !c.state.is_sticky
                    && !c.state.is_swallowed
            })
            .unwrap_or(false);
        if !eligible {
            return None;
        }

        let layout = self.state.monitors.get(mon_key).map(|m| (*m.lt).clone())?;
        if !layout.is_tile() {
            return None;
        }
        if layout == LayoutEnum::SCROLLING {
            return self.plan_scrolling_attach(mon_key, drag_key, px);
        }
        self.plan_layout_attach(mon_key, drag_key, &layout, px, py)
    }

    pub(crate) fn plan_drag_reorder_preview(
        &self,
        drag_key: ClientKey,
        mon_key: MonitorKey,
        px: i32,
        py: i32,
    ) -> Option<(DragSnapPlan, Option<TilePreview>)> {
        let plan = self.plan_drag_reorder(drag_key, mon_key, px, py)?;
        let preview = self.tile_preview(drag_key, &plan);
        Some((plan, preview))
    }

    pub(crate) fn plan_drag_snap_preview_with_mods(
        &self,
        drag_key: ClientKey,
        mon_key: MonitorKey,
        px: i32,
        py: i32,
        mods: Mods,
    ) -> Option<(DragSnapPlan, Option<TilePreview>)> {
        let plan = self.plan_drag_snap_with_mods(drag_key, mon_key, px, py, mods)?;
        let preview = self.tile_preview(drag_key, &plan);
        Some((plan, preview))
    }

    /// Recalculate only the winning candidate. Scrolling columns and transfers
    /// keep the primary cue until their specialized layout can expose peers.
    fn tile_preview(&self, drag_key: ClientKey, plan: &DragSnapPlan) -> Option<TilePreview> {
        let DragSnapPlan::Attach {
            mon_key,
            tiled_index,
            rect: primary,
        } = plan
        else {
            return None;
        };
        if self.monitor_key_is_locked(*mon_key) {
            return None;
        }
        let same_output = self.state.clients.get(drag_key)?.mon == Some(*mon_key);
        let monitor = self.state.monitors.get(*mon_key)?;
        let layout = monitor.lt.as_ref();
        let calc = layout_calc_fn(layout)?;
        let (params, mut sim, drag) = self.attach_simulation(*mon_key, drag_key, layout);
        let area = params.screen_area;
        sim.insert((*tiled_index).min(sim.len()), drag);
        let total = sim.len();
        if !same_output {
            return Some(TilePreview {
                slot: tiled_index + 1,
                total,
                peers: Vec::new(),
            });
        }
        let results = self.attach_results(*mon_key, &params, &sim, calc);
        // A changed configuration must never advertise a different main slot.
        if results.iter().find(|r| r.key == drag_key)?.rect != *primary {
            return None;
        }
        let mut peers = Vec::new();
        for result in results {
            if result.key == drag_key {
                continue;
            }
            let Some(client) = self.state.clients.get(result.key) else {
                continue;
            };
            let g = &client.geometry;
            let old = Rect::new(g.x, g.y, g.w, g.h);
            let r = result.rect;
            let inside = i64::from(r.x) >= i64::from(area.x)
                && i64::from(r.y) >= i64::from(area.y)
                && i64::from(r.x) + i64::from(r.w) <= i64::from(area.x) + i64::from(area.w)
                && i64::from(r.y) + i64::from(r.h) <= i64::from(area.y) + i64::from(area.h);
            let overlap = i64::from(r.x) < i64::from(primary.x) + i64::from(primary.w)
                && i64::from(primary.x) < i64::from(r.x) + i64::from(r.w)
                && i64::from(r.y) < i64::from(primary.y) + i64::from(primary.h)
                && i64::from(primary.y) < i64::from(r.y) + i64::from(r.h);
            if old != r && inside && !overlap && r.w > 0 && r.h > 0 && !peers.contains(&r) {
                peers.push(r);
                if peers.len() == 12 {
                    break;
                }
            }
        }
        Some(TilePreview {
            slot: tiled_index + 1,
            total,
            peers,
        })
    }

    /// Arrange retains a live anchor's normalized resize across reordering.
    /// Use the same pure resize planner without refreshing mutable WM state.
    /// A normal drag needs only the saved intent, not a copy of every frame.
    fn attach_results(
        &self,
        mon: MonitorKey,
        params: &LayoutParams,
        sim: &[LayoutClient<ClientKey>],
        calc: fn(&LayoutParams, &[LayoutClient<ClientKey>]) -> Vec<LayoutResult<ClientKey>>,
    ) -> Vec<LayoutResult<ClientKey>> {
        use crate::core::master_resize::{self, ResizeFrame};
        use crate::jwm::geometry::GeometryConstraints;
        let results = calc(params, sim);
        let Some(scope) = self.layout_resize_scope(mon) else {
            return results;
        };
        let Some(context) = self
            .state
            .monitors
            .get(mon)
            .and_then(|m| m.layout_resizes.get(&scope))
        else {
            return results;
        };
        let intent = if context.drag_snapshot.is_some() {
            // A topology change can cancel an in-flight resize and restore
            // its original intent. Simulate this uncommon transition only.
            let mut snapshot = context.clone();
            snapshot.sync(
                sim.iter().map(|c| c.key).collect(),
                params.screen_area,
                params.gap,
                Vec::new(),
            );
            snapshot.sync_groups(Vec::new());
            snapshot.intent
        } else if sim.len() == 1 && context.topology.len() > 1 {
            None
        } else {
            context.intent
        };
        let Some(intent) = intent else {
            return results;
        };
        let frames: Vec<_> = results
            .iter()
            .map(|r| ResizeFrame {
                client: r.key,
                rect: r.rect,
                border: self
                    .state
                    .clients
                    .get(r.key)
                    .map_or(0, |c| c.geometry.border_w),
            })
            .collect();
        let Some(anchor) = frames.iter().find(|f| f.client == intent.client) else {
            return results;
        };
        let start = master_resize::intent_from_rect(
            anchor.client,
            anchor.rect,
            params.screen_area,
            params.gap,
            anchor.border,
        );
        let hints_enabled = CONFIG.load().behavior().resize_hints;
        let fit = |key, w, h| {
            if !hints_enabled {
                return (w, h);
            }

            self.state.clients.get(key).map_or((w, h), |c| {
                GeometryConstraints::calculate_constrained_size(w, h, &c.size_hints)
            })
        };
        master_resize::bounded_plan(params.screen_area, params.gap, &frames, start, intent, &fit)
            .map_or(results, |(_, plan)| {
                plan.into_iter()
                    .map(|f| LayoutResult {
                        key: f.client,
                        rect: f.rect,
                    })
                    .collect()
            })
    }

    /// Shared preparation keeps the primary insertion target and the
    /// secondary cue on identical work-area, gap and decoration policies.
    fn attach_simulation(
        &self,
        mon_key: MonitorKey,
        drag_key: ClientKey,
        layout: &LayoutEnum,
    ) -> (
        LayoutParams,
        Vec<LayoutClient<ClientKey>>,
        LayoutClient<ClientKey>,
    ) {
        let (wx, wy, ww, wh, m_fact, n_master, _, _) = self.get_monitor_info(mon_key);
        let work_area = self
            .monitor_work_area(mon_key)
            .unwrap_or(Rect::new(wx, wy, ww, wh));
        let physical_area = self.state.monitors.get(mon_key).map(|monitor| {
            let geometry = &monitor.geometry;
            Rect::new(geometry.m_x, geometry.m_y, geometry.m_w, geometry.m_h)
        });
        let screen_area = layout_attach_area(layout, work_area, physical_area);

        // Mirror apply_smart_borders: a lone window keeps both the ring and
        // the outer gap so decorations are not clipped at the output edge.
        let cfg = CONFIG.load();
        let configured_border = cfg.border_px() as i32;
        let border_for = |key| {
            tiled_client_border_width(
                configured_border,
                self.state
                    .clients
                    .get(key)
                    .is_some_and(|c| c.state.no_decorations),
            )
        };
        let monitor_gap = self
            .state
            .monitors
            .get(mon_key)
            .map(|m| m.layout.gap)
            .unwrap_or_else(|| cfg.layout_gap());
        let params = LayoutParams {
            screen_area,
            n_master,
            m_fact,
            gap: monitor_gap,
        };

        let drag_factor = self
            .state
            .clients
            .get(drag_key)
            .map(|c| c.state.client_fact)
            .unwrap_or(1.0);

        // Simulate without the dragged client: it is absent already when the
        // drag floated it, and must be pulled out for a reorder drag where it
        // is still tiled.
        let clients = self
            .tileable_clients(mon_key)
            .filter(|tile| tile.key != drag_key)
            .map(|tile| LayoutClient {
                border_w: border_for(tile.key),
                ..tile
            })
            .collect();
        (
            params,
            clients,
            LayoutClient {
                key: drag_key,
                factor: drag_factor,
                border_w: border_for(drag_key),
            },
        )
    }

    /// Simulate the layout with the dragged client inserted at every index of
    /// the tiled order and keep the index whose rect lands under the pointer.
    fn plan_layout_attach(
        &self,
        mon_key: MonitorKey,
        drag_key: ClientKey,
        layout: &LayoutEnum,
        px: i32,
        py: i32,
    ) -> Option<DragSnapPlan> {
        let calc = layout_calc_fn(layout)?;

        let (params, tiled, drag) = self.attach_simulation(mon_key, drag_key, layout);
        let count = tiled.len() + 1;

        // vstack always shows the focused client as master, and after the
        // drop the dragged client is the focused one — only index 0 is honest.
        let slots = if *layout == LayoutEnum::VSTACK {
            1
        } else {
            count
        };
        // Walk the dragged item through one reusable simulation buffer.
        let mut sim = tiled;
        sim.insert(0, drag);
        let mut candidates = Vec::with_capacity(slots);
        for index in 0..slots {
            if index > 0 {
                sim.swap(index - 1, index);
            }
            if let Some(result) = self
                .attach_results(mon_key, &params, &sim, calc)
                .into_iter()
                .find(|r| r.key == drag_key)
            {
                candidates.push((index, result.rect));
            }
        }

        pick_best_candidate(&candidates, px, py).map(|(tiled_index, rect)| DragSnapPlan::Attach {
            mon_key,
            tiled_index,
            rect,
        })
    }

    /// Scrolling layout: the drop point picks a column boundary; the window
    /// becomes its own column there.
    fn plan_scrolling_attach(
        &self,
        mon_key: MonitorKey,
        drag_key: ClientKey,
        px: i32,
    ) -> Option<DragSnapPlan> {
        let (wx, wy, ww, wh, m_fact, _, _, _) = self.get_monitor_info(mon_key);
        let area = self
            .monitor_work_area(mon_key)
            .unwrap_or(Rect::new(wx, wy, ww, wh));

        // Keep surviving columns' live coordinates, including CSD content widths.
        // A standalone dragged column disappears before the insertion index applies.
        let spans: Vec<(i32, i32)> = self
            .scrolling_state_for_monitor(mon_key)
            .map(|state| {
                scrolling_spans_after_removal(&state.columns, drag_key, |key| {
                    self.state
                        .clients
                        .get(key)
                        .map(|c| (c.geometry.x, c.geometry.x + c.geometry.w))
                })
            })
            .unwrap_or_default();

        let column_index = spans
            .iter()
            .filter(|&&(left, right)| (left + right) / 2 < px)
            .count();

        let strip_w = ((area.w as f32) * m_fact.clamp(0.1, 1.0)).max(1.0) as i32;
        let boundary_x = if column_index < spans.len() {
            spans[column_index].0
        } else {
            spans.last().map(|&(_, right)| right).unwrap_or(area.x)
        };
        let rect = Rect::new(
            (boundary_x - strip_w / 2).clamp(area.x, (area.x + area.w - strip_w).max(area.x)),
            area.y,
            strip_w,
            area.h,
        );

        Some(DragSnapPlan::AttachScrolling {
            mon_key,
            column_index,
            rect,
        })
    }

    /// Execute a drop plan produced by [`Self::plan_drag_snap`]. Only a
    /// successful floating placement can offer a partner after settling.
    pub(crate) fn apply_drag_snap(
        &mut self,
        backend: &mut dyn Backend,
        drag_key: ClientKey,
        plan: DragSnapPlan,
    ) -> bool {
        // The planners refuse a locked monitor, but a plan made before a lock
        // landed must not select a monitor behind the shade either: skip it,
        // as if the drop had been outside every zone.
        let mon_key = match &plan {
            DragSnapPlan::Float { mon_key, .. }
            | DragSnapPlan::Maximize { mon_key, .. }
            | DragSnapPlan::Attach { mon_key, .. }
            | DragSnapPlan::AttachScrolling { mon_key, .. } => *mon_key,
        };
        if !self.state.monitors.contains_key(mon_key) || self.monitor_key_is_locked(mon_key) {
            info!(
                "[apply_drag_snap] monitor {:?} unavailable, dropped client {:?} stays put",
                mon_key, drag_key
            );
            return false;
        }
        let floating = matches!(plan, DragSnapPlan::Float { .. });
        match plan {
            DragSnapPlan::Float { rect, .. } => {
                self.unmaximize_dropped_client(backend, drag_key);
                if let Err(e) = self.apply_float_snap_rect(backend, drag_key, rect) {
                    error!("Could not place floating window {drag_key:?}: {e}");
                    return false;
                }
            }
            DragSnapPlan::Maximize { mon_key, .. } => {
                // PiP windows ignore maximize, as in `snap_window`. The
                // planner offers them no zone, but a plan made before the
                // window entered PiP can still arrive here.
                if self
                    .state
                    .clients
                    .get(drag_key)
                    .is_none_or(|c| c.state.is_pip)
                {
                    return false;
                }
                let source_mon = self.state.clients.get(drag_key).and_then(|c| c.mon);
                if source_mon != Some(mon_key) {
                    self.sendmon(backend, Some(drag_key), Some(mon_key));
                    // sendmon refocuses the source monitor; the dropped
                    // window is the one the user is holding, so keep it
                    // selected on its new monitor, as attach does.
                    self.state.sel_mon = Some(mon_key);
                    let _ = self.focus(backend, Some(drag_key));
                }
                if let Err(e) = self.set_client_maximized(
                    backend,
                    drag_key,
                    MaximizeAxes::BOTH,
                    MaximizeOrigin::User,
                ) {
                    error!(
                        "[apply_drag_snap] could not maximize dropped client {:?}: {}",
                        drag_key, e
                    );
                }
            }
            DragSnapPlan::Attach {
                mon_key,
                tiled_index,
                ..
            } => {
                self.unmaximize_dropped_client(backend, drag_key);
                self.attach_dragged_client(backend, drag_key, mon_key, |jwm| {
                    // Anchor before mutating: the monitor_clients position of
                    // the tiled client currently holding the target index.
                    // The dragged client is skipped to mirror the plan's
                    // simulation (it is still tiled during a reorder drag).
                    jwm.tileable_clients(mon_key)
                        .filter(|tile| tile.key != drag_key)
                        .nth(tiled_index)
                        .map(|tile| tile.key)
                });
            }
            DragSnapPlan::AttachScrolling {
                mon_key,
                column_index,
                ..
            } => {
                self.unmaximize_dropped_client(backend, drag_key);
                let width_factor = self
                    .scrolling_default_column_width_for_client(drag_key)
                    .unwrap_or(1.0);
                self.attach_dragged_client(backend, drag_key, mon_key, |_| None);
                if let Some(state) = self.scrolling_state_for_monitor_mut_or_default(mon_key) {
                    state.ensure_column_metadata();
                    for col in &mut state.columns {
                        col.retain(|&k| k != drag_key);
                    }
                    state.retain_non_empty_columns();
                    let index = column_index.min(state.columns.len());
                    state.columns.insert(index, vec![drag_key]);
                    state.column_width_factors.insert(index, width_factor);
                    state.focused_clients.insert(index, Some(drag_key));
                    state.focused_column = Some(index);
                    self.arrange(backend, Some(mon_key));
                }
            }
        }
        if let Some(mk) = self.state.clients.get(drag_key).and_then(|c| c.mon) {
            self.broadcast_monitor_bar_ipc(backend, mk);
        }
        floating
    }

    /// Defensive: drag activation already unmaximizes in place, but a drop
    /// that moves or re-tiles a window must never leave maximize owning its
    /// geometry, or the next arrange would refit it back to the work area.
    fn unmaximize_dropped_client(&mut self, backend: &mut dyn Backend, drag_key: ClientKey) {
        let realized = self
            .state
            .clients
            .get(drag_key)
            .is_some_and(|c| c.state.is_maximize_realized());
        if realized && let Err(e) = self.unmaximize_in_place(backend, drag_key) {
            error!(
                "[apply_drag_snap] could not unmaximize dropped client {:?}: {}",
                drag_key, e
            );
        }
    }

    /// Move/resize a floating client to a snap rect (outer geometry including
    /// the border) through the same hint-respecting path a mouse drop uses.
    fn apply_float_snap_rect(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
        rect: Rect,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let client = self
            .state
            .clients
            .get(client_key)
            .ok_or("missing snap client")?;
        let content =
            assist::content_rect(rect, client.geometry.border_w, backend.has_compositor())
                .ok_or("snap area too small for window border")?;
        self.configure_snap_geometry(backend, client_key, content)?;
        // Half / quarter snaps (keyboard and mouse drop) change geometry
        // without a maximize commit; push WindowInfo so bars need not poll.
        self.broadcast_window_state_ipc(backend, client_key);
        Ok(())
    }

    /// `snap_window` command: the keyboard/IPC form of dropping a dragged
    /// window on a monitor edge — snap the focused window to a half or a
    /// corner quarter, using the same geometry as the mouse float snap, or
    /// toggle a real maximize with `maximize`.
    ///
    /// `maximize` requests `requested_axes(current, Toggle, BOTH)` with
    /// origin `User`: a restored window fills its monitor's work area and
    /// publishes the maximized state; a maximized one returns to its
    /// pre-maximize rect. PiP windows ignore it, like `togglemaximize`.
    /// Any other direction on a maximized window first drops maximize in
    /// place, so the snapped rect is not refitted away by the next arrange.
    ///
    /// Snapping is a floating-geometry operation: a focused *tiled* window is
    /// a deliberate no-op (tile it to floating first with `togglefloating`),
    /// as are a fullscreen window, an empty focus, or a missing monitor. A
    /// malformed direction argument is an error, never a no-op.
    pub(crate) fn snap_window(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let direction = SnapDirection::from_arg(arg)?;

        let Some(client_key) = self.get_selected_client_key() else {
            return Ok(());
        };
        let Some(client) = self.state.clients.get(client_key) else {
            return Ok(());
        };
        if !client.state.is_floating || client.state.is_fullscreen {
            return Ok(());
        }
        let Some(mon_key) = client.mon.or(self.state.sel_mon) else {
            return Ok(());
        };

        if self.apply_linked_snap(backend, client_key, direction)? {
            return Ok(());
        }
        let Some(client) = self.state.clients.get(client_key) else {
            return Ok(());
        };

        if direction == SnapDirection::Maximize {
            if client.state.is_pip {
                return Ok(());
            }
            let next = requested_axes(
                client.state.maximized_axes(),
                NetWmAction::Toggle,
                MaximizeAxes::BOTH,
            );
            info!(
                "[snap_window] maximize toggle on client {:?} -> {:?}",
                client_key, next
            );
            self.set_client_maximized(backend, client_key, next, MaximizeOrigin::User)?;
            return Ok(());
        }

        let previous_restore = client
            .state
            .is_maximize_realized()
            .then_some(client.geometry.maximize_restore_rect)
            .flatten();
        let before = previous_restore.unwrap_or_else(|| assist::live_rect(client));
        self.snap_restore_guards.remove(&client_key);
        if client.state.is_maximize_realized() {
            self.unmaximize_in_place(backend, client_key)?;
        }

        let Some(area) = self.maximize_work_area(mon_key) else {
            return Ok(());
        };
        let rect = snap_rect(area, direction);
        info!(
            "[snap_window] snapping client {:?} {} -> {:?}",
            client_key,
            direction.as_name(),
            rect
        );
        self.apply_float_snap_rect(backend, client_key, rect)?;
        self.remember_float_snap(client_key, mon_key, before);
        if let Some(restore) = previous_restore {
            self.guard_snap_restore(client_key, restore);
        }

        // Remember the snapped geometry as the floating geometry a later
        // tile→float toggle restores — the state-side half of what
        // sync_focused_floating_geometry does after a mouse drop (a backend
        // round-trip here could read the animation's starting rect instead).
        self.save_snap_geometry(client_key);
        Ok(())
    }

    /// Shared attach tail: move to the target monitor if needed, drop the
    /// floating state, put the client back among the tiled group (before
    /// `anchor`, or at the tiled/floating boundary), then re-arrange.
    fn attach_dragged_client(
        &mut self,
        backend: &mut dyn Backend,
        drag_key: ClientKey,
        mon_key: MonitorKey,
        anchor_of: impl Fn(&Self) -> Option<ClientKey>,
    ) {
        if self.state.clients.get(drag_key).and_then(|c| c.mon) != Some(mon_key) {
            self.sendmon(backend, Some(drag_key), Some(mon_key));
        }
        let anchor = anchor_of(self);

        if let Some(client) = self.state.clients.get_mut(drag_key) {
            // Remember where the user left it so toggling back to floating
            // restores the drop position, matching reclaim_drag_floating.
            // A reorder drag never floated the window, so its tile rect must
            // not clobber the remembered floating geometry.
            if client.state.is_floating {
                client.geometry.floating_x = client.geometry.x;
                client.geometry.floating_y = client.geometry.y;
                client.geometry.floating_w = client.geometry.w;
                client.geometry.floating_h = client.geometry.h;
            }
            client.state.is_floating = false;
            client.state.is_drag_floating = false;
        }

        let insert_pos = {
            let list = self.get_monitor_clients(mon_key);
            let position_of = |target: ClientKey| {
                list.iter()
                    .filter(|&&k| k != drag_key)
                    .position(|&k| k == target)
            };
            match anchor.and_then(position_of) {
                Some(pos) => pos,
                // Past the last tiled client: the tiled/floating boundary.
                None => list
                    .iter()
                    .filter(|&&k| k != drag_key)
                    .position(|&k| {
                        self.state
                            .clients
                            .get(k)
                            .map(|c| c.state.is_floating)
                            .unwrap_or(false)
                    })
                    .unwrap_or_else(|| list.iter().filter(|&&k| k != drag_key).count()),
            }
        };
        if let Some(list) = self.state.monitor_clients.get_mut(mon_key) {
            list.retain(|&k| k != drag_key);
            list.insert(insert_pos.min(list.len()), drag_key);
        }

        info!(
            "[drag_attach] re-tiled client {:?} at slot {} on monitor {:?}",
            drag_key, insert_pos, mon_key
        );

        self.state.sel_mon = Some(mon_key);
        let _ = self.focus(backend, Some(drag_key));
        self.arrange(backend, Some(mon_key));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attach_area_uses_physical_output_only_for_fullscreen_layout() {
        let work = Rect::new(-1920, 38, 1920, 1022);
        let physical = Rect::new(-1920, 0, 1920, 1080);
        for id in 0..=13 {
            let layout = LayoutEnum::from(id);
            let expected = if layout == LayoutEnum::FULLSCREEN {
                physical
            } else {
                work
            };
            assert_eq!(layout_attach_area(&layout, work, Some(physical)), expected);
            assert_eq!(layout_attach_area(&layout, work, None), work);
        }
    }

    #[test]
    fn scrolling_attach_removes_only_dragged_keys_and_preserves_live_spans() {
        let span_of = |key| match key {
            1 => Some((-800, -100)),
            2 => Some((20, 720)),
            3 => Some((20, 710)), // Same column, different decoration/content width.
            4 => Some((750, 1450)),
            _ => None,
        };
        let columns = vec![vec![1], vec![2, 3], vec![4]];
        assert_eq!(
            scrolling_spans_after_removal(&columns, 1, span_of),
            vec![(20, 720), (750, 1450)]
        );
        assert_eq!(
            scrolling_spans_after_removal(&columns, 2, span_of),
            vec![(-800, -100), (20, 710), (750, 1450)]
        );
        assert_eq!(
            scrolling_spans_after_removal(&columns, 3, span_of),
            vec![(-800, -100), (20, 720), (750, 1450)]
        );
        assert_eq!(
            scrolling_spans_after_removal(&columns, 4, span_of),
            vec![(-800, -100), (20, 720)]
        );
        assert_eq!(
            scrolling_spans_after_removal(&columns, 99, span_of),
            vec![(-800, -100), (20, 720), (750, 1450)]
        );
        assert!(scrolling_spans_after_removal(&[vec![1]], 1, span_of).is_empty());
        assert!(scrolling_spans_after_removal(&[vec![], vec![99]], 1, span_of).is_empty());
        // A removed leading column cannot shift the insertion slot to the right.
        let spans = scrolling_spans_after_removal(&columns, 1, span_of);
        assert_eq!(
            spans
                .iter()
                .filter(|&&(left, right)| (left + right) / 2 < 500)
                .count(),
            1
        );
    }

    #[test]
    fn pointer_inside_a_slot_wins_over_nearer_centers() {
        // Slot 1 contains the pointer; slot 0's center is closer.
        let candidates = [
            (0usize, Rect::new(0, 0, 100, 100)),
            (1usize, Rect::new(100, 0, 400, 400)),
        ];
        let best = pick_best_candidate(&candidates, 110, 90).unwrap();
        assert_eq!(best.0, 1);
    }

    #[test]
    fn nested_slots_prefer_the_smallest_containing_rect() {
        // Fibonacci-style nesting: the small bottom-right cell sits inside
        // the area a shallower simulation assigns to the same drop point.
        let candidates = [
            (0usize, Rect::new(0, 0, 800, 600)),
            (1usize, Rect::new(400, 300, 400, 300)),
            (2usize, Rect::new(600, 450, 200, 150)),
        ];
        let best = pick_best_candidate(&candidates, 700, 500).unwrap();
        assert_eq!(best.0, 2);
    }

    #[test]
    fn no_containing_rect_falls_back_to_nearest_center() {
        let candidates = [
            (0usize, Rect::new(0, 0, 10, 10)),
            (1usize, Rect::new(500, 500, 10, 10)),
        ];
        let best = pick_best_candidate(&candidates, 490, 490).unwrap();
        assert_eq!(best.0, 1);
    }

    #[test]
    fn containing_slot_near_coordinate_limit_beats_distant_candidates() {
        let candidates = [
            (0usize, Rect::new(i32::MIN, i32::MIN, 10, 10)),
            (1usize, Rect::new(i32::MAX - 10, i32::MAX - 10, 100, 100)),
        ];
        assert_eq!(
            pick_best_candidate(&candidates, i32::MAX, i32::MAX)
                .unwrap()
                .0,
            1
        );
    }

    #[test]
    fn nearest_slot_comparison_preserves_full_coordinate_distances() {
        let candidates = [
            (0usize, Rect::new(i32::MAX - 10, i32::MAX - 10, 100, 100)),
            (1usize, Rect::new(0, 0, 10, 10)),
        ];
        assert_eq!(
            pick_best_candidate(&candidates, i32::MIN, i32::MIN)
                .unwrap()
                .0,
            1
        );
    }

    #[test]
    fn containing_slot_wins_when_distant_squared_score_exceeds_i64() {
        let candidates = [
            (0usize, Rect::new(-2_000_000_000, -2_000_000_000, 10, 10)),
            (1usize, Rect::new(0, 0, 100, 100)),
        ];
        assert_eq!(pick_best_candidate(&candidates, 1, 1).unwrap().0, 1);
    }

    #[test]
    fn candidate_ranking_preserves_ties_and_nonpositive_extent_fallbacks() {
        let same_slot = [
            (7usize, Rect::new(0, 0, 10, 10)),
            (2, Rect::new(0, 0, 10, 10)),
        ];
        assert_eq!(pick_best_candidate(&same_slot, 5, 5).unwrap().0, 7);
        assert_eq!(pick_best_candidate(&same_slot, 20, 20).unwrap().0, 7);

        for width in [0, -1, i32::MIN] {
            let candidates = [
                (0usize, Rect::new(0, 0, 10, 10)),
                (1, Rect::new(0, 0, width, 1)),
            ];
            assert_eq!(pick_best_candidate(&candidates, 0, 0).unwrap().0, 1);
            assert_eq!(pick_best_candidate(&candidates, 1, 0).unwrap().0, 0);
        }
    }

    #[test]
    fn empty_candidates_yield_no_plan() {
        assert!(pick_best_candidate(&[], 10, 10).is_none());
    }

    /// The user-facing scenario: with three windows tiled in fibonacci,
    /// dropping a fourth at the bottom-right corner must pick the insertion
    /// index whose simulated rect is the small bottom-right spiral cell.
    #[test]
    fn fibonacci_bottom_right_drop_lands_in_the_spiral_tail() {
        let params = LayoutParams {
            screen_area: Rect::new(0, 0, 1920, 1080),
            n_master: 1,
            m_fact: 0.55,
            gap: 5,
        };
        let tiled: Vec<u32> = vec![1, 2, 3];
        let drag: u32 = 99;

        let mut candidates = Vec::new();
        for index in 0..=tiled.len() {
            let mut sim: Vec<LayoutClient<u32>> = tiled
                .iter()
                .map(|&key| LayoutClient {
                    key,
                    factor: 1.0,
                    border_w: 1,
                })
                .collect();
            sim.insert(
                index,
                LayoutClient {
                    key: drag,
                    factor: 1.0,
                    border_w: 1,
                },
            );
            let rect = core_layout::calculate_fibonacci(&params, &sim)
                .into_iter()
                .find(|r| r.key == drag)
                .unwrap()
                .rect;
            candidates.push((index, rect));
        }

        let (index, rect) = pick_best_candidate(&candidates, 1900, 1060).unwrap();
        // Appending at the tail is the only insertion that puts the dragged
        // window in the spiral's last (bottom-right) cell.
        assert_eq!(index, tiled.len());
        assert!(rect.x >= 960, "cell should sit in the right half: {rect:?}");
        assert!(
            rect.y >= 540,
            "cell should sit in the bottom half: {rect:?}"
        );

        // And a drop on the left edge must instead claim the master slot.
        let (index, rect) = pick_best_candidate(&candidates, 5, 540).unwrap();
        assert_eq!(index, 0);
        assert_eq!(rect.x, params.screen_area.x + params.gap);
    }

    /// Pin the extraction: these are the exact rects the inline math in
    /// `plan_drag_snap` produced before `snap_rect` existed, for the
    /// geometries that exercise the math (ultrawide, small, offset origin),
    /// plus the corner quarters added on top of the same integer rule.
    #[test]
    fn snap_rect_matches_the_classic_mouse_drop_geometry() {
        // Plain 1080p at the origin.
        let mon = Rect::new(0, 0, 1920, 1080);
        assert_eq!(
            snap_rect(mon, SnapDirection::Left),
            Rect::new(0, 0, 960, 1080)
        );
        assert_eq!(
            snap_rect(mon, SnapDirection::Right),
            Rect::new(960, 0, 960, 1080)
        );
        assert_eq!(snap_rect(mon, SnapDirection::Maximize), mon);
        assert_eq!(
            snap_rect(mon, SnapDirection::TopLeft),
            Rect::new(0, 0, 960, 540)
        );
        assert_eq!(
            snap_rect(mon, SnapDirection::TopRight),
            Rect::new(960, 0, 960, 540)
        );
        assert_eq!(
            snap_rect(mon, SnapDirection::BottomLeft),
            Rect::new(0, 540, 960, 540)
        );
        assert_eq!(
            snap_rect(mon, SnapDirection::BottomRight),
            Rect::new(960, 540, 960, 540)
        );

        // Ultrawide.
        let mon = Rect::new(0, 0, 3440, 1440);
        assert_eq!(
            snap_rect(mon, SnapDirection::Left),
            Rect::new(0, 0, 1720, 1440)
        );
        assert_eq!(
            snap_rect(mon, SnapDirection::Right),
            Rect::new(1720, 0, 1720, 1440)
        );
        assert_eq!(snap_rect(mon, SnapDirection::Maximize), mon);
        assert_eq!(
            snap_rect(mon, SnapDirection::TopLeft),
            Rect::new(0, 0, 1720, 720)
        );
        assert_eq!(
            snap_rect(mon, SnapDirection::TopRight),
            Rect::new(1720, 0, 1720, 720)
        );
        assert_eq!(
            snap_rect(mon, SnapDirection::BottomLeft),
            Rect::new(0, 720, 1720, 720)
        );
        assert_eq!(
            snap_rect(mon, SnapDirection::BottomRight),
            Rect::new(1720, 720, 1720, 720)
        );

        // Small monitor.
        let mon = Rect::new(0, 0, 1024, 600);
        assert_eq!(
            snap_rect(mon, SnapDirection::Left),
            Rect::new(0, 0, 512, 600)
        );
        assert_eq!(
            snap_rect(mon, SnapDirection::Right),
            Rect::new(512, 0, 512, 600)
        );
        assert_eq!(snap_rect(mon, SnapDirection::Maximize), mon);
        assert_eq!(
            snap_rect(mon, SnapDirection::TopLeft),
            Rect::new(0, 0, 512, 300)
        );
        assert_eq!(
            snap_rect(mon, SnapDirection::TopRight),
            Rect::new(512, 0, 512, 300)
        );
        assert_eq!(
            snap_rect(mon, SnapDirection::BottomLeft),
            Rect::new(0, 300, 512, 300)
        );
        assert_eq!(
            snap_rect(mon, SnapDirection::BottomRight),
            Rect::new(512, 300, 512, 300)
        );

        // Non-zero origin: a right-hand output in a dual-monitor setup.
        let mon = Rect::new(1920, 40, 2560, 1440);
        assert_eq!(
            snap_rect(mon, SnapDirection::Left),
            Rect::new(1920, 40, 1280, 1440)
        );
        assert_eq!(
            snap_rect(mon, SnapDirection::Right),
            Rect::new(3200, 40, 1280, 1440)
        );
        assert_eq!(snap_rect(mon, SnapDirection::Maximize), mon);
        assert_eq!(
            snap_rect(mon, SnapDirection::TopLeft),
            Rect::new(1920, 40, 1280, 720)
        );
        assert_eq!(
            snap_rect(mon, SnapDirection::TopRight),
            Rect::new(3200, 40, 1280, 720)
        );
        assert_eq!(
            snap_rect(mon, SnapDirection::BottomLeft),
            Rect::new(1920, 760, 1280, 720)
        );
        assert_eq!(
            snap_rect(mon, SnapDirection::BottomRight),
            Rect::new(3200, 760, 1280, 720)
        );
    }

    #[test]
    fn half_and_quarter_float_snaps_use_the_work_area_not_m_star() {
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};

        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").expect("test jwm");
        let mon = jwm.state.monitor_order[0];
        // Reserve a top strip so work area ≠ monitor outer rect.
        {
            let geometry = &mut jwm.state.monitors[mon].geometry;
            geometry.w_y += 30;
            geometry.w_h -= 30;
        }
        let work = jwm.maximize_work_area(mon).expect("work area");
        let (mx, my, mw, mh) = jwm.monitor_rect(mon);
        assert_ne!(work.y, my);
        assert_ne!(work.h, mh as i32);

        let key = shown_window(&mut jwm, 0x5d10, mon, Rect::new(200, 150, 600, 400), false);
        jwm.focus(&mut backend, Some(key)).expect("focus");

        // Left-edge hit still uses outer m_*; the planned rect is work-area half.
        let left = jwm
            .plan_drag_snap_for(key, mon, mx + 1, my + mh as i32 / 2)
            .expect("left half zone");
        match left {
            DragSnapPlan::Float { rect, .. } => {
                assert_eq!(rect, snap_rect(work, SnapDirection::Left));
                assert_ne!(
                    rect,
                    snap_rect(Rect::new(mx, my, mw as i32, mh as i32), SnapDirection::Left)
                );
            }
            _ => panic!("expected Float snap on the left edge"),
        }

        // Bottom-right corner: outer-edge hit, work-area quarter.
        let corner = jwm
            .plan_drag_snap_for(key, mon, mx + mw as i32 - 1, my + mh as i32 - 1)
            .expect("bottom-right quarter zone");
        match corner {
            DragSnapPlan::Float { rect, .. } => {
                assert_eq!(rect, snap_rect(work, SnapDirection::BottomRight));
            }
            _ => panic!("expected Float snap on the bottom-right corner"),
        }

        // Top edge stays a real maximize over the work area.
        let top = jwm
            .plan_drag_snap_for(key, mon, mx + mw as i32 / 2, my + 1)
            .expect("top maximize zone");
        for (px, py, direction) in [
            (mx + mw as i32 / 6, my + 1, SnapDirection::LeftThird),
            (mx + mw as i32 / 2, my + 1, SnapDirection::CenterThird),
            (mx + mw as i32 * 5 / 6, my + 1, SnapDirection::RightThird),
            (mx + 1, my + mh as i32 / 2, SnapDirection::LeftTwoThirds),
            (
                mx + mw as i32 - 1,
                my + mh as i32 / 2,
                SnapDirection::RightTwoThirds,
            ),
        ] {
            let (preview, _) = jwm
                .plan_drag_snap_preview_with_mods(key, mon, px, py, Mods::SHIFT)
                .unwrap();
            let dropped = jwm
                .plan_drag_snap_with_mods(key, mon, px, py, Mods::SHIFT)
                .unwrap();
            assert_eq!(preview.preview_rect(), snap_rect(work, direction));
            assert_eq!(preview.preview_rect(), dropped.preview_rect());
        }
        assert_eq!(top.maximize_monitor(), Some(mon));
        match top {
            DragSnapPlan::Maximize { rect, .. } => assert_eq!(rect, work),
            _ => panic!("expected Maximize on the top edge"),
        }
    }

    #[test]
    fn snap_partitions_cover_odd_work_areas_without_gaps() {
        for width in [3, 5, 101, 1921] {
            for height in [3, 101, 1081] {
                let area = Rect::new(-1921, 23, width, height);
                let left = snap_rect(area, SnapDirection::Left);
                let right = snap_rect(area, SnapDirection::Right);
                assert_eq!(left.x + left.w, right.x);
                assert_eq!(right.x + right.w, area.x + area.w);
                let top = snap_rect(area, SnapDirection::TopRight);
                let bottom = snap_rect(area, SnapDirection::BottomRight);
                assert_eq!(top.y + top.h, bottom.y);
                assert_eq!(bottom.y + bottom.h, area.y + area.h);
                let thirds = [
                    SnapDirection::LeftThird,
                    SnapDirection::CenterThird,
                    SnapDirection::RightThird,
                ]
                .map(|d| snap_rect(area, d));
                assert_eq!(thirds[0].x + thirds[0].w, thirds[1].x);
                assert_eq!(thirds[1].x + thirds[1].w, thirds[2].x);
                assert_eq!(thirds[2].x + thirds[2].w, area.x + area.w);
                for direction in [SnapDirection::LeftTwoThirds, SnapDirection::RightTwoThirds] {
                    let r = snap_rect(area, direction);
                    assert!(r.x >= area.x && r.x + r.w <= area.x + area.w);
                }
            }
        }
    }

    #[test]
    fn shift_edges_choose_thirds_and_release_restores_standard_zones() {
        for (x, expected) in [
            (0, SnapDirection::LeftThird),
            (332, SnapDirection::LeftThird),
            (333, SnapDirection::CenterThird),
            (667, SnapDirection::RightThird),
            (1000, SnapDirection::RightThird),
        ] {
            assert_eq!(
                precision_snap_direction([false, false, true, false], x, 1001, true),
                Some(expected)
            );
            assert_eq!(
                precision_snap_direction([false, false, true, false], x, 1001, false),
                Some(SnapDirection::Maximize)
            );
        }
        assert_eq!(
            precision_snap_direction([true, false, false, true], 0, 1001, true),
            Some(SnapDirection::LeftTwoThirds)
        );
        assert_eq!(
            precision_snap_direction([false, true, false, false], 1000, 1001, true),
            Some(SnapDirection::RightTwoThirds)
        );
        assert_eq!(
            precision_snap_direction([false, false, false, true], 500, 1001, true),
            None
        );
        for name in [
            "left-third",
            "center-third",
            "right-third",
            "left-two-thirds",
            "right-two-thirds",
        ] {
            let direction = SnapDirection::from_name(&name.to_uppercase()).unwrap();
            assert_eq!(direction.as_name(), name);
        }
    }

    #[test]
    fn snap_direction_names_are_case_insensitive() {
        assert_eq!(SnapDirection::from_name("left"), Some(SnapDirection::Left));
        assert_eq!(
            SnapDirection::from_name("Right"),
            Some(SnapDirection::Right)
        );
        assert_eq!(
            SnapDirection::from_name("MAXIMIZE"),
            Some(SnapDirection::Maximize)
        );
        assert_eq!(
            SnapDirection::from_name("top-left"),
            Some(SnapDirection::TopLeft)
        );
        assert_eq!(
            SnapDirection::from_name("Top-Right"),
            Some(SnapDirection::TopRight)
        );
        assert_eq!(
            SnapDirection::from_name("BOTTOM-LEFT"),
            Some(SnapDirection::BottomLeft)
        );
        assert_eq!(
            SnapDirection::from_name("bottom-right"),
            Some(SnapDirection::BottomRight)
        );
    }

    #[test]
    fn snap_direction_rejects_unknown_names() {
        // No plain top/bottom halves exist, and only the kebab corner names
        // are accepted; nothing silently maps to a half or quarter.
        for name in [
            "",
            "bottom",
            "up",
            "max",
            "full",
            "quarter",
            "top",
            "topleft",
            "top_left",
            "left-top",
            "bottomright",
        ] {
            assert_eq!(SnapDirection::from_name(name), None, "accepted {name:?}");
        }
    }

    #[test]
    fn corner_drops_plan_quarters_and_lone_edges_keep_the_classic_directions() {
        // A lone edge is byte-identical to round 13, including the bottom
        // edge having no zone at all.
        assert_eq!(
            float_snap_direction(true, false, false, false),
            Some(SnapDirection::Left)
        );
        assert_eq!(
            float_snap_direction(false, true, false, false),
            Some(SnapDirection::Right)
        );
        assert_eq!(
            float_snap_direction(false, false, true, false),
            Some(SnapDirection::Maximize)
        );
        assert_eq!(float_snap_direction(false, false, false, true), None);
        assert_eq!(float_snap_direction(false, false, false, false), None);

        // The corner hitbox is the overlap of the two near-edge bands: near
        // one horizontal and one vertical edge plans that corner's quarter.
        assert_eq!(
            float_snap_direction(true, false, true, false),
            Some(SnapDirection::TopLeft)
        );
        assert_eq!(
            float_snap_direction(false, true, true, false),
            Some(SnapDirection::TopRight)
        );
        assert_eq!(
            float_snap_direction(true, false, false, true),
            Some(SnapDirection::BottomLeft)
        );
        assert_eq!(
            float_snap_direction(false, true, false, true),
            Some(SnapDirection::BottomRight)
        );
    }

    #[test]
    fn float_snap_direction_keeps_left_then_top_priority_on_tiny_monitors() {
        // A monitor smaller than twice the snap distance can read three or
        // four edges "near" at once; the check order then keeps the round-13
        // priority, left before right and top before bottom.
        assert_eq!(
            float_snap_direction(true, true, true, false),
            Some(SnapDirection::TopLeft)
        );
        assert_eq!(
            float_snap_direction(true, true, false, true),
            Some(SnapDirection::BottomLeft)
        );
        assert_eq!(
            float_snap_direction(true, false, true, true),
            Some(SnapDirection::TopLeft)
        );
        assert_eq!(
            float_snap_direction(false, true, true, true),
            Some(SnapDirection::TopRight)
        );
        assert_eq!(
            float_snap_direction(true, true, true, true),
            Some(SnapDirection::TopLeft)
        );
    }

    #[test]
    fn snap_window_argument_must_be_exactly_one_direction_string() {
        assert_eq!(
            SnapDirection::from_arg(&WMArgEnum::StringVec(vec!["left".into()])).unwrap(),
            SnapDirection::Left
        );
        assert_eq!(
            SnapDirection::from_arg(&WMArgEnum::StringVec(vec!["Right".into()])).unwrap(),
            SnapDirection::Right
        );
        assert_eq!(
            SnapDirection::from_arg(&WMArgEnum::StringVec(vec!["maximize".into()])).unwrap(),
            SnapDirection::Maximize
        );
        assert_eq!(
            SnapDirection::from_arg(&WMArgEnum::StringVec(vec!["top-left".into()])).unwrap(),
            SnapDirection::TopLeft
        );
        assert_eq!(
            SnapDirection::from_arg(&WMArgEnum::StringVec(vec!["Top-Right".into()])).unwrap(),
            SnapDirection::TopRight
        );
        assert_eq!(
            SnapDirection::from_arg(&WMArgEnum::StringVec(vec!["bottom-left".into()])).unwrap(),
            SnapDirection::BottomLeft
        );
        assert_eq!(
            SnapDirection::from_arg(&WMArgEnum::StringVec(vec!["BOTTOM-RIGHT".into()])).unwrap(),
            SnapDirection::BottomRight
        );

        // Missing, extra, non-string, and unknown arguments are all errors.
        for arg in [
            WMArgEnum::Int(0),
            WMArgEnum::UInt(2),
            WMArgEnum::Float(0.5),
            WMArgEnum::StringVec(Vec::new()),
            WMArgEnum::StringVec(vec!["left".into(), "right".into()]),
            WMArgEnum::StringVec(vec!["bottom".into()]),
            WMArgEnum::StringVec(vec!["top".into()]),
            WMArgEnum::StringVec(vec!["topleft".into()]),
        ] {
            assert!(
                SnapDirection::from_arg(&arg).is_err(),
                "accepted invalid snap_window argument: {arg:?}"
            );
        }
    }

    /// A shown window on `monitor` at `rect`, floating unless `tiled`.
    fn shown_window(
        jwm: &mut Jwm,
        raw: u64,
        monitor: MonitorKey,
        rect: Rect,
        tiled: bool,
    ) -> ClientKey {
        use crate::backend::common_define::WindowId;
        use crate::core::models::WMClient;

        let mut client = WMClient::new(WindowId::from_raw(raw));
        client.mon = Some(monitor);
        client.state.tags = jwm.state.monitors[monitor].get_active_tags();
        client.state.is_floating = !tiled;
        client.geometry.border_w = 0;
        (client.geometry.x, client.geometry.y) = (rect.x, rect.y);
        (client.geometry.w, client.geometry.h) = (rect.w, rect.h);
        (client.geometry.floating_x, client.geometry.floating_y) = (rect.x, rect.y);
        (client.geometry.floating_w, client.geometry.floating_h) = (rect.w, rect.h);
        let key = jwm.insert_client(client);
        jwm.attach_to_monitor(key, monitor);
        key
    }

    #[test]
    fn resized_insertion_preview_matches_arrange_and_preserves_saved_context() {
        use crate::core::master_resize::{ResizeContext, ResizeIntent};
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};
        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let mon = jwm.state.monitor_order[0];
        let a = shown_window(&mut jwm, 0x8b01, mon, Rect::new(0, 0, 900, 1000), true);
        let b = shown_window(&mut jwm, 0x8b02, mon, Rect::new(900, 0, 900, 500), true);
        shown_window(&mut jwm, 0x8b03, mon, Rect::new(900, 500, 900, 500), true);
        jwm.arrange(&mut backend, Some(mon));
        let scope = jwm.layout_resize_scope(mon).unwrap();
        let topology = jwm.tileable_clients(mon).map(|c| c.key).collect();
        let context = ResizeContext {
            topology,
            intent: Some(ResizeIntent {
                client: b,
                width: 0.3,
                height: 0.35,
            }),
            ..Default::default()
        };
        jwm.state.monitors[mon]
            .layout_resizes
            .insert(scope, context.clone());
        let (plan, preview) = jwm.plan_drag_reorder_preview(a, mon, 1700, 800).unwrap();
        let expected = plan.preview_rect();
        assert!(preview.is_some());
        assert_eq!(jwm.state.monitors[mon].layout_resizes[&scope], context);
        jwm.apply_drag_snap(&mut backend, a, plan);
        let g = &jwm.state.clients[a].geometry;
        assert_eq!(Rect::new(g.x, g.y, g.w, g.h), expected);
    }

    #[test]
    fn reorder_preview_reuses_the_winning_plan_without_mutating_order() {
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};
        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let first = shown_window(&mut jwm, 0x8a01, monitor, Rect::new(0, 0, 900, 1000), true);
        shown_window(&mut jwm, 0x8a02, monitor, Rect::new(900, 0, 900, 500), true);
        shown_window(
            &mut jwm,
            0x8a03,
            monitor,
            Rect::new(900, 500, 900, 500),
            true,
        );
        let order = jwm.get_monitor_clients(monitor).to_vec();
        let expected = jwm.plan_drag_reorder(first, monitor, 1800, 900).unwrap();
        let (actual, preview) = jwm
            .plan_drag_reorder_preview(first, monitor, 1800, 900)
            .unwrap();
        assert_eq!(actual.preview_rect(), expected.preview_rect());
        let preview = preview.unwrap();
        assert!((1..=preview.total).contains(&preview.slot));
        assert_eq!(preview.total, 3);
        assert_eq!(order, jwm.get_monitor_clients(monitor));
        assert!(preview.peers.len() <= 2);
        assert!(
            preview
                .peers
                .iter()
                .all(|rect| *rect != actual.preview_rect())
        );
        let number = jwm.state.monitors[monitor].num;
        jwm.features.monitor_lock.lock(number, (0, 0, 1920, 1080));
        assert!(
            jwm.plan_drag_reorder_preview(first, monitor, 1800, 900)
                .is_none()
        );
    }

    /// A drag begun on an unlocked output can be released over a shade. The
    /// top-edge maximize used to move the window behind it, select that
    /// monitor and focus the window there; the attach drop did the same. No
    /// zone is planned over a locked monitor now, and a plan made before the
    /// lock landed is not applied.
    #[test]
    fn a_drop_over_a_locked_monitor_neither_moves_nor_selects_anything_there() {
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};

        let mut backend = DisplaySpyBackend::new(vec![
            output(1, 0, 0, 1920, 1080),
            output(2, 1920, 0, 1920, 1080),
        ]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").expect("test jwm");
        let (shown, shaded) = (jwm.state.monitor_order[0], jwm.state.monitor_order[1]);
        assert_eq!(jwm.state.monitors[shaded].num, 1);
        let floating = shown_window(
            &mut jwm,
            0x5d01,
            shown,
            Rect::new(200, 150, 600, 400),
            false,
        );
        let tiled = shown_window(&mut jwm, 0x5d02, shown, Rect::new(0, 0, 900, 1000), true);
        jwm.focus(&mut backend, Some(floating)).expect("focus");

        let (mx, my, mw, mh) = jwm.monitor_rect(shaded);
        let top = (mx + mw as i32 / 2, my + 1);
        let left = (mx + 1, my + mh as i32 / 2);
        let stale_maximize = jwm
            .plan_drag_snap_for(floating, shaded, top.0, top.1)
            .expect("an unlocked top edge is a maximize zone");
        assert_eq!(stale_maximize.maximize_monitor(), Some(shaded));
        let stale_float = jwm
            .plan_drag_snap_for(floating, shaded, left.0, left.1)
            .expect("an unlocked side edge is a half snap");
        let stale_attach = jwm
            .plan_drag_reorder(tiled, shaded, top.0, my + mh as i32 / 2)
            .expect("an unlocked tiling monitor is a reorder zone");

        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(1))
            .expect("monitor 1 locks");

        for (px, py) in [top, left] {
            assert!(
                jwm.plan_drag_snap_for(floating, shaded, px, py).is_none(),
                "a snap zone was planned over the shade at ({px}, {py})"
            );
        }
        assert!(
            jwm.plan_drag_reorder(tiled, shaded, top.0, my + mh as i32 / 2)
                .is_none()
        );

        let original = jwm.state.clients[floating].rect();
        assert!(!jwm.apply_drag_snap(&mut backend, floating, stale_float));
        assert_eq!(jwm.state.clients[floating].rect(), original);
        jwm.apply_drag_snap(&mut backend, floating, stale_maximize);
        jwm.apply_drag_snap(&mut backend, tiled, stale_attach);

        assert_eq!(jwm.state.sel_mon, Some(shown), "the shade was selected");
        let floating_client = &jwm.state.clients[floating];
        assert_eq!(floating_client.mon, Some(shown));
        assert_eq!(floating_client.state.maximized_axes(), MaximizeAxes::NONE);
        assert_eq!(jwm.state.clients[tiled].mon, Some(shown));
        let selected = jwm.get_selected_client_key();
        assert!(
            selected.is_none_or(|key| !jwm.client_is_on_locked_monitor(key)),
            "focus landed behind the shade"
        );
    }

    /// The top-edge zone previewed the work area for every float, but a
    /// fixed-size window or a dock refuses the maximize, and a PiP window
    /// took it while staying small: the maximized state was published on it
    /// and it came back maximized when PiP ended. Those windows get no zone
    /// now, and a maximize plan handed in for a PiP window is ignored, as
    /// `snap_window maximize` ignores it.
    #[test]
    fn the_top_edge_zone_skips_windows_a_user_maximize_would_not_take() {
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};

        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").expect("test jwm");
        let mon = jwm.state.monitor_order[0];
        let dropped = Rect::new(300, 200, 480, 270);
        let key = shown_window(&mut jwm, 0x5d03, mon, dropped, false);
        jwm.focus(&mut backend, Some(key)).expect("focus");
        let (mx, my, mw, _) = jwm.monitor_rect(mon);
        let (px, py) = (mx + mw as i32 / 2, my + 1);
        assert_eq!(
            jwm.plan_drag_snap_for(key, mon, px, py)
                .and_then(|plan| plan.maximize_monitor()),
            Some(mon),
            "an ordinary float gets the zone"
        );

        let set_flag = |jwm: &mut Jwm, name: &str, on: bool| {
            let state = &mut jwm.state.clients[key].state;
            match name {
                "pip" => state.is_pip = on,
                "fixed" => state.is_fixed = on,
                _ => state.is_dock = on,
            }
        };
        for name in ["pip", "fixed", "dock"] {
            set_flag(&mut jwm, name, true);
            assert!(
                jwm.plan_drag_snap_for(key, mon, px, py).is_none(),
                "a {name} window got the maximize zone"
            );
            set_flag(&mut jwm, name, false);
        }

        // A PiP window that was floating before PiP: the maximize would be
        // admitted and land on its PiP return slot.
        let client = &mut jwm.state.clients[key];
        client.state.is_pip = true;
        client.state.old_state = true;
        let rect = jwm.maximize_work_area(mon).expect("a work area");
        jwm.apply_drag_snap(
            &mut backend,
            key,
            DragSnapPlan::Maximize { mon_key: mon, rect },
        );

        let client = &jwm.state.clients[key];
        assert_eq!(client.state.maximized_axes(), MaximizeAxes::NONE);
        assert_eq!(client.geometry.maximize_restore_rect, None);
        assert_eq!(
            Rect::new(
                client.geometry.floating_x,
                client.geometry.floating_y,
                client.geometry.floating_w,
                client.geometry.floating_h,
            ),
            dropped,
            "the PiP return slot was retargeted"
        );
    }
}
