//! Four-edge shell policy. Native hosts own windows; this module owns timing
//! and bounded physical geometry so revealing one edge cannot reveal another.
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

use crate::{BarEdge, BarPlacement, MonitorGeometry};

pub(crate) const DEFAULT_REVEAL_DELAY_MS: u64 = 220;
const DWELL_TOLERANCE_PX: f64 = 6.0;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevealMode {
    #[default]
    Hover,
    Always,
    Disabled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EdgeShellConfig {
    /// The official Tao/Glow frontend hosts these companion panels.
    pub enabled: bool,
    pub left: RevealMode,
    pub right: RevealMode,
    pub bottom: RevealMode,
    pub reveal_delay_ms: u64,
    pub hide_delay_ms: u64,
    pub trigger_pixels: u32,
}

impl Default for EdgeShellConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            left: RevealMode::Hover,
            right: RevealMode::Hover,
            bottom: RevealMode::Hover,
            reveal_delay_ms: DEFAULT_REVEAL_DELAY_MS,
            hide_delay_ms: 400,
            trigger_pixels: 2,
        }
    }
}

impl EdgeShellConfig {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.reveal_delay_ms > 2_000 || self.hide_delay_ms > 5_000 {
            return Err("reveal_delay_ms must be 0..2000 and hide_delay_ms 0..5000");
        }
        if !(1..=8).contains(&self.trigger_pixels) {
            return Err("trigger_pixels must be 1..8 physical pixels");
        }
        Ok(())
    }

    pub const fn mode(&self, edge: BarEdge) -> RevealMode {
        if !self.enabled {
            return RevealMode::Disabled;
        }
        match edge {
            BarEdge::Left => self.left,
            BarEdge::Right => self.right,
            BarEdge::Bottom => self.bottom,
            BarEdge::Top => RevealMode::Disabled,
        }
    }
}

/// A small tremor may cross the same pixels repeatedly. Sustained travel
/// in one direction is different, even inside the normal six-pixel tolerance.
#[derive(Debug, Clone, Copy)]
struct SensorDwell {
    origin: f64,
    last: f64,
    remainder: f64,
    steps: i8,
}

impl SensorDwell {
    fn moving(&mut self, along: f64) -> bool {
        let delta = along - self.last;
        let outside = (along - self.origin).abs() > DWELL_TOLERANCE_PX;
        let direction = if delta > 0.0 { 1 } else { -1 };
        let continuing = self.steps.signum() == direction;
        // Wayland can report fractional pixels. Keep the unused fraction
        // within a run, but measure reversals from the actual last sample.
        let travel = delta.abs() + if continuing { self.remainder } else { 0.0 };
        if !outside && travel < 1.0 {
            return false;
        }
        self.last = along;
        self.remainder = travel.fract();
        self.steps = if continuing {
            self.steps.saturating_add(direction)
        } else {
            direction
        };
        if outside || self.steps.unsigned_abs() >= 3 {
            self.origin = along;
            return true;
        }
        false
    }
}

#[derive(Debug, Clone, Copy)]
enum PendingChange {
    Reveal {
        at: Instant,
        dwell: Option<SensorDwell>,
    },
    Hide {
        at: Instant,
    },
}

#[derive(Debug)]
pub struct EdgeReveal {
    mode: RevealMode,
    visible: bool,
    pending: Option<PendingChange>,
    dismissed_until_leave: bool,
    progress: f64,
    transition: Option<RevealTransition>,
    frame: Option<Instant>,
}

#[derive(Debug)]
struct RevealTransition {
    from: f64,
    to: f64,
    start: Instant,
    duration: Duration,
}

impl EdgeReveal {
    pub fn new(mode: RevealMode) -> Self {
        Self {
            mode,
            visible: mode == RevealMode::Always,
            pending: None,
            dismissed_until_leave: false,
            progress: if mode == RevealMode::Always { 1.0 } else { 0.0 },
            transition: None,
            frame: None,
        }
    }

    pub const fn visible(&self) -> bool {
        self.visible
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.pending.map(|pending| match pending {
            PendingChange::Reveal { at, .. } | PendingChange::Hide { at } => at,
        })
    }

    /// Change a live edge independently, cancelling deadlines from its old mode.
    pub fn set_mode(&mut self, mode: RevealMode, pointer_inside: bool) {
        self.mode = mode;
        self.pending = None;
        self.dismissed_until_leave = false;
        self.visible = mode == RevealMode::Always || (mode == RevealMode::Hover && pointer_inside);
        self.settle();
    }

    /// Hide this edge immediately, and require a fresh pointer entry to reveal
    /// it again. Unmapping beneath the pointer must not reopen it on the same click.
    pub fn dismiss(&mut self) {
        self.dismiss_with_pointer(true);
    }

    /// Keyboard dismissal can follow the last pointer exit. In that case
    /// the next actual entry must not wait for a second exit.
    pub fn dismiss_with_pointer(&mut self, pointer_inside: bool) {
        self.visible = false;
        self.pending = None;
        self.dismissed_until_leave = pointer_inside;
        self.settle();
    }

    pub fn enter(&mut self, now: Instant, config: &EdgeShellConfig) {
        if self.mode != RevealMode::Disabled && !self.visible && !self.dismissed_until_leave {
            // Returning to an outgoing panel reverses immediately. Repeated
            // sensor crossings must not postpone a pending first reveal.
            let reversing = self
                .transition
                .as_ref()
                .is_some_and(|motion| motion.to == 0.0);
            if reversing {
                self.pending = Some(PendingChange::Reveal {
                    at: now,
                    dwell: None,
                });
                self.frame = Some(now);
            } else if !matches!(self.pending, Some(PendingChange::Reveal { .. })) {
                self.pending = Some(PendingChange::Reveal {
                    at: now + Duration::from_millis(config.reveal_delay_ms),
                    dwell: None,
                });
            }
        } else {
            self.pending = None;
        }
    }

    /// Start a dwell at the pointer's physical position on the edge strip.
    pub fn enter_sensor(
        &mut self,
        now: Instant,
        config: &EdgeShellConfig,
        edge: BarEdge,
        position: (f64, f64),
    ) {
        self.enter(now, config);
        self.sensor_motion(now, config, edge, position);
    }

    /// Measure from the start of this dwell, not the previous event. This
    /// catches slow glides without penalizing small tremors or movement into
    /// the edge. Motion alone cannot rearm an exited or dismissed sensor.
    pub fn sensor_motion(
        &mut self,
        now: Instant,
        config: &EdgeShellConfig,
        edge: BarEdge,
        position: (f64, f64),
    ) {
        if self.presented() || config.reveal_delay_ms == 0 {
            return;
        }
        if let Some(PendingChange::Reveal { at, dwell }) = &mut self.pending {
            let along = if edge.is_vertical() {
                position.1
            } else {
                position.0
            };
            let dwell = dwell.get_or_insert(SensorDwell {
                origin: along,
                last: along,
                remainder: 0.0,
                steps: 0,
            });
            if dwell.moving(along) {
                *at = now + Duration::from_millis(config.reveal_delay_ms);
            }
        }
    }

    pub fn leave(&mut self, now: Instant, config: &EdgeShellConfig) {
        self.dismissed_until_leave = false;
        self.pending = if self.mode == RevealMode::Hover && self.visible {
            Some(PendingChange::Hide {
                at: now + Duration::from_millis(config.hide_delay_ms),
            })
        } else {
            None
        };
    }

    /// Legacy hosts retain immediate visibility changes.
    pub fn tick(&mut self, now: Instant) -> bool {
        let changed = self.tick_visibility(now);
        if changed {
            self.settle();
        }
        changed
    }

    fn tick_visibility(&mut self, now: Instant) -> bool {
        if self.deadline().is_some_and(|deadline| now >= deadline) {
            let visible = matches!(self.pending.take(), Some(PendingChange::Reveal { .. }));
            let changed = self.visible != visible;
            self.visible = visible;
            return changed;
        }
        false
    }

    /// Next visual frame, independent of the hover and hide delay.
    pub fn frame_deadline(&self) -> Option<Instant> {
        self.frame
    }

    /// Keep the surface present until its outgoing frame reaches the edge.
    pub fn presented(&self) -> bool {
        self.visible || self.progress > 0.0 || self.transition.is_some()
    }

    /// Logical control rectangles are physical hit targets only after reveal motion settles.
    pub fn controls_settled(&self) -> bool {
        self.visible && self.progress == 1.0 && self.frame.is_none()
    }

    /// Physical content translation inside the panel's stable native surface.
    pub fn offset(&self, edge: BarEdge, placement: BarPlacement) -> (i32, i32) {
        let distance = if edge.is_vertical() {
            placement.width
        } else {
            placement.height
        };
        let offset =
            ((1.0 - self.progress) * f64::from(distance.min(i32::MAX as u32))).round() as i32;
        match edge {
            BarEdge::Left => (-offset, 0),
            BarEdge::Right => (offset, 0),
            BarEdge::Top => (0, -offset),
            BarEdge::Bottom => (0, offset),
        }
    }

    /// Immediately synchronize presentation with the current visibility target.
    pub fn settle(&mut self) {
        self.progress = if self.visible { 1.0 } else { 0.0 };
        self.transition = None;
        self.frame = None;
    }

    /// Advance reversible hover motion and report whether a repaint is needed.
    /// Native hosts keep input geometry synchronized with `offset` each frame.
    pub fn tick_animated(&mut self, now: Instant, motion_ms: u32) -> bool {
        let old_progress = self.progress;
        let was_presented = self.presented();
        let controls_were_settled = self.controls_settled();
        let changed = self.tick_visibility(now);
        let target = if self.visible { 1.0 } else { 0.0 };
        let reversing = self
            .transition
            .as_ref()
            .is_some_and(|motion| motion.to != target);
        if reversing || self.frame.is_some_and(|deadline| now >= deadline) {
            self.sample_motion(now);
        }
        if motion_ms == 0 || self.mode != RevealMode::Hover {
            self.settle();
        } else if self
            .transition
            .as_ref()
            .is_some_and(|motion| motion.to != target)
            || (self.transition.is_none() && self.progress != target)
        {
            // Short reversals cover only the remaining distance. A delayed
            // event-loop wakeup finishes a motion instead of extending it.
            let duration = Duration::from_secs_f64(
                (f64::from(motion_ms) / 1000.0
                    * (target - self.progress).abs()
                    * if self.visible { 1.0 } else { 0.85 })
                .max(0.001),
            );
            self.transition = Some(RevealTransition {
                from: self.progress,
                to: target,
                start: now,
                duration,
            });
            self.frame = Some(now + duration.min(Duration::from_millis(16)));
        }
        changed
            || old_progress != self.progress
            || was_presented != self.presented()
            || controls_were_settled != self.controls_settled()
    }

    fn sample_motion(&mut self, now: Instant) {
        let Some(motion) = self.transition.as_ref() else {
            return;
        };
        let elapsed = now.saturating_duration_since(motion.start);
        if elapsed >= motion.duration {
            self.progress = motion.to;
            self.transition = None;
            self.frame = None;
            return;
        }
        let t = elapsed.as_secs_f64() / motion.duration.as_secs_f64();
        let eased = t * t * (3.0 - 2.0 * t);
        self.progress = motion.from + (motion.to - motion.from) * eased;
        self.frame = Some((now + Duration::from_millis(16)).min(motion.start + motion.duration));
    }
}

/// A separate input-only trigger covers the physical edge, independently of
/// the centered panel's length. Shared corners remain available to their
/// adjoining edge instead of two windows competing for the same pixels.
pub fn trigger_geometry(output: MonitorGeometry, edge: BarEdge, trigger: u32) -> BarPlacement {
    let width = output.width.clamp(1, 16_384);
    let height = output.height.clamp(1, 16_384);
    let t = trigger.clamp(1, 8).min(width).min(height);
    let corner = t.min((if edge.is_vertical() { height } else { width }).saturating_sub(1) / 2);
    let (x, y, w, h) = match edge {
        BarEdge::Left => (0, corner, t, height - 2 * corner),
        BarEdge::Right => (width - t, corner, t, height - 2 * corner),
        BarEdge::Bottom => (corner, height - t, width - 2 * corner, t),
        BarEdge::Top => (corner, 0, width - 2 * corner, t),
    };
    BarPlacement {
        x: output.x.saturating_add(x as i32),
        y: output.y.saturating_add(y as i32),
        width: w,
        height: h,
    }
}

/// Root-coordinate containment also handles negative monitor origins.
pub fn contains_pointer(rect: BarPlacement, x: i32, y: i32) -> bool {
    x >= rect.x
        && y >= rect.y
        && i64::from(x) < i64::from(rect.x) + i64::from(rect.width)
        && i64::from(y) < i64::from(rect.y) + i64::from(rect.height)
}

/// Logical sizing for the left rail. Keep all the launchers and show all
/// workspaces when they fit. Opening the Agent picker never moves its toggle.
#[derive(Debug, Clone, PartialEq)]
pub struct LauncherLayout {
    /// Square launcher size. Workspace and picker rows are shorter pills.
    pub size: f64,
    pub row_height: f64,
    pub gap: f64,
    pub section: f64,
    pub shortcuts: usize,
    pub agents: bool,
    pub workspaces: std::ops::Range<usize>,
    /// Two cells per row when the rail has room for both pointer targets.
    pub paired_width: Option<f64>,
    pub page_size: usize,
    pub previous: Option<usize>,
    pub next: Option<usize>,
}

impl LauncherLayout {
    pub const GAP: f64 = 6.0;
    pub const INSET: f64 = 10.0;
    pub const SECTION: f64 = 12.0;
    pub const COLUMN_GAP: f64 = 4.0;

    /// Try a full column at comfortable size before wrapping to two
    /// columns. Reserve the picker when sizing launchers, then return
    /// its space to the workspace buttons while it is collapsed.
    fn all_workspaces(
        width: f64,
        height: f64,
        shortcuts: usize,
        agents: Option<bool>,
        count: usize,
    ) -> Option<Self> {
        let launcher_rows = shortcuts + usize::from(agents.is_some());
        for (columns, gap, min_size) in [(1, Self::GAP, 36.), (2, Self::GAP, 32.), (2, 4., 32.)] {
            let section = Self::SECTION * gap / Self::GAP;
            let room = height - 2.0 * Self::INSET - section;
            let paired_width =
                (columns == 2).then_some(((width - Self::COLUMN_GAP - 6.) / 2.).min(36.));
            if paired_width.is_some_and(|w| w < 28.) {
                continue;
            }
            let rows = count.div_ceil(columns);
            let reserved = rows + usize::from(agents.is_some());
            // Numbered and picker rows can be four pixels shorter than icons.
            let size = ((room + gap + 4. * reserved as f64) / (launcher_rows + reserved) as f64
                - gap)
                .floor()
                .min(44.)
                .min(width - 12.);
            if size < min_size {
                continue;
            }
            let remaining = room + gap - launcher_rows as f64 * (size + gap);
            let visible = (rows + usize::from(agents == Some(true))) as f64;
            let row_height = (remaining / visible - gap).floor().min(40.);
            let spare = remaining - visible * (row_height + gap);
            return Some(Self {
                size,
                row_height,
                gap,
                section: section + spare / 2.,
                shortcuts,
                agents: agents.is_some(),
                workspaces: 0..count,
                paired_width,
                page_size: count,
                previous: None,
                next: None,
            });
        }
        None
    }

    pub fn fit(
        width: f64,
        height: f64,
        shortcuts: usize,
        agents: Option<bool>,
        count: usize,
        active: usize,
    ) -> Self {
        const WORKSPACE_SLOTS: usize = 4;
        if count > WORKSPACE_SLOTS
            && let Some(all) = Self::all_workspaces(width, height, shortcuts, agents, count)
        {
            return all;
        }
        // Balance the pages (e.g. 3+3+3 rather than 4+4+1).
        let balanced = |limit: usize| {
            let pages = count.div_ceil(limit.max(1)).max(1);
            count.div_ceil(pages)
        };
        let rows = balanced(WORKSPACE_SLOTS);
        // A single workspace still needs a slot beside the open picker.
        let rows = if agents.is_some() { rows.max(2) } else { rows };
        let ideal = shortcuts + usize::from(agents.is_some()) + rows + 1;
        // A numbered pill needs less height than an application icon. Tighten
        // the gutters before sacrificing a launcher or an entire workspace row.
        let savings = 4.0 * (rows + 1) as f64;
        // Two section breaks and no trailing gap after the footer.
        let section = |gap: f64| Self::SECTION * gap / Self::GAP;
        let room = |gap: f64| (height - 2.0 * (Self::INSET + section(gap)) + gap).max(0.0);
        let gap = if room(Self::GAP) + savings < ideal as f64 * (32.0 + Self::GAP) {
            4.0
        } else {
            Self::GAP
        };
        let size = ((room(gap) + savings) / ideal as f64 - gap)
            .floor()
            .clamp(32.0, 44.0)
            .min((width - 12.0).max(1.0));
        let row_height = (size - 4.0).max(28.0).min(size);
        let pitch = size + gap;
        let row = row_height + gap;
        // The numbered arrow remains usable even when nothing else fits.
        // Otherwise keep Applications and up to two workspaces first.
        let body = (room(gap) - row).max(0.0);
        let slots = ((body - rows.min(2) as f64 * row) / pitch) as usize;
        let show_agents = agents.is_some() && slots >= 4;
        let shortcuts =
            shortcuts.min((slots - usize::from(show_agents)).max(usize::from(body >= pitch)));
        let remaining = body - (shortcuts + usize::from(show_agents)) as f64 * pitch;
        let expanded = usize::from(show_agents && agents == Some(true));
        let remaining = remaining - expanded as f64 * row;
        let slots = ((remaining / row) as usize).min(WORKSPACE_SLOTS);
        let capacity = slots.min(rows);
        let page_size = balanced(capacity).max(1);
        let start = active.min(count.saturating_sub(1)) / page_size * page_size;
        let end = (start + page_size).min(count);
        // Reuse a spare slot for reverse navigation only when it would
        // lead somewhere different. Never displace a numbered workspace.
        let pages = count.div_ceil(page_size);
        let previous = (pages > 2 && slots > page_size).then(|| {
            if start == 0 {
                (pages - 1) * page_size
            } else {
                start - page_size
            }
        });
        let occupied = capacity.min(page_size) + usize::from(previous.is_some());
        Self {
            size,
            row_height,
            gap,
            // Balance surplus above and below the workspace group. Reserve
            // the last partial page's empty rows so the controls stay put.
            section: section(gap) + (remaining - occupied as f64 * row) / 2.0,
            shortcuts,
            agents: show_agents,
            workspaces: start..end.min(start + capacity),
            paired_width: None,
            page_size,
            previous,
            next: (count > capacity).then_some(if end == count { 0 } else { end }),
        }
    }
}

/// Combined clearance for the header and Dock on a full-height desktop.
/// Shared by the vertical panels and the compositor's list sizing.
pub const VERTICAL_CLEARANCE: u32 = 144;

/// A panel includes the transparent passage from the physical edge to its
/// floating capsule. The sensor spans the same long axis, keeping corners free.
pub fn panel_geometry(
    output: MonitorGeometry,
    edge: BarEdge,
    visible: bool,
    trigger: u32,
) -> BarPlacement {
    let width = output.width.clamp(1, 16_384);
    let height = output.height.clamp(1, 16_384);
    let vertical = edge.is_vertical();
    let long = if vertical {
        height
            .saturating_sub(VERTICAL_CLEARANCE)
            .clamp(1, if edge == BarEdge::Right { 720 } else { 680 })
    } else {
        (width * 4 / 5).clamp(1, 1_344)
    };
    let cross = if visible {
        if vertical { 90 } else { 76 }
    } else {
        trigger.clamp(1, 8)
    };
    let (w, h) = if vertical {
        (cross.min(width), long.min(height))
    } else {
        (long.min(width), cross.min(height))
    };
    let (x, y) = match edge {
        BarEdge::Left => (
            0,
            ((height - height.saturating_sub(VERTICAL_CLEARANCE).clamp(1, 680)) / 2)
                .saturating_sub(10),
        ),
        BarEdge::Right => (
            width - w,
            ((height - height.saturating_sub(VERTICAL_CLEARANCE).clamp(1, 680)) / 2)
                .saturating_sub(10),
        ),
        BarEdge::Bottom => ((width - w) / 2, height - h),
        BarEdge::Top => ((width - w) / 2, 0),
    };
    BarPlacement {
        x: output.x.saturating_add(x as i32),
        y: output.y.saturating_add(y as i32),
        width: w,
        height: h,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn launcher_borrows_only_spare_rows_for_reverse_navigation() {
        let compact = LauncherLayout::fit(66., 424., 6, Some(false), 9, 8);
        assert_eq!(compact.shortcuts, 6);
        assert!(compact.agents);
        assert_eq!(compact.workspaces, 6..9);
        assert_eq!((compact.previous, compact.next), (None, Some(0)));

        let tall = LauncherLayout::fit(60., 640., 6, Some(false), 9, 8);
        assert_eq!(tall.workspaces, 6..9);
        assert_eq!((tall.previous, tall.next), (Some(3), Some(0)));
        let expanded = LauncherLayout::fit(60., 640., 6, Some(true), 9, 8);
        assert_eq!(expanded.workspaces, tall.workspaces);
        assert_eq!((expanded.previous, expanded.next), (None, Some(0)));

        let full = LauncherLayout::fit(66., 640., 6, None, 32, 31);
        assert_eq!(full.workspaces, 28..32);
        assert_eq!((full.previous, full.next), (None, Some(0)));
    }

    #[test]
    fn direct_workspaces_preserve_touch_targets_and_all_launchers() {
        for height in [468., 496., 576., 600., 640.] {
            let closed = LauncherLayout::fit(66., height, 6, Some(false), 9, 8);
            let open = LauncherLayout::fit(66., height, 6, Some(true), 9, 0);
            assert_eq!((closed.size, closed.gap), (open.size, open.gap));
            for layout in [closed, open] {
                assert_eq!(layout.shortcuts, 6);
                assert!(layout.agents);
                assert!(layout.size >= 32. && layout.row_height >= 28.);
                assert_eq!(layout.paired_width, Some(28.));
                assert_eq!(layout.workspaces, 0..9);
                assert_eq!((layout.previous, layout.next), (None, None));
            }
        }
        let tall = LauncherLayout::fit(66., 768., 6, Some(false), 9, 4);
        assert_eq!(tall.paired_width, None);
        assert_eq!(tall.workspaces, 0..9);
        let narrow = LauncherLayout::fit(65., 560., 6, Some(false), 9, 4);
        assert_eq!(narrow.paired_width, None);
        assert_eq!(narrow.workspaces, 3..6);
    }

    #[test]
    fn launcher_keeps_active_and_wraps_even_when_only_the_footer_fits() {
        for height in [61., 96., 155., 215., 310., 440., 548., 640., 800.] {
            for count in 1..=crate::MAX_MODEL_TAGS {
                for agents in [None, Some(false), Some(true)] {
                    let mut active = 0;
                    let mut seen = vec![false; count];
                    for _ in 0..count {
                        let layout = LauncherLayout::fit(66., height, 6, agents, count, active);
                        if !layout.workspaces.is_empty() {
                            assert!(layout.workspaces.contains(&active));
                        }
                        for index in layout.workspaces {
                            seen[index] = true;
                        }
                        let Some(next) = layout.next else { break };
                        seen[next] = true;
                        active = next;
                        if active == 0 {
                            break;
                        }
                    }
                    assert_eq!(active, 0);
                    assert!(seen.iter().all(|&s| s), "{height} {count} {agents:?}");
                }
            }
        }
    }

    fn immediate_config() -> EdgeShellConfig {
        EdgeShellConfig {
            reveal_delay_ms: 0,
            hide_delay_ms: 0,
            ..EdgeShellConfig::default()
        }
    }

    fn placement() -> BarPlacement {
        BarPlacement {
            x: -1920,
            y: 100,
            width: 90,
            height: 76,
        }
    }

    #[test]
    fn control_rectangles_are_ready_only_on_a_settled_visible_panel() {
        let cfg = EdgeShellConfig::default();
        let now = Instant::now();
        let mut edge = EdgeReveal::new(RevealMode::Hover);
        assert!(!edge.controls_settled());
        edge.enter(now, &cfg);
        let reveal_at = now + Duration::from_millis(cfg.reveal_delay_ms);
        assert!(edge.tick_animated(reveal_at, 160));
        assert!(edge.visible() && edge.presented());
        assert!(!edge.controls_settled());
        assert!(edge.tick_animated(reveal_at + Duration::from_millis(80), 160));
        assert_ne!(edge.offset(BarEdge::Left, placement()), (0, 0));
        assert!(!edge.controls_settled());
        assert!(edge.tick_animated(reveal_at + Duration::from_millis(160), 160));
        assert_eq!(edge.offset(BarEdge::Left, placement()), (0, 0));
        assert!(edge.controls_settled());
        edge.dismiss();
        assert!(!edge.controls_settled());
        edge.set_mode(RevealMode::Always, false);
        assert!(edge.controls_settled());
        edge.set_mode(RevealMode::Disabled, false);
        assert!(!edge.controls_settled());
    }

    #[test]
    fn last_frame_publishes_settled_controls_even_after_progress_rounds_to_one() {
        let cfg = immediate_config();
        let now = Instant::now();
        let mut edge = EdgeReveal::new(RevealMode::Hover);
        edge.enter(now, &cfg);
        assert!(edge.tick_animated(now, 160));
        let end = now + Duration::from_millis(160);
        assert!(edge.tick_animated(end - Duration::from_nanos(1), 160));
        assert_eq!(edge.offset(BarEdge::Left, placement()), (0, 0));
        assert!(!edge.controls_settled());
        assert!(edge.tick_animated(end, 160));
        assert!(edge.controls_settled());
        assert!(!edge.tick_animated(end + Duration::from_millis(16), 160));
    }

    #[test]
    fn gliding_along_each_edge_requires_a_new_dwell_even_with_small_steps() {
        let cfg = EdgeShellConfig::default();
        let now = Instant::now();
        let delay = Duration::from_millis(cfg.reveal_delay_ms);
        for edge in [BarEdge::Left, BarEdge::Right, BarEdge::Bottom] {
            let mut reveal = EdgeReveal::new(RevealMode::Hover);
            let position = |step: u32| {
                let along = 300.0 - f64::from(step);
                if edge.is_vertical() {
                    (0.0, along)
                } else {
                    (along, 1.0)
                }
            };
            reveal.enter_sensor(now, &cfg, edge, position(0));
            // Each sample is only one pixel from the preceding one. The
            // entire pass lasts longer than two reveal delays.
            for step in 1..=28 {
                let at = now + Duration::from_millis(20 * u64::from(step));
                reveal.sensor_motion(at, &cfg, edge, position(step));
                assert!(!reveal.tick_animated(at, 160));
                assert!(!reveal.presented());
                assert!(reveal.frame_deadline().is_none());
            }
            let stopped = now + Duration::from_millis(560);
            assert_eq!(reveal.deadline(), Some(stopped + delay));
            assert!(reveal.tick_animated(stopped + delay, 160));
        }
    }

    #[test]
    fn slow_directional_motion_inside_the_jitter_radius_defers_reveal_until_rest() {
        let cfg = EdgeShellConfig::default();
        let now = Instant::now();
        for direction in [-1.0, 1.0] {
            let mut reveal = EdgeReveal::new(RevealMode::Hover);
            reveal.enter_sensor(now, &cfg, BarEdge::Bottom, (300.0, 0.0));
            // Only five pixels of travel in the first 220 ms. The previous
            // radius check alone revealed the Dock partway through this glide.
            for step in 1..=15 {
                let at = now + Duration::from_millis(40 * step);
                let x = 300.0 + direction * step as f64;
                reveal.sensor_motion(at, &cfg, BarEdge::Bottom, (x, 0.0));
                assert!(!reveal.tick(at));
            }
            let stopped = now + Duration::from_millis(600);
            assert_eq!(
                reveal.deadline(),
                Some(stopped + Duration::from_millis(cfg.reveal_delay_ms))
            );
            assert!(reveal.tick(reveal.deadline().unwrap()));
        }
    }

    #[test]
    fn fractional_edge_glides_accumulate_whole_steps_in_both_directions() {
        let cfg = EdgeShellConfig::default();
        let now = Instant::now();
        let delay = Duration::from_millis(cfg.reveal_delay_ms);
        for edge in [BarEdge::Left, BarEdge::Right, BarEdge::Bottom] {
            for dx in [-0.875, 0.875] {
                let mut reveal = EdgeReveal::new(RevealMode::Hover);
                let point = |step: u64| {
                    let along = 300.0 + dx * step as f64;
                    if edge.is_vertical() {
                        (1.0, along)
                    } else {
                        (along, 1.0)
                    }
                };
                reveal.enter_sensor(now, &cfg, edge, point(0));
                // Four fractional samples cover 3.5 physical pixels before
                // the original deadline. Discarding the remainder counts two.
                for step in 1..=10 {
                    let at = now + Duration::from_millis(45 * step);
                    reveal.sensor_motion(at, &cfg, edge, point(step));
                    assert!(!reveal.tick(at), "{edge:?} {dx} step {step}");
                }
                let deadline = now + Duration::from_millis(450) + delay;
                assert_eq!(reveal.deadline(), Some(deadline));
                assert!(reveal.tick(deadline));
            }
        }
    }

    #[test]
    fn fractional_travel_cannot_be_borrowed_across_reversals() {
        let cfg = EdgeShellConfig::default();
        let now = Instant::now();
        let mut reveal = EdgeReveal::new(RevealMode::Hover);
        reveal.enter_sensor(now, &cfg, BarEdge::Left, (0.0, 100.0));
        // Each >= 1 px reversal breaks the run, despite the overall drift.
        for (ms, y) in [
            (40, 101.875),
            (80, 100.5),
            (120, 102.75),
            (160, 101.5),
            (200, 103.875),
        ] {
            reveal.sensor_motion(
                now + Duration::from_millis(ms),
                &cfg,
                BarEdge::Left,
                (0.0, y),
            );
        }
        assert!(reveal.tick(now + Duration::from_millis(cfg.reveal_delay_ms)));
    }

    #[test]
    fn dismissal_after_pointer_exit_accepts_the_first_new_dwell() {
        let cfg = EdgeShellConfig::default();
        let now = Instant::now();
        let mut reveal = EdgeReveal::new(RevealMode::Hover);
        reveal.set_mode(RevealMode::Hover, true);
        reveal.leave(now, &cfg);
        reveal.dismiss_with_pointer(false);
        assert!(reveal.deadline().is_none());
        reveal.enter_sensor(now, &cfg, BarEdge::Left, (1.0, 100.0));
        assert!(reveal.tick(now + Duration::from_millis(cfg.reveal_delay_ms)));
    }

    #[test]
    fn jitter_and_pushing_into_the_edge_keep_the_original_deadline() {
        let cfg = EdgeShellConfig {
            trigger_pixels: 8,
            ..EdgeShellConfig::default()
        };
        let now = Instant::now();
        let mut reveal = EdgeReveal::new(RevealMode::Hover);
        reveal.enter_sensor(now, &cfg, BarEdge::Right, (0.0, 100.0));
        for (ms, y) in [(40, 106.0), (90, 94.0), (200, 101.5)] {
            reveal.sensor_motion(
                now + Duration::from_millis(ms),
                &cfg,
                BarEdge::Right,
                (7.0, y),
            );
        }
        assert!(!reveal.tick(now + Duration::from_millis(219)));
        assert!(reveal.tick(now + Duration::from_millis(220)));
    }

    #[test]
    fn leaving_discards_partial_dwell_and_motion_alone_cannot_rearm_it() {
        let cfg = EdgeShellConfig {
            reveal_delay_ms: 120,
            ..EdgeShellConfig::default()
        };
        let now = Instant::now();
        let mut reveal = EdgeReveal::new(RevealMode::Hover);
        let edge = BarEdge::Bottom;
        reveal.enter_sensor(now, &cfg, edge, (30.0, 0.0));
        reveal.leave(now + Duration::from_millis(100), &cfg);
        reveal.sensor_motion(now + Duration::from_millis(105), &cfg, edge, (80.0, 0.0));
        assert!(reveal.deadline().is_none());
        let reentry = now + Duration::from_millis(110);
        reveal.enter_sensor(reentry, &cfg, edge, (80.0, 0.0));
        assert!(!reveal.tick(now + Duration::from_millis(120)));
        let moved = reentry + Duration::from_millis(60);
        reveal.sensor_motion(moved, &cfg, edge, (97.5, 0.0));
        assert_eq!(reveal.deadline(), Some(moved + Duration::from_millis(120)));
        reveal.dismiss();
        reveal.sensor_motion(moved, &cfg, edge, (130.0, 0.0));
        reveal.enter_sensor(moved, &cfg, edge, (160.0, 0.0));
        assert!(reveal.deadline().is_none());
    }

    #[test]
    fn an_explicit_zero_delay_never_waits_for_stillness() {
        let cfg = immediate_config();
        let now = Instant::now();
        let mut reveal = EdgeReveal::new(RevealMode::Hover);
        reveal.enter_sensor(now, &cfg, BarEdge::Left, (1.0, 30.0));
        reveal.sensor_motion(
            now + Duration::from_millis(1),
            &cfg,
            BarEdge::Left,
            (0.0, 70.0),
        );
        assert_eq!(reveal.deadline(), Some(now));
        assert!(reveal.tick(now + Duration::from_millis(1)));
    }

    #[test]
    fn animated_reveal_retains_delays_and_finishes_without_extra_frames() {
        let cfg = EdgeShellConfig::default();
        let now = Instant::now();
        let mut edge = EdgeReveal::new(RevealMode::Hover);
        edge.enter(now, &cfg);
        let reveal_at = now + Duration::from_millis(cfg.reveal_delay_ms);
        edge.enter(now + Duration::from_millis(50), &cfg);
        assert_eq!(edge.deadline(), Some(reveal_at));
        assert!(!edge.tick_animated(reveal_at - Duration::from_millis(1), 160));
        assert!(!edge.presented());
        assert!(edge.frame_deadline().is_none());
        assert!(edge.tick_animated(reveal_at, 160));
        assert!(edge.visible() && edge.presented());
        assert_eq!(edge.offset(BarEdge::Left, placement()), (-90, 0));
        assert_eq!(
            edge.frame_deadline(),
            Some(reveal_at + Duration::from_millis(16))
        );
        assert!(edge.deadline().is_none());
        assert!(edge.tick_animated(reveal_at + Duration::from_millis(80), 160));
        let x = edge.offset(BarEdge::Left, placement()).0;
        assert!(x > -90 && x < 0);
        assert!(edge.tick_animated(reveal_at + Duration::from_secs(5), 160));
        assert_eq!(edge.offset(BarEdge::Left, placement()), (0, 0));
        assert!(edge.frame_deadline().is_none());
        assert!(!edge.tick_animated(reveal_at + Duration::from_secs(6), 160));
    }

    #[test]
    fn frequent_events_do_not_postpone_frames_or_advance_presentation() {
        let cfg = immediate_config();
        let now = Instant::now();
        let mut edge = EdgeReveal::new(RevealMode::Hover);
        edge.enter(now, &cfg);
        edge.tick_animated(now, 250);
        let first_frame = edge.frame_deadline();
        let offset = edge.offset(BarEdge::Bottom, placement());
        for ms in 1..16 {
            let at = now + Duration::from_millis(ms);
            edge.enter(at, &cfg);
            assert!(!edge.tick_animated(at, 250));
            assert_eq!(edge.frame_deadline(), first_frame);
            assert_eq!(edge.offset(BarEdge::Bottom, placement()), offset);
        }
        assert!(edge.tick_animated(now + Duration::from_millis(16), 250));
        assert_eq!(edge.frame_deadline(), Some(now + Duration::from_millis(32)));
        assert!(edge.offset(BarEdge::Bottom, placement()).1 < offset.1);
        // A reduced-motion update bypasses the scheduled frame.
        assert!(edge.tick_animated(now + Duration::from_millis(17), 0));
        assert_eq!(edge.offset(BarEdge::Bottom, placement()), (0, 0));
        assert!(edge.frame_deadline().is_none());
    }

    #[test]
    fn outgoing_panel_stays_present_until_it_reaches_the_edge() {
        let cfg = immediate_config();
        let now = Instant::now();
        let mut edge = EdgeReveal::new(RevealMode::Hover);
        edge.enter(now, &cfg);
        edge.tick_animated(now, 160);
        edge.tick_animated(now + Duration::from_millis(160), 160);
        let leave = now + Duration::from_secs(1);
        edge.leave(leave, &cfg);
        assert!(edge.tick_animated(leave, 160));
        assert!(!edge.visible() && edge.presented());
        assert_eq!(edge.offset(BarEdge::Bottom, placement()), (0, 0));
        edge.tick_animated(leave + Duration::from_millis(80), 160);
        let y = edge.offset(BarEdge::Bottom, placement()).1;
        assert!(y > 0 && y < 76);
        assert!(edge.tick_animated(leave + Duration::from_millis(160), 160));
        assert!(!edge.presented());
        assert_eq!(edge.offset(BarEdge::Bottom, placement()), (0, 76));
        assert!(edge.frame_deadline().is_none());
    }

    #[test]
    fn reentering_an_outgoing_panel_reverses_without_a_second_delay() {
        let cfg = EdgeShellConfig::default();
        let now = Instant::now();
        let mut edge = EdgeReveal::new(RevealMode::Hover);
        edge.set_mode(RevealMode::Hover, true);
        edge.leave(now, &cfg);
        let leave = now + Duration::from_millis(400);
        edge.tick_animated(leave, 160);
        let midway = leave + Duration::from_millis(32);
        edge.tick_animated(midway, 160);
        let offset = edge.offset(BarEdge::Right, placement());
        assert!(offset.0 > 0 && offset.0 < 90);
        edge.enter_sensor(midway, &cfg, BarEdge::Right, (0.0, 10.0));
        edge.sensor_motion(midway, &cfg, BarEdge::Right, (0.0, 200.0));
        assert_eq!(edge.deadline(), Some(midway));
        assert!(edge.tick_animated(midway, 160));
        assert!(edge.visible());
        assert_eq!(edge.offset(BarEdge::Right, placement()), offset);
        edge.tick_animated(midway + Duration::from_millis(16), 160);
        assert!(edge.offset(BarEdge::Right, placement()).0 < offset.0);
        edge.tick_animated(midway + Duration::from_millis(160), 160);
        assert_eq!(edge.offset(BarEdge::Right, placement()), (0, 0));
        assert!(edge.frame_deadline().is_none());
    }

    #[test]
    fn reduced_motion_live_changes_finish_both_directions_immediately() {
        let cfg = immediate_config();
        let now = Instant::now();
        let mut edge = EdgeReveal::new(RevealMode::Hover);
        edge.enter(now, &cfg);
        edge.tick_animated(now, 160);
        assert!(edge.tick_animated(now + Duration::from_millis(16), 0));
        assert_eq!(edge.offset(BarEdge::Top, placement()), (0, 0));
        assert!(edge.frame_deadline().is_none());
        edge.leave(now + Duration::from_secs(1), &cfg);
        assert!(edge.tick_animated(now + Duration::from_secs(1), 0));
        assert!(!edge.presented());
        assert!(edge.frame_deadline().is_none());
    }

    #[test]
    fn dismissal_mode_changes_and_settle_retire_motion() {
        let cfg = immediate_config();
        let now = Instant::now();
        let mut edge = EdgeReveal::new(RevealMode::Hover);
        edge.enter(now, &cfg);
        edge.tick_animated(now, 160);
        edge.dismiss();
        assert!(!edge.presented());
        assert!(edge.frame_deadline().is_none());
        edge.enter(now, &cfg);
        edge.tick_animated(now + Duration::from_secs(1), 160);
        assert!(!edge.presented());
        edge.leave(now, &cfg);
        edge.enter(now, &cfg);
        edge.tick_animated(now, 160);
        edge.set_mode(RevealMode::Always, false);
        assert!(edge.presented());
        assert_eq!(edge.offset(BarEdge::Left, placement()), (0, 0));
        assert!(edge.frame_deadline().is_none());
        edge.set_mode(RevealMode::Disabled, true);
        assert!(!edge.presented());
        edge.set_mode(RevealMode::Hover, false);
        edge.enter(now, &cfg);
        edge.tick_animated(now, 160);
        edge.settle();
        assert_eq!(edge.offset(BarEdge::Left, placement()), (0, 0));
        assert!(edge.frame_deadline().is_none());
    }

    #[test]
    fn legacy_ticks_still_change_visibility_without_animation() {
        let cfg = immediate_config();
        let now = Instant::now();
        let mut edge = EdgeReveal::new(RevealMode::Hover);
        edge.enter(now, &cfg);
        assert!(edge.tick(now));
        assert_eq!(edge.offset(BarEdge::Left, placement()), (0, 0));
        assert!(edge.frame_deadline().is_none());
        edge.leave(now, &cfg);
        assert!(edge.tick(now));
        assert!(!edge.presented());
    }

    #[test]
    fn directional_offsets_are_bounded_independent_of_monitor_origin() {
        let edge = EdgeReveal::new(RevealMode::Hover);
        for (side, expected) in [
            (BarEdge::Left, (-90, 0)),
            (BarEdge::Right, (90, 0)),
            (BarEdge::Top, (0, -76)),
            (BarEdge::Bottom, (0, 76)),
        ] {
            assert_eq!(edge.offset(side, placement()), expected);
        }
        let huge = BarPlacement {
            width: u32::MAX,
            height: u32::MAX,
            ..placement()
        };
        assert_eq!(edge.offset(BarEdge::Left, huge), (-i32::MAX, 0));
        assert_eq!(edge.offset(BarEdge::Bottom, huge), (0, i32::MAX));
    }

    #[test]
    fn separate_edges_and_hide_delays_do_not_schedule_idle_frames() {
        let cfg = EdgeShellConfig::default();
        let now = Instant::now();
        let mut left = EdgeReveal::new(RevealMode::Hover);
        let right = EdgeReveal::new(RevealMode::Hover);
        left.set_mode(RevealMode::Hover, true);
        left.leave(now, &cfg);
        left.tick_animated(now + Duration::from_millis(399), 160);
        assert!(left.visible());
        assert!(left.frame_deadline().is_none());
        assert!(!right.visible() && !right.presented());
        assert!(right.frame_deadline().is_none());
        left.enter(now + Duration::from_millis(399), &cfg);
        assert!(!left.tick_animated(now + Duration::from_secs(1), 160));
        assert!(left.visible());
        assert!(left.deadline().is_none());
        assert!(left.frame_deadline().is_none());
    }

    #[test]
    fn sensors_reach_beyond_the_painted_capsule_on_large_outputs() {
        let output = MonitorGeometry {
            x: -3840,
            y: 100,
            width: 3840,
            height: 2160,
        };
        for (edge, x, y) in [
            (BarEdge::Left, -3840, 110),
            (BarEdge::Right, -1, 2240),
            (BarEdge::Bottom, -3830, 2259),
        ] {
            let sensor = trigger_geometry(output, edge, 2);
            assert!(contains_pointer(sensor, x, y));
            assert!(!contains_pointer(
                panel_geometry(output, edge, true, 2),
                x,
                y
            ));
        }
    }

    #[test]
    fn manual_dismiss_waits_for_a_fresh_entry_and_preserves_other_edges() {
        let cfg = EdgeShellConfig::default();
        let now = Instant::now();
        for mode in [RevealMode::Hover, RevealMode::Always] {
            let mut edge = EdgeReveal::new(mode);
            let other = EdgeReveal::new(RevealMode::Always);
            edge.enter(now, &cfg);
            edge.tick(now + Duration::from_secs(1));
            assert!(edge.visible());
            edge.leave(now, &cfg);
            edge.dismiss();
            assert!(!edge.visible());
            assert!(edge.deadline().is_none());
            edge.enter(now, &cfg); // Crossing generated by hiding the window.
            assert!(!edge.tick(now + Duration::from_secs(1)));
            assert!(!edge.visible());
            edge.leave(now, &cfg);
            edge.enter(now, &cfg);
            let reveal_at = now + Duration::from_millis(cfg.reveal_delay_ms);
            assert!(!edge.tick(reveal_at - Duration::from_millis(1)));
            assert!(edge.tick(reveal_at));
            assert!(other.visible());
        }
        let mut disabled = EdgeReveal::new(RevealMode::Disabled);
        disabled.dismiss();
        disabled.leave(now, &cfg);
        disabled.enter(now, &cfg);
        assert!(!disabled.tick(now + Duration::from_secs(1)));
        disabled.set_mode(RevealMode::Always, false);
        assert!(disabled.visible());
    }

    #[test]
    fn live_pin_changes_cancel_old_hover_deadlines() {
        let config = EdgeShellConfig::default();
        let now = Instant::now();
        let mut edge = EdgeReveal::new(RevealMode::Hover);
        edge.enter(now, &config);
        edge.set_mode(RevealMode::Always, false);
        edge.leave(now, &config);
        assert!(edge.visible());
        assert!(edge.deadline().is_none());
        edge.set_mode(RevealMode::Hover, true);
        assert!(edge.visible());
        edge.set_mode(RevealMode::Disabled, true);
        assert!(!edge.visible());
        assert!(!edge.tick(now + Duration::from_secs(10)));
    }
    #[test]
    fn independent_edges_cancel_accidental_entries_and_delay_hiding() {
        let cfg = EdgeShellConfig::default();
        let now = Instant::now();
        let mut left = EdgeReveal::new(cfg.left);
        let right = EdgeReveal::new(cfg.right);
        left.enter(now, &cfg);
        left.leave(now + Duration::from_millis(20), &cfg);
        assert!(!left.tick(now + Duration::from_secs(1)));
        left.enter(now, &cfg);
        assert!(left.tick(now + Duration::from_millis(cfg.reveal_delay_ms)));
        assert!(left.visible());
        assert!(!right.visible());
        left.leave(now, &cfg);
        left.enter(now + Duration::from_millis(300), &cfg);
        assert!(!left.tick(now + Duration::from_secs(1)));
        assert!(left.visible());
        left.leave(now, &cfg);
        assert!(left.tick(now + Duration::from_millis(400)));
        assert!(!left.visible());
    }
    #[test]
    fn pinned_and_disabled_edges_ignore_pointer_timing() {
        for mode in [RevealMode::Always, RevealMode::Disabled] {
            let mut edge = EdgeReveal::new(mode);
            let cfg = EdgeShellConfig::default();
            edge.enter(Instant::now(), &cfg);
            edge.leave(Instant::now(), &cfg);
            assert!(edge.deadline().is_none());
            assert_eq!(edge.visible(), mode == RevealMode::Always);
        }
    }
    #[test]
    fn rectangles_stay_on_tiny_negative_and_scaled_outputs() {
        for (width, height) in [(1, 1), (32, 20), (1920, 1080), (3840, 2160)] {
            let output = MonitorGeometry {
                x: -1920,
                y: -1080,
                width,
                height,
            };
            for edge in [BarEdge::Left, BarEdge::Right, BarEdge::Bottom] {
                for visible in [false, true] {
                    let rect = panel_geometry(output, edge, visible, 2);
                    assert!(rect.width > 0 && rect.height > 0);
                    assert!(rect.x >= output.x && rect.y >= output.y);
                    assert!(
                        i64::from(rect.x) + i64::from(rect.width)
                            <= i64::from(output.x) + i64::from(width)
                    );
                    assert!(
                        i64::from(rect.y) + i64::from(rect.height)
                            <= i64::from(output.y) + i64::from(height)
                    );
                }
            }
        }
    }
}
