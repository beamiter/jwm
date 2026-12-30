//! The tags overview shows every tag of the unlocked monitors at once.
//!
//! One cell per tag, each carrying the tag's number and a line-drawn
//! wireframe of its windows. The panel itself is drawn by the compositors
//! from [`crate::backend::compositor_common::tags_grid`]; everything that
//! decides *what* it shows and what a keystroke or a click means lives here.
//!
//! Unlike the layout picker nothing is previewed: the desktop behind the
//! panel never changes while the grid is up, so cancelling is simply closing
//! and confirming is an ordinary tag jump (`Jwm::view`).
//!
//! A cell press only arms a [`PendingCellPress`]. An undragged release on
//! that cell jumps to its tag. A window dragged to a different cell moves
//! there with a replaced tag mask; returning to the source or releasing
//! outside the cells cancels. The compositor-facing [`TagsGridCell`] carries
//! no window identity, so the snapshot keeps a parallel id per outline in
//! [`TagsOverviewState::window_ids`] for the drag to resolve.

use crate::backend::api::{Backend, ExposeNavDirection, LiveTagsCell, TagsGridCell, TagsGridDrag};
use crate::backend::common_define::WindowId;
use crate::backend::compositor_common::expose::{expose_grid_cols, move_expose_selection};
use crate::backend::compositor_common::tags_grid;
use crate::config::CONFIG;
use crate::core::models::{ClientKey, MonitorKey};
use crate::core::types::Rect;
use crate::jwm::Jwm;
use crate::jwm::features::SystemUiState;
use crate::jwm::features::toggles::{SystemUiPointerGrab, configured_feature_toggle_allowed};
use crate::jwm::types::WMArgEnum;
use std::collections::HashMap;

mod search;
mod windows;

/// One client's slice of the snapshot, narrow enough for the cell builder to
/// be tested without a window manager.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TagClientFrame {
    /// Raw window id. The compositor-facing cell keeps only rectangles, so
    /// the drag gesture resolves which window a wireframe is through this.
    pub win: u64,
    /// Raw `ClientState::tags`. Sticky windows have theirs rewritten to the
    /// active mask by `Jwm::update_sticky_tags`, which is why stickiness is
    /// carried separately.
    pub tags: u32,
    /// `ClientState::is_sticky`: the window floats above every tag.
    pub sticky: bool,
    /// Minimized (`ClientState::is_hidden`): draws no outline, but the tag
    /// still reads occupied.
    pub minimized: bool,
    /// Swallowed by a terminal child (`ClientState::is_swallowed`): same
    /// treatment as minimized — it owns no screen real estate.
    pub swallowed: bool,
    /// Demanding attention (`ClientState::is_urgent`): the tag gets the
    /// attention dot, following the status bar's urgent mask.
    pub urgent: bool,
    /// The window's *visible* rectangle in global coordinates. Callers must
    /// resolve parked windows through `ClientGeometry::hidden_restore_rect`
    /// before filling this in; the builder takes the rect verbatim.
    pub rect: [i32; 4],
}

/// A button press on a cell, held until its release settles what it meant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingCellPress {
    /// The cell the press landed on.
    pub cell: usize,
    /// The wireframe hit under the press, as the window's raw id — resolved
    /// through [`TagsOverviewState::window_ids`]. `None` on an empty cell or
    /// the gaps between wireframes: such a press can only ever settle as the
    /// click's view jump, never as a drag.
    pub window: Option<u64>,
    /// The press crossed into another cell with a window in hand: the
    /// gesture is a drag, and its release drops the window on the cell under
    /// it.
    pub dragging: bool,
}

/// The window the user was working in when the grid opened. An activation
/// or a move while browsing must never silently substitute a new source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct KeyboardSource {
    key: ClientKey,
    cell: usize,
    tags: u32,
}

/// The open panel's state: a snapshot of the monitor's tags plus the
/// keyboard highlight and an in-flight pointer press.
#[derive(Debug, Clone)]
pub struct TagsOverviewState {
    /// One cell per tag, in tag order.
    pub cells: Vec<TagsGridCell>,
    /// Parallel to `cells[*].windows`: the raw window id behind every
    /// outline, in the same back-to-front order. The API's [`TagsGridCell`]
    /// carries no identity, so the drag gesture keeps its map here, on the
    /// WM side of the snapshot.
    pub window_ids: Vec<Vec<u64>>,
    /// The sticky windows of the snapshot. They draw in every cell and go
    /// live like any other outline, but a wireframe drag never arms on one:
    /// `move_client_to_tag` would rewrite a mask that stickiness ignores
    /// and the next `view` puts back — a gesture with no observable effect.
    pub sticky_windows: Vec<u64>,
    /// Columns of the grid the cells are walked (and drawn) in.
    pub cols: u32,
    /// Highlighted cell: a tag index, stable across rebuilds.
    pub selected: usize,
    /// Unlike the opening highlight, this selection can switch the view.
    selection_explicit: bool,
    search: Option<search::Search>,
    windows: Option<Box<windows::WorkspaceWindows>>,
    /// Stack order per matching workspace, including minimized clients.
    /// Generational keys stay on the WM side, even while browsing titles.
    window_matches: Vec<Vec<ClientKey>>,
    keyboard_source: Option<KeyboardSource>,
    /// The pointer press waiting for its release, if one is down.
    pub pending: Option<PendingCellPress>,
    /// Current pointer destination. The selected keyboard cell can remain
    /// highlighted after the pointer leaves the grid, so it cannot own a drop.
    drag_target: Option<usize>,
    /// A successful transfer belongs to this exact client on the selected
    /// workspace. Reusing an XID or browsing elsewhere retires the message.
    transferred: Option<ClientKey>,
    /// X11 retains the modal grab until this closing Escape is released.
    dismiss_on_release: Option<u8>,
    /// The monitor the cells describe and the viewport was pushed for.
    /// `None` for a snapshot built without one (tests); the flush treats
    /// that like any other mismatch with the selected monitor.
    pub monitor: Option<MonitorKey>,
    /// Cell targets retain generational monitor identities across unplug/replug.
    pub targets: Vec<(MonitorKey, usize)>,
    /// A held gesture belongs to this exact output and work-area geometry.
    pub output_geometry: Vec<(MonitorKey, [i32; 8])>,
    /// Snapshot identities prevent a recycled native window from accepting a drag.
    pub client_keys: HashMap<u64, ClientKey>,
}

impl TagsOverviewState {
    /// Open the overview on the monitor's current tag. A multi-tag view
    /// pre-selects its lowest set bit, matching `Jwm::primary_tag_index`.
    pub fn new(
        clients: &[TagClientFrame],
        active_tags: u32,
        work: [i32; 4],
        tags_length: usize,
    ) -> Self {
        let (cells, window_ids) = build_cells_with_ids(clients, active_tags, work, tags_length);
        let cols = grid_cols(cells.len(), work);
        let selected = if active_tags == 0 || active_tags == u32::MAX {
            0
        } else {
            (active_tags.trailing_zeros() as usize).min(cells.len().saturating_sub(1))
        };
        let sticky_windows = clients
            .iter()
            .filter(|client| client.sticky)
            .map(|client| client.win)
            .collect();
        Self {
            cells,
            window_ids,
            sticky_windows,
            cols,
            selected,
            ..Self::empty()
        }
    }

    fn empty() -> Self {
        Self {
            cells: Vec::new(),
            window_ids: Vec::new(),
            sticky_windows: Vec::new(),
            cols: 1,
            selected: 0,
            selection_explicit: false,
            search: None,
            windows: None,
            window_matches: Vec::new(),
            keyboard_source: None,
            pending: None,
            drag_target: None,
            transferred: None,
            dismiss_on_release: None,
            monitor: None,
            targets: Vec::new(),
            output_geometry: Vec::new(),
            client_keys: HashMap::new(),
        }
    }

    /// A new physical key belongs to the open overview's normal actions.
    /// Cancel the pending dismissal before dispatching that operation.
    pub(crate) fn cancel_dismiss_for_press(&mut self, keycode: u8) {
        if self
            .dismiss_on_release
            .is_some_and(|closing| closing != keycode)
        {
            self.dismiss_on_release = None;
        }
    }

    pub(super) fn just_transferred(&self) -> bool {
        self.transferred.is_some() && self.pending.is_none()
    }

    pub(super) fn has_keyboard_source(&self) -> bool {
        self.keyboard_source.is_some()
    }

    /// The window a press on `cells[cell].windows[outline]` can drag, if
    /// that outline is draggable at all. Every outline has an id (the live
    /// cell needs them all), but a sticky window's is withheld here so its
    /// press settles as the click and never as a no-op drop.
    pub fn drag_source(&self, cell: usize, outline: usize) -> Option<u64> {
        let window = *self.window_ids.get(cell)?.get(outline)?;
        (!self.sticky_windows.contains(&window)).then_some(window)
    }

    /// Name the actual drop destination, including its display when needed.
    /// The keyboard highlight can remain on a cell after the pointer leaves.
    pub(super) fn caption(&self) -> String {
        let target = self.drag_feedback().and_then(|drag| drag.target);
        let Some(cell) = self.cells.get(target.unwrap_or(self.selected)) else {
            return String::new();
        };
        let n = cell.tag_index + 1;
        let label = match cell.output_number {
            Some(output) => format!("Display {} / Workspace {n}", output + 1),
            None => format!("Workspace {n}"),
        };
        if target.is_some() {
            format!("Move to {label}")
        } else if self.just_transferred() {
            format!("Moved to {label}")
        } else if let Some(matches) = cell.summary.matches {
            match matches {
                0 => "No matching workspaces".into(),
                1 => format!("{label}  ·  1 matching window"),
                n => format!("{label}  ·  {n} matching windows"),
            }
        } else {
            let current = if cell.active { "  ·  Current" } else { "" };
            match cell.summary.count {
                0 => format!("{label}{current}"),
                1 => format!("{label}{current}  ·  1 window"),
                count => format!("{label}{current}  ·  {count} windows"),
            }
        }
    }

    /// The painted source and drop destination belong to this exact gesture.
    /// Resolve the outline again after rebuilds so drawing never highlights
    /// another window merely because its old position was reused.
    pub(crate) fn drag_feedback(&self) -> Option<TagsGridDrag> {
        let pending = self.pending?;
        let window = pending.window?;
        if self.sticky_windows.contains(&window) {
            return None;
        }
        let outline = self
            .window_ids
            .get(pending.cell)?
            .iter()
            .position(|id| *id == window)?;
        self.cells.get(pending.cell)?.windows.get(outline)?;
        let target = self.drag_target.filter(|target| {
            pending.dragging && *target != pending.cell && *target < self.cells.len()
        });
        Some(TagsGridDrag {
            source: pending.cell,
            outline,
            target,
        })
    }

    /// Move the highlight one step through the grid. Movement clamps at row
    /// and grid edges instead of wrapping — the exact semantics of the expose
    /// walk, shared through [`move_expose_selection`]. Returns whether the
    /// selection actually moved, so a clamped arrow costs no redraw.
    pub fn move_selection(&mut self, direction: ExposeNavDirection) -> bool {
        if self.pending.is_some() {
            return false;
        }
        let mut index = self.selected;
        while let Some(next) =
            move_expose_selection(Some(index), direction, self.cells.len(), self.cols)
        {
            if next == index {
                break;
            }
            if self.matches_search(next) {
                return self.select_cell(next);
            }
            index = next;
        }
        false
    }

    /// Tab walks only occupied workspaces in display order. An empty
    /// selection is a valid starting point, including after moving a window.
    pub(crate) fn cycle_occupied(&mut self, backwards: bool) -> bool {
        let len = self.cells.len();
        if self.pending.is_some() || self.selected >= len {
            return false;
        }
        let next = (1..len)
            .map(|step| (self.selected + if backwards { len - step } else { step }) % len)
            .find(|&index| self.cells[index].occupied && self.matches_search(index));
        next.is_some_and(|index| self.select_cell(index))
    }

    /// Jump the highlight to the first or last cell. Returns whether the
    /// selection actually moved (Home on cell 0 / End on the last cell are
    /// no-ops for redraw).
    pub fn jump_selection_edge(&mut self, to_end: bool) -> bool {
        if self.cells.is_empty() || self.pending.is_some() {
            return false;
        }
        let mut candidates = (0..self.cells.len()).filter(|&i| self.matches_search(i));
        let next = if to_end {
            candidates.next_back()
        } else {
            candidates.next()
        };
        next.is_some_and(|index| self.select_cell(index))
    }

    /// Page Up / Page Down: jump by one grid row (`cols` cells), clamping at
    /// the ends — the twin of the switcher's page step against a wrapping
    /// arrow walk.
    pub fn page_selection(&mut self, direction: isize) -> bool {
        if self.cells.is_empty() || direction == 0 || self.pending.is_some() {
            return false;
        }
        let step = self.cols.max(1) as usize;
        let next = if direction < 0 {
            self.selected.saturating_sub(step)
        } else {
            self.selected.saturating_add(step).min(self.cells.len() - 1)
        };
        let next = if direction < 0 {
            (0..=next).rev().find(|&i| self.matches_search(i))
        } else {
            (next..self.cells.len()).find(|&i| self.matches_search(i))
        };
        next.is_some_and(|index| self.select_cell(index))
    }

    fn select_cell(&mut self, next: usize) -> bool {
        if self.selected == next {
            return false;
        }
        self.clear_window_choice();
        self.selected = next;
        self.selection_explicit = true;
        self.transferred = None;
        true
    }
}

/// Start with Exposé's aspect-based row count, then use the fewest columns
/// that fit those rows. Nine workspaces on a laptop form three full rows
/// instead of leaving a lone cell on the bottom row. Multiple displays use
/// their own one-output-per-row layout in `tags_overview_state`.
pub fn grid_cols(tags_length: usize, work: [i32; 4]) -> u32 {
    let count = tags_length.max(1);
    let columns = expose_grid_cols(count, work[2] as f32, work[3] as f32).max(1) as usize;
    let rows = count.div_ceil(columns);
    count.div_ceil(rows) as u32
}

/// The tag mask a commit jumps to. `None` when a config reload shrank the
/// tag list out from under the open panel; the caller treats that as a
/// cancel.
pub fn commit_mask(selected: usize, tags_length: usize) -> Option<u32> {
    if selected >= tags_length {
        return None;
    }
    1u32.checked_shl(selected as u32)
}

/// What a resolved pointer hit means for a press on the open overview.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TagsOverviewPress {
    /// On a cell: arm it. What the gesture settles into — the click's view
    /// jump or a wireframe drag's window move — is the release's call.
    Cell(usize),
    /// On the dimmed desktop around the panel: the mouse's Escape, answered
    /// on the press itself so the panel is gone before the button comes up.
    Cancel,
    /// Inside the panel but on no cell: swallow the press.
    Keep,
}

/// Decide a press from its hit-test. A cell arms a pending press; the modal
/// scrim cancels immediately; the panel's dead space — the title, caption
/// and hint bands and the gaps between cells — swallows the press, so a
/// click can never fall through to the desktop the panel is modal over.
pub fn plan_press(hit: Option<usize>, in_panel: bool) -> TagsOverviewPress {
    match (hit, in_panel) {
        (Some(index), _) => TagsOverviewPress::Cell(index),
        (None, true) => TagsOverviewPress::Keep,
        (None, false) => TagsOverviewPress::Cancel,
    }
}

/// What a release settles the pending press into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TagsOverviewRelease {
    /// Press and release on one cell: the click — jump to that tag and
    /// close, exactly what the cell committed on press before the grid
    /// learned to drag.
    View(usize),
    /// A wireframe dragged onto another cell: move its window to that tag.
    MoveToTag {
        /// Raw window id, as [`PendingCellPress::window`] recorded it.
        window: u64,
        /// Target cell, i.e. target tag index.
        target: usize,
    },
    /// Landing nowhere meaningful — the scrim, the panel's dead space, or a
    /// cell crossed without a drag in flight: just disarm the press. In
    /// particular a release on the scrim never cancels the panel; cancelling
    /// is the scrim *press*'s job, so a misdrag that started on a cell stays
    /// harmless.
    Disarm,
}

/// Settle a release from the press it answers and the cell it lands on.
/// A release on the source is a click only if there was no drag. A drag
/// released on the source cell cancels without changing the view.
pub fn plan_release(pending: PendingCellPress, release_cell: Option<usize>) -> TagsOverviewRelease {
    match (release_cell, pending.dragging) {
        (Some(cell), false) if cell == pending.cell => TagsOverviewRelease::View(cell),
        (Some(target), true) if target != pending.cell => match pending.window {
            Some(window) => TagsOverviewRelease::MoveToTag { window, target },
            // A drag by definition holds a window; the arm stays total.
            None => TagsOverviewRelease::Disarm,
        },
        _ => TagsOverviewRelease::Disarm,
    }
}

/// Build one cell per tag from the snapshot.
///
/// Occupied follows the status bar's `calculate_tag_masks`: any window on
/// the tag counts, minimized and swallowed ones included, while windows
/// floating above the tag axis — sticky ones, or clients spanning every tag
/// — draw everywhere but mark nothing occupied. Urgent follows the exact
/// same rule, so a tag's attention dot can never appear on a cell that does
/// not also read occupied. Outlines are normalized to the work area and
/// clipped to `0.0..=1.0`: a floating window may hang off the area, but its
/// wireframe may not poke through the cell.
pub fn build_cells(
    clients: &[TagClientFrame],
    active_tags: u32,
    work: [i32; 4],
    tags_length: usize,
) -> Vec<TagsGridCell> {
    build_cells_with_ids(clients, active_tags, work, tags_length).0
}

/// [`build_cells`] plus, parallel to each cell's `windows`, the raw window
/// id behind every outline. The two vectors are pushed together, so
/// `window_ids[i][j]` is always the window `cells[i].windows[j]` draws.
fn build_cells_with_ids(
    clients: &[TagClientFrame],
    active_tags: u32,
    work: [i32; 4],
    tags_length: usize,
) -> (Vec<TagsGridCell>, Vec<Vec<u64>>) {
    let tags_length = tags_length.clamp(1, 31);
    let [wx, wy, ww, wh] = work;
    let full_mask = (1u32 << tags_length) - 1;

    let mut cells: Vec<TagsGridCell> = (0..tags_length)
        .map(|tag_index| TagsGridCell {
            tag_index,
            output_number: None,
            windows: Vec::new(),
            summary: Default::default(),
            occupied: false,
            urgent: false,
            active: (active_tags >> tag_index) & 1 != 0,
        })
        .collect();
    let mut window_ids: Vec<Vec<u64>> = (0..tags_length).map(|_| Vec::new()).collect();

    for client in clients {
        let effective_tags = client.tags & full_mask;
        let floats_everywhere = client.sticky || effective_tags == full_mask;
        // A sticky or multi-tag client has the same geometry in all its cells.
        let outline = if client.minimized || client.swallowed {
            None
        } else {
            normalize_rect(client.rect, wx, wy, ww, wh)
        };
        for (index, cell) in cells.iter_mut().enumerate() {
            let on_tag = client.sticky || (effective_tags >> index) & 1 != 0;
            if !on_tag {
                continue;
            }
            if !floats_everywhere {
                cell.occupied = true;
                // A swallowed parent contributes to urgency, but should
                // not inflate the number of windows the user can return to.
                if !client.swallowed {
                    cell.summary.count += 1;
                }
                // Like the status bar's urgent mask: the window's hidden or
                // swallowed state is irrelevant — a minimized window still
                // demands attention.
                cell.urgent |= client.urgent;
            }
            if let Some(outline) = outline {
                cell.windows.push(outline);
                window_ids[index].push(client.win);
            }
        }
    }
    (cells, window_ids)
}

/// The payload that upgrades the on-screen tag's cell to live window
/// content: the first active cell — a multi-tag view's primary tag, matching
/// the selection's pre-select — with each outline's window id paired back to
/// the normalized rect its wireframe carries, so a live thumbnail and its
/// wireframe can never disagree about placement. `None` when no tag is on
/// screen; every other cell keeps its wireframes, because a parked window's
/// texture only holds the stale image from before it left the screen.
pub fn live_cell(overview: &TagsOverviewState) -> Option<LiveTagsCell> {
    primary_previews(overview).next()
}

/// Each monitor contributes at most one live preview, even in a view of all tags.
pub fn live_cells(overview: &TagsOverviewState) -> Vec<LiveTagsCell> {
    primary_previews(overview).collect()
}

fn primary_previews(overview: &TagsOverviewState) -> impl Iterator<Item = LiveTagsCell> + '_ {
    let mut found_primary = false;
    overview
        .cells
        .iter()
        .enumerate()
        .filter_map(move |(index, cell)| {
            // Each output's cells start at tag 0, independent of how the grid wraps.
            if cell.tag_index == 0 {
                found_primary = false;
            }
            if !cell.active || found_primary {
                return None;
            }
            found_primary = true;
            let ids = overview.window_ids.get(index)?;
            Some(LiveTagsCell {
                cell: index,
                windows: ids
                    .iter()
                    .copied()
                    .zip(cell.windows.iter().copied())
                    .map(|(id, rect)| (WindowId::from_raw(id), rect))
                    .collect(),
            })
        })
}

/// Map a global window rectangle into a cell's `0.0..=1.0` frame, clipping
/// at the work-area edges. `None` when nothing of the window is inside.
fn normalize_rect(rect: [i32; 4], wx: i32, wy: i32, ww: i32, wh: i32) -> Option<[f32; 4]> {
    let [x, y, w, h] = rect;
    // Geometry can legitimately sit near either end of the signed coordinate
    // space, so the far edges are computed in i64 before the float divide.
    let ww = i64::from(ww.max(1)) as f32;
    let wh = i64::from(wh.max(1)) as f32;
    let left = (i64::from(x) - i64::from(wx)) as f32 / ww;
    let top = (i64::from(y) - i64::from(wy)) as f32 / wh;
    let right = (i64::from(x) + i64::from(w) - i64::from(wx)) as f32 / ww;
    let bottom = (i64::from(y) + i64::from(h) - i64::from(wy)) as f32 / wh;

    let left = left.clamp(0.0, 1.0);
    let top = top.clamp(0.0, 1.0);
    let right = right.clamp(0.0, 1.0);
    let bottom = bottom.clamp(0.0, 1.0);
    let (clipped_w, clipped_h) = (right - left, bottom - top);
    (clipped_w > 0.0 && clipped_h > 0.0).then_some([left, top, clipped_w, clipped_h])
}

impl Jwm {
    /// Open the grid on the selected monitor, or close it when it is already
    /// up — the key is a toggle, like every other shell panel key.
    pub(crate) fn toggle_tags_overview(
        &mut self,
        backend: &mut dyn Backend,
        _arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // The config flag gates entry only; an open overview must always
        // retain its exit path so it can release the input grabs.
        if !configured_feature_toggle_allowed(
            self.features.system_ui.is_tags_overview(),
            CONFIG.load().behavior().tags_overview_enabled,
        ) {
            return Ok(());
        }
        if self.toggle_off_system_ui(backend, SystemUiState::is_tags_overview) {
            return Ok(());
        }
        let sel_mon_key = self.state.sel_mon.ok_or("No selected monitor")?;
        if self.monitor_key_is_locked(sel_mon_key) {
            return Ok(());
        }
        // Buttons and motion: the grid follows the pointer, so its grab needs
        // the expose mask rather than the click-only default.
        self.prepare_system_ui(
            backend,
            "tags overview",
            SystemUiPointerGrab::ButtonsAndMotion,
        )?;
        self.features.system_ui =
            SystemUiState::TagsOverview(self.tags_overview_state(sel_mon_key));
        self.sync_system_ui(backend);
        Ok(())
    }

    /// Move the highlight one cell in the grid, clamping at the edges.
    pub(crate) fn move_tags_overview_selection(
        &mut self,
        backend: &mut dyn Backend,
        direction: ExposeNavDirection,
    ) {
        let Some(overview) = self.features.system_ui.tags_overview_mut() else {
            return;
        };
        if overview.move_selection(direction) {
            self.sync_system_ui(backend);
        }
    }

    /// Close an untouched peek, or commit the explicitly selected tag.
    pub(crate) fn confirm_tags_overview(
        &mut self,
        backend: &mut dyn Backend,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if !self.workspace_search_ready(backend) {
            return Ok(());
        }
        let Some(overview) = self.features.system_ui.tags_overview() else {
            return Ok(());
        };
        if overview.pending.is_some() {
            return Ok(());
        }
        if !overview.selection_explicit {
            self.close_system_ui(backend);
            return Ok(());
        }
        let target = overview
            .targets
            .get(overview.selected)
            .copied()
            .or_else(|| overview.monitor.map(|monitor| (monitor, overview.selected)));
        let Some((monitor, tag)) = target.filter(|(monitor, _)| {
            self.state.monitors.contains_key(*monitor) && !self.monitor_key_is_locked(*monitor)
        }) else {
            self.close_system_ui(backend);
            return Ok(());
        };
        let Some(mask) = commit_mask(tag, CONFIG.load().tags_length()) else {
            // A config reload shrank the tag list under the open panel: there
            // is no tag left to jump to, so the commit degrades to a cancel.
            self.close_system_ui(backend);
            return Ok(());
        };
        log::info!(
            "[tags_overview] jumping to tag {} on {:?}",
            tag + 1,
            monitor
        );
        self.switch_to_monitor(backend, monitor)?;
        self.view(backend, &WMArgEnum::UInt(mask))?;
        self.close_system_ui(backend);
        Ok(())
    }

    /// An X11 grab has to survive the key release which dismisses it.
    /// Native Wayland input already retains ownership of suppressed keys.
    pub(crate) fn escape_tags_overview(&mut self, backend: &mut dyn Backend, keycode: u8) {
        if self.cancel_tags_overview_drag(backend) || self.leave_workspace_search(backend) {
            return;
        }
        if backend.key_ops().modal_key_release_needs_grab() {
            if let Some(overview) = self.features.system_ui.tags_overview_mut() {
                overview.dismiss_on_release = Some(keycode);
            }
        } else {
            self.cancel_tags_overview(backend);
        }
    }

    /// Match the closing physical code even after a keymap refresh.
    pub(crate) fn release_tags_overview_escape(
        &mut self,
        backend: &mut dyn Backend,
        keycode: u8,
    ) -> bool {
        let Some(closing) = self
            .features
            .system_ui
            .tags_overview()
            .and_then(|overview| overview.dismiss_on_release)
        else {
            return false;
        };
        if closing != keycode {
            return false;
        }
        self.cancel_tags_overview(backend);
        true
    }

    /// Cancel only the current press. Its eventual physical release has no
    /// owner and cannot jump to a tag or move the window.
    pub(crate) fn cancel_tags_overview_drag(&mut self, backend: &mut dyn Backend) -> bool {
        let Some(overview) = self.features.system_ui.tags_overview_mut() else {
            return false;
        };
        if overview.pending.take().is_none() {
            return false;
        }
        overview.drag_target = None;
        self.sync_system_ui(backend);
        true
    }

    /// Cancel is a plain close: the overview never previews anything, so
    /// there is nothing to undo (unlike the layout picker's restore).
    pub(crate) fn cancel_tags_overview(&mut self, backend: &mut dyn Backend) {
        self.close_system_ui(backend);
    }

    /// Home / End jump the highlight to the first / last cell without
    /// committing — the twin of the switcher's edge jump. Empty grids are a
    /// no-op; an already-at-edge press stays put and still syncs nothing.
    pub(crate) fn jump_tags_overview_edge(&mut self, backend: &mut dyn Backend, to_end: bool) {
        let Some(overview) = self.features.system_ui.tags_overview_mut() else {
            return;
        };
        if overview.jump_selection_edge(to_end) {
            self.sync_system_ui(backend);
        }
    }

    /// Page Up / Page Down jump by one grid row without committing.
    pub(crate) fn page_tags_overview(&mut self, backend: &mut dyn Backend, direction: isize) {
        let Some(overview) = self.features.system_ui.tags_overview_mut() else {
            return;
        };
        if overview.page_selection(direction) {
            self.sync_system_ui(backend);
        }
    }

    /// A digit jumps straight to its tag and commits, which is exactly what
    /// the global `Mod1+N` bindings do — except those are unreachable while
    /// the panel holds the keyboard grab, so the digit is handled here.
    pub(crate) fn jump_tags_overview(
        &mut self,
        backend: &mut dyn Backend,
        index: usize,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(overview) = self.features.system_ui.tags_overview_mut() else {
            return Ok(());
        };
        if index >= overview.cells.len() || overview.pending.is_some() {
            return Ok(());
        }
        overview.selected = index;
        overview.selection_explicit = true;
        // A deliberate digit or cell click names its target directly.
        overview.search = None;
        self.confirm_tags_overview(backend)
    }

    pub(crate) fn digit_tags_overview(
        &mut self,
        backend: &mut dyn Backend,
        tag: usize,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if self
            .features
            .system_ui
            .tags_overview()
            .is_some_and(|overview| overview.pending.is_some())
        {
            return Ok(());
        }
        // An activation and this key can arrive before the next panel flush.
        // Follow the new monitor for a peek, preserving explicit choices.
        if self.tags_overview_follows_another_monitor() {
            if self.state.sel_mon.is_none() {
                return Ok(());
            }
            self.refresh_tags_overview();
        }
        let Some(overview) = self.features.system_ui.tags_overview() else {
            return Ok(());
        };
        let monitor = overview
            .targets
            .get(overview.selected)
            .map(|(monitor, _)| *monitor)
            .or(overview.monitor);
        let target = monitor
            .and_then(|monitor| {
                overview
                    .targets
                    .iter()
                    .position(|entry| *entry == (monitor, tag))
            })
            .or_else(|| overview.targets.is_empty().then_some(tag));
        if let Some(index) = target {
            self.jump_tags_overview(backend, index)?;
        }
        Ok(())
    }

    /// Highlight the cell under the pointer. Mouse and keyboard share the one
    /// `selected`, so a hover after an arrow walk continues from where the
    /// keys left off; a miss between cells leaves the selection alone. A
    /// press holding a window that crosses into another cell becomes a drag:
    /// the hover keeps highlighting the drop target, and the release drops
    /// the window on it.
    pub(crate) fn hover_tags_overview(&mut self, backend: &mut dyn Backend, x: f64, y: f64) {
        let hit = self.tags_overview_cell_at(x, y);
        let Some(overview) = self.features.system_ui.tags_overview_mut() else {
            return;
        };
        let mut changed = false;
        if let Some(pending) = &mut overview.pending {
            if pending.window.is_some()
                && hit.is_some_and(|index| index != pending.cell)
                && !pending.dragging
            {
                pending.dragging = true;
                changed = true;
            }
            let target = hit.filter(|index| {
                pending.dragging && pending.window.is_some() && *index != pending.cell
            });
            if overview.drag_target != target {
                overview.drag_target = target;
                changed = true;
            }
        }
        if let Some(index) = hit
            && overview.matches_search(index)
            && overview.select_cell(index)
        {
            changed = true;
        }
        if changed {
            self.sync_system_ui(backend);
        }
    }

    /// A press on the grid: on a cell it arms a [`PendingCellPress`] whose
    /// release decides between the click's view jump and a wireframe drag's
    /// window move; on the scrim it cancels outright; the panel's dead space
    /// swallows it — a press never reaches the desktop underneath.
    pub(crate) fn press_tags_overview(&mut self, backend: &mut dyn Backend, x: f64, y: f64) {
        match self.tags_overview_press_target(x, y) {
            Some((TagsOverviewPress::Cell(index), window)) => {
                if let Some(overview) = self.features.system_ui.tags_overview_mut() {
                    if overview.pending.is_some() {
                        return;
                    }
                    overview.transferred = None;
                    overview.dismiss_on_release = None;
                    overview.pending = Some(PendingCellPress {
                        cell: index,
                        window,
                        dragging: false,
                    });
                    overview.drag_target = None;
                    // A direct press starts a normal gesture on the full grid.
                    // Every workspace stays available as a drop target.
                    if overview.search.take().is_some() {
                        self.refresh_tags_overview();
                    }
                    self.sync_system_ui(backend);
                }
            }
            Some((TagsOverviewPress::Cancel, _)) => self.cancel_tags_overview(backend),
            Some((TagsOverviewPress::Keep, _)) | None => {}
        }
    }

    /// An undragged release on the press's cell is a click: view the tag
    /// and close. An active drag drops only on a different cell. Returning
    /// to the source or releasing outside the cells simply disarms and
    /// leaves the panel open. The event dispatcher calls this only for
    /// the left-button release that pairs with the armed press.
    pub(crate) fn release_tags_overview(
        &mut self,
        backend: &mut dyn Backend,
        x: f64,
        y: f64,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if self
            .features
            .system_ui
            .tags_overview()
            .is_none_or(|overview| overview.pending.is_none())
        {
            return Ok(());
        }
        // Revalidate outputs and client identities before consuming the press,
        // including changes queued before the next normal panel flush.
        self.refresh_tags_overview();
        let Some(pending) = self
            .features
            .system_ui
            .tags_overview_mut()
            .and_then(|overview| {
                overview.drag_target = None;
                overview.pending.take()
            })
        else {
            self.sync_system_ui(backend);
            return Ok(());
        };
        // The hit-test uses the current viewport. Never resolve a press
        // from the old viewport against it, even before the next flush.
        if self.tags_overview_follows_another_monitor() {
            self.sync_system_ui(backend);
            return Ok(());
        }
        let release_cell = self.tags_overview_cell_at(x, y);
        match plan_release(pending, release_cell) {
            TagsOverviewRelease::View(index) => self.jump_tags_overview(backend, index)?,
            TagsOverviewRelease::MoveToTag { window, target } => {
                self.move_overview_window(backend, pending.cell, window, target)?;
            }
            TagsOverviewRelease::Disarm => {}
        }
        if self.features.system_ui.is_tags_overview() {
            self.sync_system_ui(backend);
        }
        Ok(())
    }

    /// Shift+Enter is the keyboard equivalent of dragging the focused window.
    /// Keep the destination selected so Enter can follow it or Esc can stay.
    pub(crate) fn move_focused_overview_window(
        &mut self,
        backend: &mut dyn Backend,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(overview) = self.features.system_ui.tags_overview() else {
            return Ok(());
        };
        if !overview.selection_explicit
            || overview.pending.is_some()
            || !overview.has_keyboard_source()
            || self.tags_overview_follows_another_monitor()
        {
            return Ok(());
        }
        // A focus, tag or output change can precede the next panel flush.
        if overview.search.is_none() {
            self.refresh_tags_overview();
        } else if !self.workspace_search_ready(backend) {
            return Ok(());
        }
        let Some(overview) = self.features.system_ui.tags_overview() else {
            return Ok(());
        };
        let Some(source) = overview.keyboard_source else {
            return Ok(());
        };
        let window = self.state.clients[source.key].win.raw();
        let target = overview.selected;
        // Leave multi-tag membership alone on a cell the window already owns.
        if overview.window_ids[target].contains(&window) {
            return Ok(());
        }
        self.move_overview_window(backend, source.cell, window, target)
    }

    fn move_overview_window(
        &mut self,
        backend: &mut dyn Backend,
        source: usize,
        window: u64,
        target: usize,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(overview) = self.features.system_ui.tags_overview() else {
            return Ok(());
        };
        let Some(&(monitor, tag)) = overview.targets.get(target) else {
            return Ok(());
        };
        if let Some(client_key) = self.overview_drag_client(overview, source, window)
            && self.state.monitors.contains_key(monitor)
            && !self.monitor_key_is_locked(monitor)
            && let Some(mask) = commit_mask(tag, CONFIG.load().tags_length())
        {
            log::info!("[tags_overview] moving window {window} to tag {}", tag + 1);
            // Arrange rebuilds the cells without closing the panel.
            self.move_client_to_monitor_tag(backend, client_key, monitor, mask)?;
            if let Some(current) = self.features.system_ui.tags_overview_mut()
                && current.selected == target
                && current.targets.get(target) == Some(&(monitor, tag))
                && current.window_ids[target].contains(&window)
                && current.client_keys.get(&window) == Some(&client_key)
                && self
                    .state
                    .clients
                    .get(client_key)
                    .is_some_and(|client| client.mon == Some(monitor) && client.state.tags == mask)
            {
                current.transferred = Some(client_key);
                self.mark_system_ui_dirty();
            }
        }
        Ok(())
    }

    /// A state change can land between the last rebuild and release. Check
    /// both the client generation and its eligibility in the original cell.
    fn overview_drag_client(
        &self,
        overview: &TagsOverviewState,
        source: usize,
        window: u64,
    ) -> Option<ClientKey> {
        let key = *overview.client_keys.get(&window)?;
        let (monitor, tag) = *overview.targets.get(source)?;
        let client = self.state.clients.get(key)?;
        let mask = commit_mask(tag, CONFIG.load().tags_length())?;
        (client.win.raw() == window
            && client.mon == Some(monitor)
            && !self.monitor_key_is_locked(monitor)
            && self.is_application_focus_eligible(key)
            && !client.state.is_sticky
            && !client.state.is_hidden
            && !client.state.is_swallowed
            && client.state.tags & mask != 0)
            .then_some(key)
    }

    /// The cell a global pointer position sits on, if any. The hit-test reads
    /// the same geometry the compositors draw: `grid_geometry` over the
    /// viewport `sync_system_ui` pushes with the overlay and the state's own
    /// cell count and column count, with the highlighted cell lifted the way
    /// it is painted (`tags_grid::presented_cell`).
    fn tags_overview_cell_at(&self, x: f64, y: f64) -> Option<usize> {
        let overview = self.features.system_ui.tags_overview()?;
        let geometry = tags_grid::grid_geometry(
            self.system_ui_viewport().rect(),
            overview.cells.len(),
            overview.cols,
        );
        tags_grid::cell_at(&geometry, overview.highlight(), x as f32, y as f32)
    }

    /// Resolve the panel, cell and wireframe under a press against a single
    /// grid snapshot, including the lift applied to the selected cell.
    fn tags_overview_press_target(
        &self,
        x: f64,
        y: f64,
    ) -> Option<(TagsOverviewPress, Option<u64>)> {
        let overview = self.features.system_ui.tags_overview()?;
        let geometry = tags_grid::grid_geometry(
            self.system_ui_viewport().rect(),
            overview.cells.len(),
            overview.cols,
        );
        let (x, y) = (x as f32, y as f32);
        let hit = tags_grid::cell_at(&geometry, overview.highlight(), x, y);
        let window = hit.and_then(|index| {
            let cell = geometry.cells.get(index)?;
            let (_, frame) = tags_grid::presented_cell(cell, Some(index) == overview.highlight());
            let outlines = &overview.cells.get(index)?.windows;
            let outline = tags_grid::frame_window_at(frame, outlines, x, y)?;
            overview.drag_source(index, outline)
        });
        Some((
            plan_press(hit, tags_grid::panel_contains(&geometry, x, y)),
            window,
        ))
    }

    /// Whether the open grid describes a monitor other than the selected
    /// one. `sel_mon` can move underneath the panel without an arrange —
    /// IPC `focus_monitor`, an activation of a window on the other screen —
    /// and then the drawn card, the cells and the hit-test (which reads the
    /// live viewport) would disagree; `flush_system_ui` re-syncs on it.
    pub(crate) fn tags_overview_follows_another_monitor(&self) -> bool {
        self.features
            .system_ui
            .tags_overview()
            .is_some_and(|overview| overview.monitor != self.state.sel_mon)
    }

    /// Keep an explicit choice by monitor and tag across unrelated window
    /// updates. An untouched peek follows the current view. If its target
    /// vanished, reset to a peek so Return cannot switch to a replacement.
    pub(crate) fn refresh_tags_overview(&mut self) {
        let Some(overview) = self.features.system_ui.tags_overview() else {
            return;
        };
        let Some(sel_mon_key) = self.state.sel_mon else {
            return;
        };
        let mut rebuilt = self.tags_overview_state(sel_mon_key);
        if overview.selection_explicit
            && let Some(target) = overview.targets.get(overview.selected)
            && let Some(index) = rebuilt.targets.iter().position(|entry| entry == target)
        {
            rebuilt.selected = index;
            rebuilt.selection_explicit = true;
        }
        if let Some(search) = &overview.search {
            self.refresh_workspace_search(&mut rebuilt, search);
        }
        let same_layout = overview.monitor == rebuilt.monitor
            && overview.cols == rebuilt.cols
            && overview.targets == rebuilt.targets
            && overview.output_geometry == rebuilt.output_geometry;
        // Once cancelled, only reopening the overview can arm another move.
        if !same_layout || rebuilt.keyboard_source != overview.keyboard_source {
            rebuilt.keyboard_source = None;
        }
        rebuilt.pending = overview.pending.filter(|pending| {
            same_layout
                && pending.cell < rebuilt.cells.len()
                && pending.window.is_none_or(|window| {
                    self.overview_drag_client(overview, pending.cell, window)
                        .is_some()
                        && rebuilt.window_ids[pending.cell].contains(&window)
                })
        });
        rebuilt.transferred = overview.transferred.filter(|&key| {
            same_layout
                && rebuilt.selected == overview.selected
                && self.state.clients.get(key).is_some_and(|client| {
                    self.overview_drag_client(&rebuilt, rebuilt.selected, client.win.raw())
                        == Some(key)
                })
        });
        if same_layout && rebuilt.selected == overview.selected {
            rebuilt.windows = overview.windows.clone();
        }
        rebuilt.dismiss_on_release = overview.dismiss_on_release;
        rebuilt.drag_target = overview.drag_target.filter(|target| {
            rebuilt
                .pending
                .is_some_and(|press| press.dragging && press.cell != *target)
                && *target < rebuilt.cells.len()
        });
        self.features.system_ui = SystemUiState::TagsOverview(rebuilt);
        self.mark_system_ui_dirty();
    }

    /// Snapshot all unlocked outputs and open on the selected monitor.
    pub(super) fn tags_overview_state(&self, mon_key: MonitorKey) -> TagsOverviewState {
        let config = CONFIG.load();
        let tags_length = config.tags_length();
        let mut desktop = TagsOverviewState {
            monitor: Some(mon_key),
            ..TagsOverviewState::empty()
        };
        for &monitor in &self.state.monitor_order {
            if self.monitor_key_is_locked(monitor) {
                continue;
            }
            let Some(output) = self.state.monitors.get(monitor) else {
                continue;
            };
            let g = &output.geometry;
            let mut local = TagsOverviewState::new(
                &self.tags_overview_frames(monitor, &mut desktop.client_keys),
                output.get_active_tags(),
                [g.w_x, g.w_y, g.w_w, g.w_h],
                tags_length,
            );
            for (cell, ids) in local.cells.iter_mut().zip(&local.window_ids) {
                if cell.summary.count == 0 {
                    continue;
                }
                // Use the same stacking order as pointer picking. A sticky
                // panel over the workspace must not name every destination.
                if let Some(client) = ids.iter().rev().find_map(|id| {
                    let client = self.state.clients.get(*desktop.client_keys.get(id)?)?;
                    (!client.state.is_sticky
                        && client.state.tags & config.tagmask() != config.tagmask())
                    .then_some(client)
                }) {
                    let name =
                        super::switcher::card_application_label(&client.class, &client.instance);
                    cell.summary.application = (!name.is_empty()).then(|| name.into());
                }
            }
            let offset = desktop.cells.len();
            desktop.output_geometry.push((
                monitor,
                [g.m_x, g.m_y, g.m_w, g.m_h, g.w_x, g.w_y, g.w_w, g.w_h],
            ));
            desktop
                .cells
                .extend(local.cells.into_iter().map(|mut cell| {
                    if self.state.monitor_order.len() > 1 {
                        cell.output_number = Some(output.num);
                    }
                    cell
                }));
            desktop.window_ids.extend(local.window_ids);
            desktop.sticky_windows.extend(local.sticky_windows);
            desktop
                .targets
                .extend((0..tags_length).map(|tag| (monitor, tag)));
            if monitor == mon_key || offset == 0 {
                desktop.cols = local.cols;
                desktop.selected = offset + local.selected;
            }
        }
        if self.state.monitor_order.len() > 1 {
            // One output per row makes the grouping and screen/tag labels explicit.
            desktop.cols = tags_length.max(1) as u32;
        }
        desktop.keyboard_source = self.overview_keyboard_source(&desktop);
        desktop
    }

    fn overview_keyboard_source(&self, overview: &TagsOverviewState) -> Option<KeyboardSource> {
        let key = self.get_selected_client_key()?;
        let client = self.state.clients.get(key)?;
        if client.mon != overview.monitor {
            return None;
        }
        let window = client.win.raw();
        // On a multi-tag desktop the focus can belong to any active cell.
        let cell = overview
            .cells
            .iter()
            .zip(&overview.window_ids)
            .position(|(cell, ids)| cell.active && ids.contains(&window))?;
        (self.overview_drag_client(overview, cell, window) == Some(key)).then_some(KeyboardSource {
            key,
            cell,
            tags: client.state.tags,
        })
    }

    /// Snapshot each unlocked monitor's clients back to front. Record drag
    /// identities here to avoid a second pass over all desktop clients.
    fn tags_overview_frames(
        &self,
        mon_key: MonitorKey,
        client_keys: &mut HashMap<u64, ClientKey>,
    ) -> Vec<TagClientFrame> {
        let Some(stack) = self.state.monitor_stack.get(mon_key) else {
            return Vec::new();
        };
        // monitor_stack is top-to-bottom; the grid draws back to front.
        stack
            .iter()
            .rev()
            .filter_map(|&client_key| {
                let client = self.state.clients.get(client_key)?;
                // A desktop icon layer can cover every cell on the display.
                if client.mon != Some(mon_key) || client.state.is_dock || client.state.is_desktop {
                    return None;
                }
                client_keys.insert(client.win.raw(), client_key);
                let geometry = &client.geometry;
                // Windows on other tags are parked off-screen; the visible
                // rectangle lives in the restore slot.
                let visible = geometry
                    .hidden_restore_rect
                    .unwrap_or(Rect::new(geometry.x, geometry.y, geometry.w, geometry.h));
                Some(TagClientFrame {
                    win: client.win.raw(),
                    tags: client.state.tags,
                    sticky: client.state.is_sticky,
                    minimized: client.state.is_hidden,
                    swallowed: client.state.is_swallowed,
                    urgent: client.state.is_urgent,
                    rect: [visible.x, visible.y, visible.w, visible.h],
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwm::features::monitor_lock::test_support::{LockSpyBackend, jwm_on_two_monitors};

    fn attach_window(jwm: &mut Jwm, monitor: MonitorKey, window: u64) -> ClientKey {
        let mut client = crate::core::models::WMClient::new(WindowId::from_raw(window));
        client.mon = Some(monitor);
        client.state.tags = 1;
        client.geometry.x = jwm.state.monitors[monitor].geometry.w_x + 100;
        client.geometry.y = jwm.state.monitors[monitor].geometry.w_y + 100;
        client.geometry.w = 300;
        client.geometry.h = 200;
        let key = jwm.insert_client(client);
        jwm.attach_to_monitor(key, monitor);
        key
    }

    #[test]
    fn overview_drag_feedback_clears_when_pointer_leaves_and_resolves_live_outline_order() {
        let mut state = TagsOverviewState::new(
            &[
                win_frame(7, 1, [0, 0, 400, 300]),
                win_frame(8, 1, [500, 0, 400, 300]),
            ],
            1,
            WORK,
            9,
        );
        state.pending = Some(PendingCellPress {
            cell: 0,
            window: Some(7),
            dragging: false,
        });
        assert_eq!(
            state.drag_feedback(),
            Some(TagsGridDrag {
                source: 0,
                outline: 0,
                target: None
            })
        );
        state.pending.as_mut().unwrap().dragging = true;
        state.drag_target = Some(2);
        assert_eq!(state.drag_feedback().unwrap().target, Some(2));
        state.window_ids[0].swap(0, 1);
        state.cells[0].windows.swap(0, 1);
        assert_eq!(state.drag_feedback().unwrap().outline, 1);
        state.drag_target = Some(0);
        assert_eq!(state.drag_feedback().unwrap().target, None);
        state.drag_target = None;
        assert_eq!(state.drag_feedback().unwrap().target, None);
        state.sticky_windows.push(7);
        assert_eq!(state.drag_feedback(), None);
        state.sticky_windows.clear();
        state.window_ids[0].retain(|win| *win != 7);
        assert_eq!(state.drag_feedback(), None);
    }

    #[test]
    fn dragging_into_the_already_selected_cell_updates_feedback_and_leaving_retires_it() {
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let monitor = jwm.state.monitor_order[0];
        jwm.state.sel_mon = Some(monitor);
        attach_window(&mut jwm, monitor, 42);
        let mut overview = jwm.tags_overview_state(monitor);
        overview.selected = 1;
        overview.pending = Some(PendingCellPress {
            cell: 0,
            window: Some(42),
            dragging: false,
        });
        let grid = tags_grid::grid_geometry(
            jwm.system_ui_viewport().rect(),
            overview.cells.len(),
            overview.cols,
        );
        let [x, y] = crate::backend::compositor_common::layout_strip::center(grid.cells[1].cell);
        jwm.features.system_ui = SystemUiState::TagsOverview(overview);
        jwm.hover_tags_overview(&mut backend, f64::from(x), f64::from(y));
        let current = jwm.features.system_ui.tags_overview().unwrap();
        assert!(current.pending.unwrap().dragging);
        assert_eq!(current.drag_feedback().unwrap().target, Some(1));
        jwm.hover_tags_overview(&mut backend, -1., -1.);
        assert_eq!(
            jwm.features
                .system_ui
                .tags_overview()
                .unwrap()
                .drag_feedback()
                .unwrap()
                .target,
            None
        );
    }

    #[test]
    fn cancelling_a_held_overview_press_ignores_its_release_and_keeps_the_views() {
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let monitor = jwm.state.monitor_order[0];
        jwm.state.sel_mon = Some(monitor);
        let key = attach_window(&mut jwm, monitor, 42);
        let mut overview = jwm.tags_overview_state(monitor);
        overview.selected = 1;
        overview.selection_explicit = true;
        overview.pending = Some(PendingCellPress {
            cell: 0,
            window: Some(42),
            dragging: true,
        });
        overview.drag_target = Some(1);
        jwm.features.system_ui = SystemUiState::TagsOverview(overview);
        let views = jwm
            .state
            .monitor_order
            .iter()
            .map(|m| jwm.state.monitors[*m].get_active_tags())
            .collect::<Vec<_>>();
        jwm.confirm_tags_overview(&mut backend).unwrap();
        jwm.digit_tags_overview(&mut backend, 2).unwrap();
        jwm.move_tags_overview_selection(&mut backend, ExposeNavDirection::Right);
        assert_eq!(jwm.features.system_ui.tags_overview().unwrap().selected, 1);
        assert!(jwm.cancel_tags_overview_drag(&mut backend));
        assert!(!jwm.cancel_tags_overview_drag(&mut backend));
        jwm.release_tags_overview(&mut backend, 400., 200.).unwrap();
        assert!(jwm.features.system_ui.is_tags_overview());
        assert_eq!(jwm.state.clients[key].state.tags, 1);
        assert!(
            jwm.features
                .system_ui
                .tags_overview()
                .unwrap()
                .drag_feedback()
                .is_none()
        );
        assert_eq!(
            jwm.state
                .monitor_order
                .iter()
                .map(|m| jwm.state.monitors[*m].get_active_tags())
                .collect::<Vec<_>>(),
            views
        );
    }

    #[test]
    fn held_digit_does_not_jump_after_a_focus_change_before_the_next_flush() {
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(left);
        attach_window(&mut jwm, left, 42);
        let mut overview = jwm.tags_overview_state(left);
        overview.pending = Some(PendingCellPress {
            cell: 0,
            window: Some(42),
            dragging: true,
        });
        jwm.features.system_ui = SystemUiState::TagsOverview(overview);
        jwm.state.sel_mon = Some(right);
        jwm.digit_tags_overview(&mut backend, 1).unwrap();
        assert!(jwm.features.system_ui.is_tags_overview());
        assert_eq!(jwm.state.monitors[left].get_active_tags(), 1);
        assert_eq!(jwm.state.monitors[right].get_active_tags(), 1);
    }

    #[test]
    fn output_resize_before_release_revokes_the_drag_without_a_normal_refresh() {
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let monitor = jwm.state.monitor_order[0];
        jwm.state.sel_mon = Some(monitor);
        let key = attach_window(&mut jwm, monitor, 42);
        let mut overview = jwm.tags_overview_state(monitor);
        overview.selected = 1;
        overview.selection_explicit = true;
        overview.pending = Some(PendingCellPress {
            cell: 0,
            window: Some(42),
            dragging: true,
        });
        let grid = tags_grid::grid_geometry(
            jwm.system_ui_viewport().rect(),
            overview.cells.len(),
            overview.cols,
        );
        let [x, y] = crate::backend::compositor_common::layout_strip::center(grid.cells[1].cell);
        jwm.features.system_ui = SystemUiState::TagsOverview(overview);
        jwm.state.monitors[monitor].geometry.w_w -= 16;
        jwm.release_tags_overview(&mut backend, f64::from(x), f64::from(y))
            .unwrap();
        assert!(jwm.features.system_ui.is_tags_overview());
        assert!(
            jwm.features
                .system_ui
                .tags_overview()
                .unwrap()
                .pending
                .is_none()
        );
        assert_eq!(jwm.state.clients[key].state.tags, 1);
    }

    fn launcher_window_ids(
        windows: &[crate::jwm::features::launcher::WindowEntry],
        query: &str,
    ) -> Vec<u64> {
        use crate::jwm::features::launcher::{LauncherRow, parse_query, rank_rows};
        let mut ids: Vec<_> = rank_rows(&parse_query(query), &[], windows)
            .into_iter()
            .map(|row| match row {
                LauncherRow::Window(index) => windows[index].id,
                _ => panic!("unexpected non-window result"),
            })
            .collect();
        ids.sort_unstable();
        ids
    }

    #[test]
    fn focused_window_search_follows_input_focus_across_monitors() {
        use crate::backend::common_define::Mods;

        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        let first = attach_window(&mut jwm, left, 41);
        let peer = attach_window(&mut jwm, left, 42);
        let second = attach_window(&mut jwm, right, 43);
        jwm.state.sel_mon = Some(left);
        jwm.state.monitors[left].sel = Some(first);
        jwm.state.monitors[right].sel = Some(second);
        jwm.state.clients[peer].state.is_urgent = true;
        let results =
            |jwm: &Jwm, query: &str| launcher_window_ids(&jwm.launcher_window_snapshot(), query);
        assert_eq!(results(&jwm, "/IS:FOCUSED"), [41]);
        assert_eq!(results(&jwm, "窗口：状态：聚焦、紧急"), [41, 42]);
        assert_eq!(results(&jwm, "/-is:focused tag:current"), [42, 43]);
        assert_eq!(results(&jwm, "/-is:focussed,urgent"), [43]);
        assert!(results(&jwm, "/is:focused screen:other").is_empty());

        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        for ch in "is:focused".chars() {
            assert!(jwm.edit_workspace_search(&mut backend, ch as u32, Mods::empty()));
        }
        let selected = |jwm: &Jwm| {
            let grid = jwm.features.system_ui.tags_overview().unwrap();
            assert_eq!(grid.workspace_heading(), "1 workspace");
            grid.targets[grid.selected].0
        };
        assert_eq!(selected(&jwm), left);
        jwm.state.sel_mon = Some(right);
        jwm.refresh_tags_overview();
        assert_eq!(selected(&jwm), right);
        assert_eq!(results(&jwm, "窗口：状态：焦点"), [43]);
        jwm.state.monitors[right].sel = None;
        jwm.refresh_tags_overview();
        assert!(
            !jwm.features
                .system_ui
                .tags_overview()
                .unwrap()
                .has_workspace_match()
        );
        assert!(results(&jwm, "/is:focused").is_empty());
        assert_eq!(results(&jwm, "/-is:focused"), [41, 42, 43]);
    }

    #[test]
    fn same_app_search_keeps_the_focused_identity_across_screens_and_late_class_changes() {
        use crate::jwm::features::SystemUiState;
        use crate::jwm::features::window_query::LiveFilter;

        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(left);
        let origin = attach_window(&mut jwm, left, 41);
        let peer = attach_window(&mut jwm, right, 42);
        let browser = attach_window(&mut jwm, left, 43);
        let fallback = attach_window(&mut jwm, right, 44);
        for (key, class, instance) in [
            (origin, " Editor ", "writer"),
            (peer, "EDITOR", "other"),
            (browser, "Browser", "writer"),
            (fallback, "Unknown", "WRITER"),
        ] {
            let client = &mut jwm.state.clients[key];
            client.name = "Same title".into();
            client.class = class.into();
            client.instance = instance.into();
        }
        jwm.state.clients[peer].state.is_hidden = true;
        jwm.state.monitors[left].sel = Some(origin);
        jwm.state.monitors[right].sel = Some(fallback);
        let check = |jwm: &Jwm, query: &str, expected: &[u64]| {
            let live = LiveFilter::parse(query);
            let ids: Vec<_> = [origin, peer, browser, fallback]
                .into_iter()
                .filter(|&key| live.matches_client(jwm, key, &jwm.state.clients[key]))
                .map(|key| jwm.state.clients[key].win.raw())
                .collect();
            assert_eq!(ids, expected, "{query}");
            assert_eq!(
                launcher_window_ids(&jwm.launcher_window_snapshot(), &format!("/{query}")),
                expected,
                "{query}"
            );
        };
        check(&jwm, "is:sameapp", &[41, 42]);
        check(&jwm, "状态：同应用 －状态：聚焦", &[42]);
        check(&jwm, "screen:other is:sameapp is:minimized", &[42]);
        check(&jwm, "-is:sameapp", &[43, 44]);
        check(&jwm, "-is:sameap", &[]);
        jwm.features.system_ui =
            SystemUiState::open_launcher(Default::default(), jwm.launcher_window_snapshot(), false);
        for ch in "/is:sameapp -is:focused".chars() {
            jwm.features.system_ui.push_char(ch);
        }
        assert_eq!(jwm.features.system_ui.selected_window(), Some(42));

        // A late class for the origin changes its peers in the same event.
        jwm.state.clients[origin].class = "browser".into();
        assert!(jwm.refresh_launcher_window_location(origin));
        assert_eq!(jwm.features.system_ui.selected_window(), None);
        jwm.features.system_ui.move_selection(1);
        assert_eq!(jwm.features.system_ui.selected_window(), Some(43));
        jwm.state.clients[origin].class.clear();
        check(&jwm, "is:sameapp", &[41, 44]);
        jwm.state.clients[origin].instance.clear();
        check(&jwm, "is:sameapp", &[41]);
        check(&jwm, "is:sameapp -is:focused", &[]);
        jwm.state.sel_mon = Some(right);
        check(&jwm, "is:sameapp,focused", &[44]);
        jwm.state.monitors[right].sel = None;
        check(&jwm, "is:sameapp", &[]);
        check(&jwm, "-is:sameapp", &[41, 42, 43, 44]);
    }

    #[test]
    fn membership_search_tracks_retagging_without_counting_sticky_or_unconfigured_tags() {
        use crate::backend::common_define::Mods;

        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(left);
        let shared = attach_window(&mut jwm, left, 41);
        let single = attach_window(&mut jwm, right, 42);
        let sticky = attach_window(&mut jwm, left, 43);
        jwm.state.clients[shared].state.tags = 1 | 4;
        jwm.state.clients[shared].state.is_hidden = true;
        // The high bit is outside even the maximum of 31 workspaces.
        jwm.state.clients[single].state.tags = 1 | (1 << 31);
        jwm.state.clients[sticky].state.is_sticky = true;
        let original = jwm.launcher_window_snapshot();
        assert_eq!(
            launcher_window_ids(&original, "/tag:3 is:multitag is:minimized"),
            [41]
        );
        assert_eq!(launcher_window_ids(&original, "窗口：状态：单工作区"), [42]);
        assert_eq!(launcher_window_ids(&original, "/-is:multitag,single"), [43]);

        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        for ch in "is:multitag tag:1".chars() {
            assert!(jwm.edit_workspace_search(&mut backend, ch as u32, Mods::empty()));
        }
        let target = |jwm: &Jwm| {
            let grid = jwm.features.system_ui.tags_overview().unwrap();
            assert_eq!(grid.workspace_heading(), "1 workspace");
            grid.targets[grid.selected]
        };
        assert_eq!(target(&jwm), (left, 0));
        jwm.state.clients[shared].state.tags = 1;
        jwm.state.clients[single].state.tags |= 2;
        jwm.refresh_tags_overview();
        assert_eq!(target(&jwm), (right, 0));
        assert_eq!(launcher_window_ids(&original, "/is:multitag"), [41]);
        let fresh = jwm.launcher_window_snapshot();
        assert_eq!(launcher_window_ids(&fresh, "窗口：状态：多工作区"), [42]);
        assert_eq!(launcher_window_ids(&fresh, "/is:single"), [41]);
    }

    #[test]
    fn exact_tag_sets_differ_from_alternatives_and_intersection_after_retagging() {
        use crate::backend::common_define::Mods;

        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(left);
        let exact = attach_window(&mut jwm, left, 41);
        let extra = attach_window(&mut jwm, right, 42);
        let sticky = attach_window(&mut jwm, left, 43);
        let single = attach_window(&mut jwm, right, 44);
        jwm.state.clients[exact].state.tags = 1 | 4 | (1 << 31);
        jwm.state.clients[exact].state.is_hidden = true;
        jwm.state.clients[extra].state.tags = 1 | 2 | 4;
        jwm.state.clients[sticky].state.is_sticky = true;
        jwm.state.clients[single].state.tags = 4;
        let original = jwm.launcher_window_snapshot();
        for (query, expected) in [
            ("/tag:1,3", &[41, 42, 43, 44][..]),
            ("/tag:1 tag:3", &[41, 42, 43]),
            ("/tag:=1,3", &[41]),
            ("/tagcount:2", &[41]),
            ("窗口：工作区数：２－３", &[41, 42]),
            ("/tagcount:>=3", &[42]),
            ("/-tagcount:2", &[42, 43, 44]),
            ("/-tagcount:2-", &[]),
            ("窗口：工作区：＝３、１ 状态：最小化", &[41]),
            ("/tag:=1-3", &[42]),
            ("/-tag:=1,3", &[42, 43, 44]),
            ("/-tag:=1,", &[]),
        ] {
            assert_eq!(launcher_window_ids(&original, query), expected, "{query}");
        }
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        for ch in "tag:=1,3".chars() {
            assert!(jwm.edit_workspace_search(&mut backend, ch as u32, Mods::empty()));
        }
        let check_grid = |jwm: &Jwm, monitor| {
            let grid = jwm.features.system_ui.tags_overview().unwrap();
            assert_eq!(grid.workspace_heading(), "2 workspaces");
            for (index, &(owner, tag)) in grid.targets.iter().enumerate() {
                assert_eq!(
                    grid.matches_search(index),
                    owner == monitor && matches!(tag, 0 | 2)
                );
            }
        };
        check_grid(&jwm, left);
        jwm.state.clients[exact].state.tags |= 2;
        jwm.state.clients[extra].state.tags &= !2;
        jwm.refresh_tags_overview();
        check_grid(&jwm, right);
        // A count of two projects the matching window onto 1 and 3.
        // It never restricts the grid to workspace number 2.
        assert!(jwm.edit_workspace_search(&mut backend, u32::from(b'u'), Mods::CONTROL));
        for ch in "tagcount:2".chars() {
            assert!(jwm.edit_workspace_search(&mut backend, ch as u32, Mods::empty()));
        }
        check_grid(&jwm, right);
        assert_eq!(launcher_window_ids(&original, "/tagcount:2"), [41]);
        assert_eq!(
            launcher_window_ids(&jwm.launcher_window_snapshot(), "/tagcount:2"),
            [42]
        );
        assert_eq!(launcher_window_ids(&original, "/tag:=1,3"), [41]);
        assert_eq!(
            launcher_window_ids(&jwm.launcher_window_snapshot(), "/tag:=1,3"),
            [42]
        );
    }

    #[test]
    fn toggling_an_inactive_tag_refreshes_the_open_launcher_without_rearming_enter() {
        use crate::jwm::features::SystemUiState;

        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        jwm.state.sel_mon = Some(left);
        let client = attach_window(&mut jwm, left, 41);
        jwm.state.clients[client].name = "Shared notes".into();
        jwm.state.clients[client].state.tags = 1 | 2;
        jwm.focus(&mut backend, Some(client)).unwrap();
        jwm.features.system_ui =
            SystemUiState::open_launcher(Default::default(), jwm.launcher_window_snapshot(), false);
        for ch in "/is:multitag".chars() {
            jwm.features.system_ui.push_char(ch);
        }
        assert_eq!(jwm.features.system_ui.selected_window(), Some(41));

        // The window remains visible and focused when only tag 2 changes.
        jwm.toggletag(&mut backend, &WMArgEnum::UInt(2)).unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(client));
        assert!(jwm.features.system_ui.overlay_parts().items[0].contains("No matching windows"));
        assert_eq!(jwm.features.system_ui.selected_window(), None);
        jwm.toggletag(&mut backend, &WMArgEnum::UInt(2)).unwrap();
        let restored = jwm.features.system_ui.overlay_parts();
        assert_eq!(restored.items.len(), 1);
        assert!(restored.items[0].contains("Shared notes"));
        assert_eq!(restored.selected, None);
        jwm.features.system_ui.move_selection(1);
        assert_eq!(jwm.features.system_ui.selected_window(), Some(41));
    }

    #[test]
    fn toggling_the_active_tag_refreshes_both_sides_of_a_focus_transfer() {
        use crate::jwm::features::SystemUiState;

        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        jwm.state.sel_mon = Some(left);
        let next = attach_window(&mut jwm, left, 42);
        jwm.state.clients[next].name = "Remaining notes".into();
        let initial = attach_window(&mut jwm, left, 41);
        jwm.state.clients[initial].name = "Shared notes".into();
        jwm.state.clients[initial].state.tags = 1 | 2;
        jwm.focus(&mut backend, Some(initial)).unwrap();
        jwm.features.system_ui =
            SystemUiState::open_launcher(Default::default(), jwm.launcher_window_snapshot(), false);
        for ch in "/is:focused".chars() {
            jwm.features.system_ui.push_char(ch);
        }
        assert_eq!(jwm.features.system_ui.selected_window(), Some(41));
        jwm.toggletag(&mut backend, &WMArgEnum::UInt(1)).unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(next));
        let rows = jwm.features.system_ui.overlay_parts();
        assert_eq!(rows.items.len(), 1);
        assert!(rows.items[0].contains("Remaining notes"));
        assert_eq!(rows.selected, None);
        jwm.features.system_ui.move_selection(1);
        assert_eq!(jwm.features.system_ui.selected_window(), Some(42));
    }

    #[test]
    fn focused_tags_share_only_configured_workspaces_on_the_same_output() {
        use crate::backend::common_define::Mods;
        use crate::jwm::features::window_query::LiveFilter;

        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        let origin = attach_window(&mut jwm, left, 41);
        let peer = attach_window(&mut jwm, left, 42);
        let remote = attach_window(&mut jwm, right, 43);
        let sticky = attach_window(&mut jwm, left, 44);
        let other = attach_window(&mut jwm, left, 45);
        jwm.state.clients[origin].state.tags = 1 | 2 | (1 << 31);
        jwm.state.clients[peer].state.tags = 2 | 4;
        jwm.state.clients[peer].state.is_hidden = true;
        jwm.state.clients[remote].state.tags = 2;
        jwm.state.clients[sticky].state.is_sticky = true;
        jwm.state.clients[other].state.tags = 4 | (1 << 31);
        jwm.state.sel_mon = Some(left);
        jwm.state.monitors[left].sel = Some(origin);
        jwm.state.monitors[right].sel = Some(remote);
        jwm.state.monitors[right].tag_set = [2; 2];

        let check = |jwm: &Jwm, query: &str, expected: &[u64]| {
            let live = LiveFilter::parse(query);
            let ids: Vec<_> = [origin, peer, remote, sticky, other]
                .into_iter()
                .filter(|&key| live.matches_client(jwm, key, &jwm.state.clients[key]))
                .map(|key| jwm.state.clients[key].win.raw())
                .collect();
            assert_eq!(ids, expected, "{query}");
            assert_eq!(
                launcher_window_ids(&jwm.launcher_window_snapshot(), &format!("/{query}")),
                expected,
                "{query}"
            );
        };
        check(&jwm, "tag:focused", &[41, 42, 44]);
        check(&jwm, "工作区：聚焦 －状态：聚焦", &[42, 44]);
        check(&jwm, "tag:focussed tag:other is:minimized", &[42]);
        check(&jwm, "标签：焦点、３", &[41, 42, 44, 45]);
        check(&jwm, "-tag:focused", &[43, 45]);
        check(&jwm, "tag:focused,2-3", &[41, 42, 43, 44, 45]);
        check(&jwm, "tag:current", &[41, 43, 44]);
        check(&jwm, "-tag:focused,", &[]);
        jwm.state.monitors[left].sel = Some(sticky);
        check(&jwm, "tag:focused", &[41, 42, 44, 45]);
        jwm.state.monitors[left].sel = None;
        check(&jwm, "tag:focused", &[]);
        check(&jwm, "-tag:focused", &[41, 42, 43, 44, 45]);
        jwm.state.monitors[left].sel = Some(origin);

        // Of the peer's two workspaces only tag 2 is shared. The grid's
        // normal eligibility rules omit sticky copies and the hidden
        // window still contributes a searchable workspace.
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        for ch in "tag:focused -is:focused".chars() {
            assert!(jwm.edit_workspace_search(&mut backend, ch as u32, Mods::empty()));
        }
        let grid = jwm.features.system_ui.tags_overview().unwrap();
        assert_eq!(grid.workspace_heading(), "1 workspace");
        assert_eq!(grid.targets[grid.selected], (left, 1));
        jwm.state.clients[origin].state.tags = 1;
        jwm.refresh_tags_overview();
        assert!(
            !jwm.features
                .system_ui
                .tags_overview()
                .unwrap()
                .has_workspace_match()
        );
    }

    #[test]
    fn focused_membership_changes_refresh_peers_without_transferring_selection() {
        use crate::jwm::features::SystemUiState;

        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        jwm.state.sel_mon = Some(left);
        let peer = attach_window(&mut jwm, left, 42);
        jwm.state.clients[peer].state.tags = 2;
        jwm.state.clients[peer].name = "Peer".into();
        let origin = attach_window(&mut jwm, left, 41);
        jwm.state.clients[origin].state.tags = 1 | 2;
        jwm.focus(&mut backend, Some(origin)).unwrap();
        jwm.features.system_ui =
            SystemUiState::open_launcher(Default::default(), jwm.launcher_window_snapshot(), false);
        for ch in "/tag:focused -is:focused".chars() {
            jwm.features.system_ui.push_char(ch);
        }
        assert_eq!(jwm.features.system_ui.selected_window(), Some(42));

        jwm.toggletag(&mut backend, &WMArgEnum::UInt(2)).unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(origin));
        assert!(jwm.features.system_ui.overlay_parts().items[0].contains("No matching windows"));
        jwm.toggletag(&mut backend, &WMArgEnum::UInt(2)).unwrap();
        let restored = jwm.features.system_ui.overlay_parts();
        assert_eq!(restored.items.len(), 1);
        assert!(restored.items[0].contains("Peer"));
        assert_eq!(restored.selected, None);
        jwm.features.system_ui.move_selection(1);
        assert_eq!(jwm.features.system_ui.selected_window(), Some(42));
    }

    #[test]
    fn relative_tags_use_the_owning_view_even_for_minimized_windows() {
        use crate::backend::common_define::Mods;

        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(left);
        jwm.state.monitors[right].tag_set = [2; 2];
        for (monitor, id) in [(left, 41), (right, 42), (left, 43)] {
            let key = attach_window(&mut jwm, monitor, id);
            let state = &mut jwm.state.clients[key].state;
            state.tags = 2 | 4;
            state.is_hidden = true;
            state.is_sticky = id == 43;
        }
        let snapshot = jwm.launcher_window_snapshot();
        assert_eq!(launcher_window_ids(&snapshot, "/tag:other"), [41]);
        assert_eq!(
            launcher_window_ids(&snapshot, "/tag:current is:minimized"),
            [42, 43]
        );
        assert_eq!(
            launcher_window_ids(&snapshot, "窗口：工作区：当前 屏幕：其他"),
            [42]
        );
        assert_eq!(
            launcher_window_ids(&snapshot, "/-tag:other is:sticky"),
            [43]
        );
        assert!(launcher_window_ids(&snapshot, "/tag:current is:visible").is_empty());

        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        for ch in "tag:current".chars() {
            assert!(jwm.edit_workspace_search(&mut backend, ch as u32, Mods::empty()));
        }
        let grid = jwm.features.system_ui.tags_overview().unwrap();
        assert_eq!(grid.workspace_heading(), "1 workspace");
        assert_eq!(grid.targets[grid.selected], (right, 1));

        // Neither minimized window becomes visible when the views change.
        // A fresh snapshot must still pick up the new membership.
        jwm.state.monitors[right].tag_set = [1; 2];
        assert_eq!(launcher_window_ids(&snapshot, "/tag:current"), [42, 43]);
        assert_eq!(
            launcher_window_ids(&jwm.launcher_window_snapshot(), "/tag:current"),
            [43]
        );
        jwm.refresh_tags_overview();
        assert!(
            !jwm.features
                .system_ui
                .tags_overview()
                .unwrap()
                .has_workspace_match()
        );
    }

    #[test]
    fn workspace_filters_limit_multitag_copies_and_follow_the_selected_monitor() {
        use crate::backend::common_define::{Mods, keys};

        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(left);
        for (monitor, id) in [(left, 41), (right, 42)] {
            let key = attach_window(&mut jwm, monitor, id);
            jwm.state.clients[key].name = "Cafe\u{301}".into();
            jwm.state.clients[key].state.tags = 2 | 4;
            jwm.state.clients[key].state.is_hidden = true;
        }
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        for ch in "屏幕：其他 工作区：３ 状态：最小化 café".chars() {
            let key = if ch.is_ascii() {
                ch as u32
            } else {
                0x0100_0000 | ch as u32
            };
            assert!(jwm.edit_workspace_search(&mut backend, key, Mods::empty()));
        }
        let choice = |jwm: &Jwm| {
            let grid = jwm.features.system_ui.tags_overview().unwrap();
            assert_eq!(grid.workspace_heading(), "1 workspace");
            grid.targets[grid.selected]
        };
        assert_eq!(choice(&jwm), (right, 2));
        jwm.state.sel_mon = Some(right);
        jwm.refresh_tags_overview();
        assert_eq!(choice(&jwm), (left, 2));
        for ch in " -tag:2".chars() {
            assert!(jwm.edit_workspace_search(&mut backend, ch as u32, Mods::empty()));
        }
        let grid = jwm.features.system_ui.tags_overview().unwrap();
        assert_eq!(grid.workspace_heading(), "0 workspaces");
        assert!(!grid.has_workspace_match());

        // The windows live on tags 2 and 3. A trailing comma must leave
        // no target, and completing the list should show only tag 3.
        assert!(jwm.edit_workspace_search(&mut backend, keys::KEY_u, Mods::CONTROL));
        for ch in "screen:other is:urgent,minimized tag:1,".chars() {
            assert!(jwm.edit_workspace_search(&mut backend, ch as u32, Mods::empty()));
        }
        let grid = jwm.features.system_ui.tags_overview().unwrap();
        assert!(!grid.has_workspace_match());
        assert!(jwm.edit_workspace_search(&mut backend, '3' as u32, Mods::empty()));
        assert_eq!(choice(&jwm), (left, 2));
        // Extend the list with a range that also includes tag 2.
        for ch in ",1-".chars() {
            assert!(jwm.edit_workspace_search(&mut backend, ch as u32, Mods::empty()));
        }
        let grid = jwm.features.system_ui.tags_overview().unwrap();
        assert!(!grid.has_workspace_match());
        assert!(jwm.edit_workspace_search(&mut backend, '2' as u32, Mods::empty()));
        let grid = jwm.features.system_ui.tags_overview().unwrap();
        assert_eq!(grid.workspace_heading(), "2 workspaces");
    }

    #[test]
    fn workspace_search_respects_monitor_locks_and_updates_titles_without_showing_them() {
        use crate::backend::common_define::Mods;

        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(left);
        let notes = attach_window(&mut jwm, left, 41);
        jwm.state.clients[notes].class = "Editor".into();
        jwm.state.clients[notes].name = "Q4 private notes".into();
        jwm.state.clients[notes].state.tags = 2 | 4;
        let hidden = attach_window(&mut jwm, right, 42);
        jwm.state.clients[hidden].state.is_hidden = true;
        jwm.state.clients[hidden].instance = "Q4".into();
        jwm.state.clients[hidden].state.tags = 8;
        for id in 43..=46 {
            let key = attach_window(&mut jwm, left, id);
            jwm.state.clients[key].name = "Q4".into();
            match id {
                43 => jwm.state.clients[key].state.is_sticky = true,
                44 => jwm.state.clients[key].state.is_swallowed = true,
                45 => jwm.state.clients[key].state.tags = u32::MAX,
                _ => jwm.state.clients[key].state.is_dock = true,
            }
        }
        let search = |jwm: &mut Jwm, backend: &mut LockSpyBackend| {
            jwm.toggle_tags_overview(backend, &WMArgEnum::Int(0))
                .unwrap();
            for c in "q4".chars() {
                assert!(jwm.edit_workspace_search(backend, c as u32, Mods::empty()));
            }
        };
        search(&mut jwm, &mut backend);
        let grid = jwm.features.system_ui.tags_overview_mut().unwrap();
        assert_eq!(grid.workspace_heading(), "3 workspaces");
        assert_eq!(grid.cells[0].summary.matches, Some(0));
        assert_eq!(grid.cells[1].summary.application.as_deref(), Some("Editor"));
        assert_eq!(grid.targets[grid.selected], (left, 1));
        assert!(grid.cycle_occupied(true));
        assert_eq!(grid.targets[grid.selected], (right, 3));
        assert_eq!(jwm.state.sel_mon, Some(left));
        jwm.cancel_tags_overview(&mut backend);
        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(1)).unwrap();
        search(&mut jwm, &mut backend);
        assert_eq!(
            jwm.features
                .system_ui
                .tags_overview()
                .unwrap()
                .workspace_heading(),
            "2 workspaces"
        );
        jwm.state.clients[notes].name = "Other".into();
        jwm.refresh_tags_overview();
        let grid = jwm.features.system_ui.tags_overview().unwrap();
        assert_eq!(grid.workspace_heading(), "0 workspaces");
        assert!(grid.targets.iter().all(|(m, _)| *m == left));
    }

    #[test]
    fn workspace_cards_browse_inactive_windows_and_restore_the_original_search() {
        use crate::backend::common_define::{Mods, keys};
        use crate::jwm::features::system_ui::OverlayParts;
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(left);
        for (id, name) in [(41, "Q1"), (42, "Q2"), (43, "Unrelated")] {
            let key = attach_window(&mut jwm, right, id);
            let c = &mut jwm.state.clients[key];
            c.name = name.into();
            c.state.tags = 2;
            c.state.is_hidden = id == 41;
        }
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        assert!(jwm.edit_workspace_search(&mut backend, 'q' as u32, Mods::empty()));
        jwm.cycle_workspace_window(&mut backend, false);
        let original = jwm.workspace_window_caption().unwrap();
        jwm.inspect_workspace(&mut backend, None);
        let mut parts = OverlayParts::default();
        let strip = jwm.workspace_cards(&mut parts, 1280.).unwrap();
        assert_eq!(strip.cards.len(), 2);
        assert_eq!(parts.selected, Some(1));
        assert!(strip.cards[1].minimized);
        assert!(strip.cards.iter().all(|card| card.window.is_none()));
        assert_eq!(parts.items, ["Q2", "Q1"]);
        jwm.workspace_cards_key(&mut backend, keys::KEY_Tab, Mods::empty(), false, None)
            .unwrap();
        jwm.workspace_cards_key(&mut backend, keys::KEY_Escape, Mods::empty(), false, None)
            .unwrap();
        assert!(!jwm.browsing_workspace_windows());
        assert_eq!(
            jwm.workspace_window_caption().as_deref(),
            Some(original.as_str())
        );
        assert_eq!(jwm.state.sel_mon, Some(left));
        assert_eq!(jwm.state.monitors[right].get_active_tags(), 1);
        jwm.inspect_workspace(&mut backend, None);
        jwm.workspace_cards_key(&mut backend, keys::KEY_Return, Mods::empty(), false, None)
            .unwrap();
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(jwm.state.sel_mon, Some(right));
        assert_eq!(jwm.state.monitors[right].get_active_tags(), 2);
        let key = jwm.get_selected_client_key().unwrap();
        assert_eq!(jwm.state.clients[key].win.raw(), 41);
        assert!(!jwm.state.clients[key].state.is_hidden);
    }

    #[test]
    fn workspace_cards_keep_digits_local_and_reject_a_window_moved_before_confirmation() {
        use crate::backend::common_define::{Mods, keys};
        use crate::jwm::features::system_ui::OverlayParts;
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        jwm.state.sel_mon = Some(left);
        let first = attach_window(&mut jwm, left, 41);
        let other = attach_window(&mut jwm, left, 42);
        let sticky = attach_window(&mut jwm, left, 43);
        jwm.state.clients[sticky].state.is_sticky = true;
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        jwm.inspect_workspace(&mut backend, None);
        jwm.workspace_cards_key(&mut backend, keys::KEY_End, Mods::empty(), false, None)
            .unwrap();
        let mut parts = OverlayParts::default();
        let strip = jwm.workspace_cards(&mut parts, 320.).unwrap();
        assert_eq!(parts.scroll.unwrap().total, 2);
        assert_eq!(parts.selected, Some(0));
        assert_eq!(strip.cards.len(), 1);
        assert_eq!(strip.cards[0].window, Some(jwm.state.clients[first].win));
        jwm.state.clients[first].state.tags = 2;
        jwm.workspace_cards_key(&mut backend, keys::KEY_1, Mods::empty(), false, Some(0))
            .unwrap();
        assert!(jwm.browsing_workspace_windows());
        assert_eq!(jwm.state.monitors[left].get_active_tags(), 1);
        let strip = jwm.workspace_cards(&mut parts, 320.).unwrap();
        assert!(strip.cards[0].window.is_none());
        assert_eq!(strip.cards[0].title, "Unavailable window");
        jwm.workspace_cards_key(&mut backend, keys::KEY_Home, Mods::empty(), false, None)
            .unwrap();
        jwm.workspace_cards_key(&mut backend, keys::KEY_1, Mods::empty(), false, Some(0))
            .unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(other));
    }

    #[test]
    fn workspace_cards_leave_empty_cells_and_held_drag_alone() {
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        jwm.state.sel_mon = Some(left);
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        jwm.inspect_workspace(&mut backend, None);
        assert!(!jwm.browsing_workspace_windows());
        attach_window(&mut jwm, left, 81);
        jwm.refresh_tags_overview();
        let grid = jwm.features.system_ui.tags_overview().unwrap();
        let geo =
            tags_grid::grid_geometry(jwm.system_ui_viewport().rect(), grid.cells.len(), grid.cols);
        let [x, y, w, h] = geo.cells[0].cell;
        let (x, y) = ((x + w / 2.) as f64, (y + h / 2.) as f64);
        jwm.press_tags_overview(&mut backend, x, y);
        jwm.inspect_workspace(&mut backend, None);
        assert!(!jwm.browsing_workspace_windows());
        assert!(jwm.cancel_tags_overview_drag(&mut backend));
        use crate::backend::common_define::{Mods, keys};
        assert!(jwm.edit_workspace_search(&mut backend, keys::KEY_slash, Mods::empty()));
        jwm.inspect_workspace(&mut backend, Some((x, y)));
        assert!(jwm.browsing_workspace_windows());
    }

    #[test]
    fn workspace_search_focus_restores_only_the_first_match_on_the_chosen_output_and_tag() {
        use crate::backend::common_define::Mods;

        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(left);
        let older = attach_window(&mut jwm, right, 41);
        let newer = attach_window(&mut jwm, right, 42);
        for (key, app) in [(older, "Reader"), (newer, "Editor")] {
            let client = &mut jwm.state.clients[key];
            client.name = "Q4 report".into();
            client.class = app.into();
            client.state.tags = 2 | 8;
            client.state.is_hidden = true;
        }
        let other = attach_window(&mut jwm, right, 43);
        jwm.state.clients[other].state.tags = 8;
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        assert!(jwm.edit_workspace_search(&mut backend, 'q' as u32, Mods::empty()));
        let grid = jwm.features.system_ui.tags_overview_mut().unwrap();
        assert!(grid.cycle_occupied(false));
        assert_eq!(grid.targets[grid.selected], (right, 3));
        let summary = &grid.cells[grid.selected].summary;
        assert_eq!(summary.matches, Some(2));
        assert_eq!(summary.application.as_deref(), Some("Editor"));
        jwm.sync_system_ui(&mut backend);
        jwm.focus_workspace_match(&mut backend).unwrap();
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(jwm.state.sel_mon, Some(right));
        assert_eq!(jwm.state.monitors[left].get_active_tags(), 1);
        assert_eq!(jwm.state.monitors[right].get_active_tags(), 8);
        assert_eq!(jwm.get_selected_client_key(), Some(newer));
        assert_eq!(jwm.state.clients[newer].state.tags, 2 | 8);
        assert!(!jwm.state.clients[newer].state.is_hidden);
        assert!(jwm.state.clients[older].state.is_hidden);
    }

    #[test]
    fn workspace_search_browses_one_cell_and_keeps_the_exact_choice_across_refresh() {
        use crate::backend::common_define::Mods;
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(left);
        let mut keys = Vec::new();
        for (id, profile) in [(41, "first"), (42, "second"), (43, "third")] {
            let key = attach_window(&mut jwm, right, id);
            let client = &mut jwm.state.clients[key];
            client.name = "Q4\nreport".into();
            client.class = "Editor".into();
            client.instance = profile.into();
            client.state.tags = 2 | 8;
            client.state.is_hidden = true;
            keys.push(key);
        }
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        assert!(jwm.edit_workspace_search(&mut backend, 'q' as u32, Mods::empty()));
        assert!(jwm.workspace_window_caption().is_none());
        assert!(
            jwm.features
                .system_ui
                .overlay_parts()
                .hint
                .contains("Ctrl+Tab")
        );
        jwm.cycle_workspace_window(&mut backend, true);
        assert_eq!(
            jwm.workspace_window_caption().as_deref(),
            Some("Window 3 of 3  ·  Minimized  ·  Q4 report  ·  first")
        );
        assert_eq!(jwm.state.sel_mon, Some(left));
        assert!(
            keys.iter()
                .all(|&key| jwm.state.clients[key].state.is_hidden)
        );
        jwm.cycle_workspace_window(&mut backend, false);
        assert!(jwm.workspace_window_caption().unwrap().ends_with("third"));
        jwm.cycle_workspace_window(&mut backend, false);
        assert!(jwm.workspace_window_caption().unwrap().ends_with("second"));
        // The same client belongs to both workspaces. Cycling to another
        // workspace must start there without carrying over its title.
        assert!(
            jwm.features
                .system_ui
                .tags_overview_mut()
                .unwrap()
                .cycle_occupied(false)
        );
        assert!(jwm.workspace_window_caption().is_none());
        jwm.sync_system_ui(&mut backend);
        jwm.cycle_workspace_window(&mut backend, false);
        jwm.state.clients[keys[2]].name = "Other".into();
        jwm.refresh_tags_overview();
        jwm.sync_system_ui(&mut backend);
        assert_eq!(
            jwm.workspace_window_caption().as_deref(),
            Some("Window 1 of 2  ·  Minimized  ·  Q4 report  ·  second")
        );
        jwm.focus_workspace_match(&mut backend).unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(keys[1]));
        assert_eq!(jwm.state.monitors[right].get_active_tags(), 8);
        assert_eq!(jwm.state.clients[keys[1]].state.tags, 2 | 8);
        assert!(jwm.state.clients[keys[0]].state.is_hidden);
        assert!(jwm.state.clients[keys[2]].state.is_hidden);
    }

    #[test]
    fn workspace_search_edits_and_retired_matches_revoke_a_browsed_title() {
        use crate::backend::common_define::Mods;
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(left);
        let older = attach_window(&mut jwm, right, 41);
        let newer = attach_window(&mut jwm, right, 42);
        for key in [older, newer] {
            jwm.state.clients[key].name = "Qx report".into();
            jwm.state.clients[key].state.tags = 4;
        }
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        assert!(jwm.edit_workspace_search(&mut backend, 'q' as u32, Mods::empty()));
        jwm.cycle_workspace_window(&mut backend, false);
        assert!(jwm.workspace_window_caption().is_some());
        assert!(jwm.edit_workspace_search(&mut backend, 'x' as u32, Mods::empty()));
        assert!(jwm.workspace_window_caption().is_none());
        jwm.cycle_workspace_window(&mut backend, false);
        jwm.state.clients[older].name = "Retired".into();
        jwm.focus_workspace_match(&mut backend).unwrap();
        assert!(jwm.features.system_ui.is_tags_overview());
        assert_eq!(jwm.state.sel_mon, Some(left));
        assert!(jwm.workspace_window_caption().is_none());
        assert!(
            !jwm.features
                .system_ui
                .overlay_parts()
                .hint
                .contains("Ctrl+Tab")
        );
        jwm.focus_workspace_match(&mut backend).unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(newer));
    }

    #[test]
    fn workspace_search_focus_rechecks_an_output_locked_since_the_last_frame() {
        use crate::backend::common_define::Mods;

        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(left);
        let key = attach_window(&mut jwm, right, 41);
        jwm.state.clients[key].name = "Q4 report".into();
        jwm.state.clients[key].state.tags = 8;
        jwm.state.clients[key].state.is_hidden = true;
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        assert!(jwm.edit_workspace_search(&mut backend, 'q' as u32, Mods::empty()));
        jwm.features
            .monitor_lock
            .lock(jwm.state.monitors[right].num, (1920, 0, 1920, 1080));
        jwm.focus_workspace_match(&mut backend).unwrap();
        assert!(jwm.features.system_ui.is_tags_overview());
        assert_eq!(jwm.features.system_ui.overlay_parts().title, "0 workspaces");
        assert_eq!(jwm.state.sel_mon, Some(left));
        assert_eq!(jwm.state.monitors[left].get_active_tags(), 1);
        assert_eq!(jwm.state.monitors[right].get_active_tags(), 1);
        assert!(jwm.state.clients[key].state.is_hidden);
    }

    #[test]
    fn workspace_summaries_and_tab_follow_local_windows_across_unlocked_outputs() {
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(left);
        let editor = attach_window(&mut jwm, left, 41);
        jwm.state.clients[editor].class = "Notes".into();
        jwm.state.clients[editor].name = "Private document".into();
        let hidden = attach_window(&mut jwm, left, 42);
        jwm.state.clients[hidden].state.is_hidden = true;
        let parent = attach_window(&mut jwm, left, 43);
        jwm.state.clients[parent].state.is_swallowed = true;
        let sticky = attach_window(&mut jwm, left, 44);
        jwm.state.clients[sticky].state.is_sticky = true;
        let everywhere = attach_window(&mut jwm, left, 45);
        jwm.state.clients[everywhere].state.tags = u32::MAX;
        let music = attach_window(&mut jwm, right, 46);
        jwm.state.clients[music].state.tags = 4;
        jwm.state.clients[music].state.is_hidden = true;
        let mut grid = jwm.tags_overview_state(left);
        assert_eq!(grid.cells[0].summary.count, 2);
        assert_eq!(grid.cells[0].summary.application.as_deref(), Some("Notes"));
        assert_eq!(grid.cells[1].summary.count, 0);
        assert!(grid.cycle_occupied(false));
        assert_eq!(grid.targets[grid.selected], (right, 2));
        assert_eq!(grid.cells[grid.selected].summary.count, 1);
        assert!(grid.cells[grid.selected].summary.application.is_none());
        assert!(grid.cycle_occupied(false));
        assert_eq!(grid.selected, 0);
        assert!(grid.cycle_occupied(true));
        assert_eq!(grid.targets[grid.selected], (right, 2));
        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(1)).unwrap();
        let mut filtered = jwm.tags_overview_state(left);
        assert!(!filtered.cycle_occupied(false));
        assert!(!filtered.selection_explicit);
    }

    #[test]
    fn occupied_cycle_preserves_held_gestures_and_an_untouched_peek() {
        let mut grid = TagsOverviewState::new(&[], 1, WORK, 4);
        assert!(!grid.cycle_occupied(true));
        assert!(!grid.selection_explicit);
        grid.cells[3].occupied = true;
        grid.pending = Some(PendingCellPress {
            cell: 0,
            window: Some(1),
            dragging: true,
        });
        assert!(!grid.cycle_occupied(false));
        assert_eq!(grid.selected, 0);
        grid.pending = None;
        assert!(grid.cycle_occupied(false));
        assert_eq!(grid.selected, 3);
        assert!(grid.selection_explicit);
    }

    #[test]
    fn tags_overview_keyboard_move_crosses_displays_and_preserves_both_views() {
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(left);
        jwm.state.monitors[left].view_tag(0b011, false);
        let key = attach_window(&mut jwm, left, 42);
        jwm.state.clients[key].state.tags = 0b110;
        jwm.focus(&mut backend, Some(key)).unwrap();
        let mut overview = jwm.tags_overview_state(left);
        assert_eq!(overview.keyboard_source.unwrap().cell, 1);
        assert!(overview.move_selection(ExposeNavDirection::Down));
        assert!(overview.move_selection(ExposeNavDirection::Right));
        assert_eq!(overview.targets[overview.selected], (right, 1));
        jwm.features.system_ui = SystemUiState::TagsOverview(overview);
        jwm.move_focused_overview_window(&mut backend).unwrap();

        let overview = jwm.features.system_ui.tags_overview().unwrap();
        assert_eq!(overview.targets[overview.selected], (right, 1));
        assert!(!overview.has_keyboard_source());
        assert!(overview.window_ids[overview.selected].contains(&42));
        assert!(overview.just_transferred());
        assert!(overview.caption().starts_with("Moved to Display"));
        assert_eq!(jwm.state.clients[key].mon, Some(right));
        assert_eq!(jwm.state.clients[key].state.tags, 0b010);
        assert_eq!(jwm.state.sel_mon, Some(left));
        assert_eq!(jwm.state.monitors[left].get_active_tags(), 0b011);
        assert_eq!(jwm.state.monitors[right].get_active_tags(), 1);
        jwm.confirm_tags_overview(&mut backend).unwrap();
        assert_eq!(jwm.state.sel_mon, Some(right));
        assert_eq!(jwm.state.monitors[right].get_active_tags(), 0b010);
    }

    #[test]
    fn transfer_feedback_expires_on_navigation_or_a_replaced_client() {
        for navigate in [true, false] {
            let mut backend = LockSpyBackend::new();
            let mut jwm = jwm_on_two_monitors(&mut backend);
            let left = jwm.state.monitor_order[0];
            jwm.state.sel_mon = Some(left);
            let key = attach_window(&mut jwm, left, 42);
            jwm.focus(&mut backend, Some(key)).unwrap();
            let mut overview = jwm.tags_overview_state(left);
            assert!(overview.move_selection(ExposeNavDirection::Right));
            jwm.features.system_ui = SystemUiState::TagsOverview(overview);
            jwm.move_focused_overview_window(&mut backend).unwrap();
            jwm.refresh_tags_overview();
            assert!(
                jwm.features
                    .system_ui
                    .tags_overview()
                    .unwrap()
                    .just_transferred()
            );
            if navigate {
                let grid = jwm.features.system_ui.tags_overview_mut().unwrap();
                assert!(grid.move_selection(ExposeNavDirection::Left));
                assert!(grid.move_selection(ExposeNavDirection::Right));
            } else {
                jwm.state.clients.remove(key);
                let replacement = attach_window(&mut jwm, left, 42);
                jwm.state.clients[replacement].state.tags = 2;
                jwm.refresh_tags_overview();
            }
            assert!(
                !jwm.features
                    .system_ui
                    .tags_overview()
                    .unwrap()
                    .just_transferred()
            );
        }
    }

    #[test]
    fn tags_overview_keyboard_move_never_substitutes_a_new_source() {
        for change in ["focus", "sticky", "minimized", "geometry", "tags"] {
            let mut backend = LockSpyBackend::new();
            let mut jwm = jwm_on_two_monitors(&mut backend);
            let left = jwm.state.monitor_order[0];
            jwm.state.sel_mon = Some(left);
            let first = attach_window(&mut jwm, left, 42);
            let second = attach_window(&mut jwm, left, 43);
            jwm.focus(&mut backend, Some(first)).unwrap();
            let mut overview = jwm.tags_overview_state(left);
            assert!(overview.has_keyboard_source());
            assert!(overview.move_selection(ExposeNavDirection::Right));
            jwm.features.system_ui = SystemUiState::TagsOverview(overview);
            match change {
                "focus" => jwm.focus(&mut backend, Some(second)).unwrap(),
                "sticky" => jwm.state.clients[first].state.is_sticky = true,
                "minimized" => jwm.state.clients[first].state.is_hidden = true,
                "geometry" => jwm.state.monitors[left].geometry.w_w -= 1,
                "tags" => jwm.state.clients[first].state.tags = 0b101,
                _ => unreachable!(),
            }
            // Change arrived before the normal arrange/refresh.
            let tags = jwm.state.clients[first].state.tags;
            jwm.move_focused_overview_window(&mut backend).unwrap();
            assert_eq!(jwm.state.clients[first].state.tags, tags, "{change}");
            assert_eq!(jwm.state.clients[second].state.tags, 1, "{change}");
            jwm.refresh_tags_overview();
            assert!(
                !jwm.features
                    .system_ui
                    .tags_overview()
                    .unwrap()
                    .has_keyboard_source(),
                "{change}"
            );
        }
    }

    #[test]
    fn tags_overview_keyboard_move_does_not_collapse_membership_or_interrupt_a_drag() {
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        jwm.state.sel_mon = Some(left);
        let key = attach_window(&mut jwm, left, 42);
        jwm.state.clients[key].state.tags = 0b011;
        jwm.focus(&mut backend, Some(key)).unwrap();
        jwm.features.system_ui = SystemUiState::TagsOverview(jwm.tags_overview_state(left));
        jwm.move_focused_overview_window(&mut backend).unwrap();
        assert_eq!(jwm.state.clients[key].state.tags, 0b011);
        jwm.move_tags_overview_selection(&mut backend, ExposeNavDirection::Right);
        jwm.move_focused_overview_window(&mut backend).unwrap();
        assert_eq!(jwm.state.clients[key].state.tags, 0b011);

        let overview = jwm.features.system_ui.tags_overview_mut().unwrap();
        assert!(overview.move_selection(ExposeNavDirection::Right));
        let press = PendingCellPress {
            cell: 0,
            window: Some(42),
            dragging: true,
        };
        overview.pending = Some(press);
        jwm.move_focused_overview_window(&mut backend).unwrap();
        assert_eq!(jwm.state.clients[key].state.tags, 0b011);
        assert_eq!(
            jwm.features.system_ui.tags_overview().unwrap().pending,
            Some(press)
        );
    }

    #[test]
    fn changing_overview_monitor_cancels_the_previous_drag() {
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};
        let mut backend = DisplaySpyBackend::new(vec![
            output(1, 0, 0, 1920, 1080),
            output(2, 1920, 0, 1920, 1080),
        ]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let first = jwm.state.monitor_order[0];
        let second = jwm.state.monitor_order[1];
        attach_window(&mut jwm, first, 42);
        let mut overview = jwm.tags_overview_state(first);
        overview.pending = Some(PendingCellPress {
            cell: 0,
            window: Some(42),
            dragging: true,
        });
        jwm.features.system_ui = SystemUiState::TagsOverview(overview);
        jwm.state.sel_mon = Some(first);
        jwm.refresh_tags_overview();
        assert!(
            jwm.features
                .system_ui
                .tags_overview()
                .unwrap()
                .pending
                .is_some()
        );
        jwm.state.sel_mon = Some(second);
        jwm.refresh_tags_overview();
        let overview = jwm.features.system_ui.tags_overview().unwrap();
        assert_eq!(overview.monitor, Some(second));
        assert!(
            overview.pending.is_none(),
            "a drag cannot migrate to another monitor's grid"
        );
        assert_eq!(overview.targets[overview.selected], (second, 0));
        jwm.digit_tags_overview(&mut backend, 1).unwrap();
        assert_eq!(jwm.state.monitors[first].get_active_tags(), 1);
        assert_eq!(jwm.state.monitors[second].get_active_tags(), 2);
    }

    #[test]
    fn a_focus_change_before_flush_disarms_a_drag_and_redirects_an_untouched_digit() {
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(left);
        let key = attach_window(&mut jwm, left, 42);
        let mut overview = jwm.tags_overview_state(left);
        overview.pending = Some(PendingCellPress {
            cell: 0,
            window: Some(42),
            dragging: true,
        });
        jwm.state.sel_mon = Some(right);
        let grid = tags_grid::grid_geometry(
            jwm.system_ui_viewport().rect(),
            overview.cells.len(),
            overview.cols,
        );
        let [x, y] = crate::backend::compositor_common::layout_strip::center(grid.cells[1].cell);
        jwm.features.system_ui = SystemUiState::TagsOverview(overview);
        jwm.release_tags_overview(&mut backend, f64::from(x), f64::from(y))
            .unwrap();
        assert!(
            jwm.features
                .system_ui
                .tags_overview()
                .unwrap()
                .pending
                .is_none()
        );
        assert_eq!(jwm.state.clients[key].state.tags, 1);
        jwm.digit_tags_overview(&mut backend, 1).unwrap();
        assert_eq!(jwm.state.monitors[left].get_active_tags(), 1);
        assert_eq!(jwm.state.monitors[right].get_active_tags(), 2);
    }

    #[test]
    fn unplugging_a_locked_output_reflows_the_grid_and_cancels_a_press() {
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        jwm.state.sel_mon = Some(left);
        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(1)).unwrap();
        let mut overview = jwm.tags_overview_state(left);
        let cols = overview.cols;
        overview.pending = Some(PendingCellPress {
            cell: 0,
            window: None,
            dragging: false,
        });
        jwm.features.system_ui = SystemUiState::TagsOverview(overview);
        jwm.state.monitor_order.truncate(1);
        jwm.refresh_tags_overview();
        let rebuilt = jwm.features.system_ui.tags_overview().unwrap();
        assert_ne!(rebuilt.cols, cols);
        assert!(rebuilt.pending.is_none());
    }

    #[test]
    fn a_monitor_lock_closes_the_grid_and_removes_its_row_when_reopened() {
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(left);
        attach_window(&mut jwm, right, 42);
        let overview = jwm.tags_overview_state(left);
        assert!(overview.window_ids.iter().flatten().any(|&id| id == 42));
        jwm.features.system_ui = SystemUiState::TagsOverview(overview);
        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(1)).unwrap();
        assert!(!jwm.features.system_ui.is_active());
        let filtered = jwm.tags_overview_state(left);
        assert_eq!(filtered.cells.len(), CONFIG.load().tags_length());
        assert!(filtered.targets.iter().all(|&(monitor, _)| monitor == left));
        assert!(filtered.window_ids.iter().all(Vec::is_empty));
        assert!(!filtered.client_keys.contains_key(&42));
        assert!(jwm.lift_monitor_lock(&mut backend, 1));
        let restored = jwm.tags_overview_state(left);
        assert!(restored.window_ids.iter().flatten().any(|&id| id == 42));
    }

    #[test]
    fn live_previews_only_cover_the_primary_tag_on_each_display() {
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        jwm.state.monitors[left].view_tag(0b110, false);
        jwm.state.monitors[right].view_tag(u32::MAX, false);
        let overview = jwm.tags_overview_state(left);
        let targets: Vec<_> = live_cells(&overview)
            .iter()
            .map(|live| overview.targets[live.cell])
            .collect();
        assert_eq!(targets, vec![(left, 1), (right, 0)]);
        assert!(overview.cells[2].active, "secondary tags keep their frame");
    }

    #[test]
    fn a_removed_target_resets_to_an_untouched_peek() {
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(left);
        jwm.state.monitors[left].view_tag(0b110, false);
        let mut overview = jwm.tags_overview_state(left);
        assert!(overview.jump_selection_edge(true));
        let target = overview.targets[overview.selected];
        assert_eq!(target.0, right);
        jwm.features.system_ui = SystemUiState::TagsOverview(overview);
        jwm.state.monitor_order.reverse();
        jwm.refresh_tags_overview();
        let overview = jwm.features.system_ui.tags_overview().unwrap();
        assert_eq!(overview.targets[overview.selected], target);
        assert!(overview.selection_explicit);
        jwm.state.monitor_order.retain(|&monitor| monitor != right);
        jwm.refresh_tags_overview();
        let overview = jwm.features.system_ui.tags_overview().unwrap();
        assert_eq!(overview.targets[overview.selected], (left, 1));
        assert!(!overview.selection_explicit);
        jwm.confirm_tags_overview(&mut backend).unwrap();
        assert_eq!(jwm.state.monitors[left].get_active_tags(), 0b110);
    }

    #[test]
    fn desktop_layers_and_stale_sources_cannot_be_dragged() {
        let mut backend = LockSpyBackend::new();
        let mut jwm = jwm_on_two_monitors(&mut backend);
        let left = jwm.state.monitor_order[0];
        let desktop = attach_window(&mut jwm, left, 41);
        jwm.state.clients[desktop].state.is_desktop = true;
        let client = attach_window(&mut jwm, left, 42);
        let mut overview = jwm.tags_overview_state(left);
        assert_eq!(overview.window_ids[0], vec![42]);
        assert_eq!(jwm.overview_drag_client(&overview, 0, 42), Some(client));
        overview.pending = Some(PendingCellPress {
            cell: 0,
            window: Some(42),
            dragging: true,
        });
        jwm.state.clients[client].state.tags = 2;
        assert_eq!(jwm.overview_drag_client(&overview, 0, 42), None);
        jwm.state.clients[client].state.tags = 1;
        jwm.state.clients[client].state.is_sticky = true;
        jwm.features.system_ui = SystemUiState::TagsOverview(overview);
        jwm.refresh_tags_overview();
        let overview = jwm.features.system_ui.tags_overview().unwrap();
        assert_eq!(overview.window_ids[0], vec![42]);
        assert!(overview.pending.is_none());
    }

    #[test]
    fn desktop_overview_addresses_the_same_tag_on_distinct_outputs() {
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};
        let mut backend = DisplaySpyBackend::new(vec![
            output(1, -1920, 0, 1920, 1080),
            output(2, 0, 0, 1920, 1080),
        ]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        let overview = jwm.tags_overview_state(left);
        let tags = CONFIG.load().tags_length();
        assert_eq!(overview.cells.len(), tags * 2);
        assert_eq!(overview.targets[0], (left, 0));
        assert_eq!(overview.targets[tags], (right, 0));
        assert_ne!(
            overview.cells[0].display_label(),
            overview.cells[tags].display_label()
        );
        assert_eq!(live_cells(&overview).len(), 2);
        jwm.features.system_ui = SystemUiState::TagsOverview(overview);
        jwm.jump_tags_overview(&mut backend, tags + 1).unwrap();
        assert_eq!(jwm.state.sel_mon, Some(right));
        assert_eq!(jwm.state.monitors[right].get_active_tags(), 2);
        let rebuilt = jwm.tags_overview_state(right);
        assert_eq!(rebuilt.monitor, Some(right));
        assert_eq!(rebuilt.selected, tags + 1);
        assert_eq!(rebuilt.targets[rebuilt.selected], (right, 1));
        assert_eq!(rebuilt.cells.len(), tags * 2);
        assert_eq!(rebuilt.cols, tags as u32);
        assert_eq!(live_cells(&rebuilt).len(), 2);
    }

    #[test]
    fn returning_a_drag_to_an_inactive_source_keeps_the_overview_open() {
        use crate::core::models::WMClient;
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};

        let mut backend = DisplaySpyBackend::new(vec![
            output(1, 0, 0, 1920, 1080),
            output(2, 1920, 0, 1920, 1080),
        ]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let left = jwm.state.monitor_order[0];
        let right = jwm.state.monitor_order[1];
        jwm.state.sel_mon = Some(left);

        let mut active = WMClient::new(WindowId::from_raw(0x5a1));
        active.mon = Some(left);
        active.state.tags = 1;
        let focused = jwm.insert_client(active);
        jwm.attach_to_monitor(focused, left);
        jwm.focus(&mut backend, Some(focused)).unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(focused));

        let win = WindowId::from_raw(0x5a2);
        let mut inactive = WMClient::new(win);
        inactive.mon = Some(right);
        inactive.state.tags = 2;
        inactive.state.is_floating = true;
        inactive.geometry.x = 2200;
        inactive.geometry.y = 250;
        inactive.geometry.w = 720;
        inactive.geometry.h = 480;
        let window = jwm.insert_client(inactive);
        jwm.attach_to_monitor(window, right);

        let source = CONFIG.load().tags_length() + 1;
        let overview = jwm.tags_overview_state(left);
        assert_eq!(overview.targets[source], (right, 1));
        let before = [left, right].map(|mon| jwm.state.monitors[mon].get_active_tags());
        assert_eq!(before, [1, 1]);
        jwm.features.system_ui = SystemUiState::TagsOverview(overview);
        let overview = jwm.features.system_ui.tags_overview().unwrap();
        let grid = tags_grid::grid_geometry(
            jwm.system_ui_viewport().rect(),
            overview.cells.len(),
            overview.cols,
        );
        fn center([x, y, w, h]: [f32; 4]) -> (f64, f64) {
            (f64::from(x + w * 0.5), f64::from(y + h * 0.5))
        }
        let (_, frame) = tags_grid::presented_cell(&grid.cells[source], false);
        let outline = overview.cells[source].windows[0];
        let start =
            center(crate::backend::compositor_common::layout_strip::window_rect(frame, outline));
        let away = center(grid.cells[0].cell);
        let empty = center(grid.cells[source - 1].cell);
        let back = center(grid.cells[source].cell);

        assert_eq!(
            jwm.tags_overview_press_target(start.0, start.1),
            Some((TagsOverviewPress::Cell(source), Some(win.raw())))
        );
        assert_eq!(
            jwm.tags_overview_press_target(empty.0, empty.1),
            Some((TagsOverviewPress::Cell(source - 1), None))
        );
        jwm.press_tags_overview(&mut backend, start.0, start.1);
        let pending = jwm.features.system_ui.tags_overview().unwrap().pending;
        assert_eq!(pending.map(|press| press.window), Some(Some(win.raw())));
        jwm.hover_tags_overview(&mut backend, away.0, away.1);
        assert!(
            jwm.features
                .system_ui
                .tags_overview()
                .unwrap()
                .pending
                .is_some_and(|press| press.dragging)
        );
        jwm.hover_tags_overview(&mut backend, back.0, back.1);
        jwm.release_tags_overview(&mut backend, back.0, back.1)
            .unwrap();

        let overview = jwm.features.system_ui.tags_overview().unwrap();
        assert!(overview.pending.is_none());
        assert_eq!(jwm.state.sel_mon, Some(left));
        assert_eq!(jwm.get_selected_client_key(), Some(focused));
        assert_eq!(
            [left, right].map(|mon| jwm.state.monitors[mon].get_active_tags()),
            before
        );
        assert_eq!(jwm.state.clients[window].mon, Some(right));
        assert_eq!(jwm.state.clients[window].state.tags, 2);
    }

    #[test]
    fn an_output_geometry_change_cancels_a_held_overview_gesture() {
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};
        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.sel_mon.unwrap();
        let mut overview = jwm.tags_overview_state(monitor);
        overview.pending = Some(PendingCellPress {
            cell: 0,
            window: None,
            dragging: false,
        });
        jwm.features.system_ui = SystemUiState::TagsOverview(overview);
        jwm.state.monitors[monitor].geometry.w_w -= 16;
        jwm.refresh_tags_overview();
        assert!(
            jwm.features
                .system_ui
                .tags_overview()
                .unwrap()
                .pending
                .is_none()
        );
    }

    const WORK: [i32; 4] = [0, 0, 1920, 1080];

    fn frame(tags: u32, rect: [i32; 4]) -> TagClientFrame {
        TagClientFrame {
            win: 0x1000,
            tags,
            sticky: false,
            minimized: false,
            swallowed: false,
            urgent: false,
            rect,
        }
    }

    fn win_frame(win: u64, tags: u32, rect: [i32; 4]) -> TagClientFrame {
        TagClientFrame {
            win,
            ..frame(tags, rect)
        }
    }

    #[test]
    fn a_window_on_several_tags_appears_in_each_of_their_cells() {
        let cells = build_cells(&[frame(0b101, [100, 100, 400, 300])], 0b001, WORK, 9);
        assert_eq!(cells[0].windows.len(), 1);
        assert_eq!(cells[1].windows.len(), 0);
        assert_eq!(cells[2].windows.len(), 1);
        assert!(cells[0].occupied);
        assert!(!cells[1].occupied);
        assert!(cells[2].occupied);
    }

    #[test]
    fn a_sticky_window_draws_everywhere_but_occupies_nothing() {
        let sticky = TagClientFrame {
            // update_sticky_tags rewrites the mask to the active tag; the
            // flag, not the mask, is what makes it sticky.
            tags: 0b001,
            sticky: true,
            ..frame(0, [100, 100, 400, 300])
        };
        let cells = build_cells(&[sticky], 0b001, WORK, 9);
        for (index, cell) in cells.iter().enumerate() {
            assert_eq!(
                cell.windows.len(),
                1,
                "sticky window missing from cell {index}"
            );
            assert!(!cell.occupied, "sticky window must not occupy tag {index}");
        }
    }

    #[test]
    fn minimized_and_swallowed_windows_count_occupied_without_an_outline() {
        let minimized = TagClientFrame {
            minimized: true,
            ..frame(0b001, [100, 100, 400, 300])
        };
        let swallowed = TagClientFrame {
            swallowed: true,
            ..frame(0b010, [200, 200, 400, 300])
        };
        let cells = build_cells(&[minimized, swallowed], 0b001, WORK, 9);
        assert!(cells[0].occupied);
        assert!(cells[0].windows.is_empty());
        assert!(cells[1].occupied);
        assert!(cells[1].windows.is_empty());
        assert!(!cells[2].occupied);
    }

    #[test]
    fn a_client_spanning_every_tag_marks_none_occupied() {
        // The status bar's own convention: an all-tags client (its effective
        // mask is the full mask) must not light up the whole strip.
        let cells = build_cells(&[frame(0x1ff, [0, 0, 1920, 24])], 0b001, WORK, 9);
        for (index, cell) in cells.iter().enumerate() {
            assert_eq!(
                cell.windows.len(),
                1,
                "all-tags client missing from cell {index}"
            );
            assert!(!cell.occupied);
        }
    }

    #[test]
    fn an_urgent_window_marks_every_tag_it_sits_on() {
        // The status bar's urgent mask ORs the window's whole effective mask;
        // the grid does the same per cell.
        let urgent = TagClientFrame {
            urgent: true,
            ..frame(0b101, [100, 100, 400, 300])
        };
        let cells = build_cells(&[urgent], 0b001, WORK, 9);
        assert!(cells[0].urgent);
        assert!(!cells[1].urgent);
        assert!(cells[2].urgent);
        // The dot never appears on a tag the window only shares with a
        // calmer sibling.
        let calm = frame(0b010, [200, 200, 400, 300]);
        let cells = build_cells(&[urgent, calm], 0b001, WORK, 9);
        assert!(cells[1].occupied);
        assert!(!cells[1].urgent);
    }

    #[test]
    fn urgent_never_appears_without_occupied() {
        // Sticky and all-tags urgent windows float above the tag axis: like
        // the status bar's full-mask skip, they mark no tag.
        let sticky = TagClientFrame {
            tags: 0b001,
            sticky: true,
            urgent: true,
            ..frame(0, [100, 100, 400, 300])
        };
        let all_tags = TagClientFrame {
            urgent: true,
            ..frame(0x1ff, [200, 200, 400, 300])
        };
        let cells = build_cells(&[sticky, all_tags], 0b001, WORK, 9);
        for (index, cell) in cells.iter().enumerate() {
            assert!(!cell.urgent, "floating urgent window marked tag {index}");
            assert!(!cell.occupied);
        }
        // The invariant holds in general: urgent is a subset of occupied.
        let mixed = build_cells(
            &[
                TagClientFrame {
                    urgent: true,
                    ..frame(0b110, [100, 100, 400, 300])
                },
                frame(0b011, [200, 200, 400, 300]),
            ],
            0b001,
            WORK,
            9,
        );
        for cell in &mixed {
            assert!(!cell.urgent || cell.occupied);
        }
    }

    #[test]
    fn a_minimized_urgent_window_still_marks_its_tag() {
        // The status bar's urgent mask never looks at the hidden state, so
        // minimizing must not silence the signal — the dot is exactly how a
        // parked-away window stays visible.
        let minimized = TagClientFrame {
            minimized: true,
            urgent: true,
            ..frame(0b010, [100, 100, 400, 300])
        };
        let swallowed = TagClientFrame {
            swallowed: true,
            urgent: true,
            ..frame(0b100, [200, 200, 400, 300])
        };
        let cells = build_cells(&[minimized, swallowed], 0b001, WORK, 9);
        assert!(cells[1].urgent);
        assert!(cells[1].windows.is_empty());
        assert!(cells[2].urgent);
        assert!(cells[2].windows.is_empty());
        assert!(!cells[0].urgent);
    }

    #[test]
    fn urgency_clears_with_the_window_state() {
        // Once no window on the tag demands attention the dot goes away;
        // nothing latches.
        let urgent = TagClientFrame {
            urgent: true,
            ..frame(0b001, [100, 100, 400, 300])
        };
        let calmed = TagClientFrame {
            urgent: false,
            ..urgent
        };
        let cells = build_cells(&[urgent], 0b001, WORK, 9);
        assert!(cells[0].urgent);
        let cells = build_cells(&[calmed], 0b001, WORK, 9);
        assert!(cells[0].occupied);
        assert!(!cells[0].urgent);
    }

    #[test]
    fn outlines_are_normalized_to_the_work_area_and_clipped_to_the_cell() {
        let cells = build_cells(
            &[
                // Fully inside.
                frame(0b001, [960, 540, 960, 540]),
                // Hanging off the left/top: clipped, not dropped.
                frame(0b001, [-100, -50, 300, 200]),
                // Floating past the right/bottom edge.
                frame(0b001, [1800, 1000, 400, 400]),
                // Entirely outside: no outline at all.
                frame(0b001, [5000, 5000, 100, 100]),
            ],
            0b001,
            WORK,
            9,
        );
        let windows = &cells[0].windows;
        assert_eq!(windows.len(), 3);
        let close = |actual: [f32; 4], expected: [f32; 4]| {
            actual
                .iter()
                .zip(expected.iter())
                .all(|(a, e)| (a - e).abs() < 0.0001)
        };
        assert!(close(windows[0], [0.5, 0.5, 0.5, 0.5]), "{:?}", windows[0]);
        assert!(
            close(windows[1], [0.0, 0.0, 200.0 / 1920.0, 150.0 / 1080.0]),
            "{:?}",
            windows[1]
        );
        assert!(
            close(
                windows[2],
                [
                    1800.0 / 1920.0,
                    1000.0 / 1080.0,
                    120.0 / 1920.0,
                    80.0 / 1080.0,
                ]
            ),
            "{:?}",
            windows[2]
        );
        for window in windows {
            let [x, y, w, h] = *window;
            assert!(x >= 0.0 && y >= 0.0 && x + w <= 1.001 && y + h <= 1.001);
        }
    }

    #[test]
    fn the_snapshot_rect_is_used_verbatim() {
        // The caller resolves a parked window through hidden_restore_rect;
        // whatever rect arrives is what the cell shows. Pin that down with a
        // window whose rect sits on a negative-origin monitor's work area.
        let work = [-1920, 40, 1920, 1040];
        let cells = build_cells(&[frame(0b001, [-1920, 40, 960, 520])], 0b001, work, 9);
        assert_eq!(cells[0].windows, vec![[0.0, 0.0, 0.5, 0.5]]);
    }

    #[test]
    fn active_marks_every_visible_tag() {
        let cells = build_cells(&[], 0b0110, WORK, 9);
        assert!(!cells[0].active);
        assert!(cells[1].active);
        assert!(cells[2].active);
        assert!(!cells[3].active);
        // The dwm "view all" mask makes every tag active.
        let all = build_cells(&[], u32::MAX, WORK, 9);
        assert!(all.iter().all(|cell| cell.active));
    }

    #[test]
    fn opening_preselects_the_lowest_active_tag() {
        let state = TagsOverviewState::new(&[], 0b1010, WORK, 9);
        assert_eq!(state.selected, 1);
        let none_active = TagsOverviewState::new(&[], 0, WORK, 9);
        assert_eq!(none_active.selected, 0);
    }

    #[test]
    fn home_and_end_jump_to_grid_edges_without_wrapping() {
        let mut state = TagsOverviewState::new(&[], 0b001, WORK, 9);
        assert_eq!(state.selected, 0);
        assert!(state.jump_selection_edge(true));
        assert_eq!(state.selected, 8);
        assert!(!state.jump_selection_edge(true));
        assert!(state.jump_selection_edge(false));
        assert_eq!(state.selected, 0);
        assert!(!state.jump_selection_edge(false));
    }

    #[test]
    fn page_selection_steps_by_one_grid_row() {
        let mut state = TagsOverviewState::new(&[], 0b001, WORK, 9);
        let cols = state.cols as usize;
        assert!(state.page_selection(1));
        assert_eq!(state.selected, cols);
        assert!(state.page_selection(1));
        assert_eq!(state.selected, (cols * 2).min(8));
        // Already near the end: clamp, then a further page is a no-op.
        state.selected = 8;
        assert!(!state.page_selection(1));
        assert!(state.page_selection(-1));
        assert_eq!(state.selected, 8usize.saturating_sub(cols));
    }

    #[test]
    fn compact_columns_keep_the_aspect_based_row_count() {
        for (w, h) in [
            (1920, 1080),
            (1280, 800),
            (740, 650),
            (1080, 1920),
            (3440, 1440),
        ] {
            for count in 1..=31 {
                let cols = grid_cols(count, [0, 0, w, h]) as usize;
                let rows =
                    count.div_ceil(expose_grid_cols(count, w as f32, h as f32).max(1) as usize);
                assert_eq!(count.div_ceil(cols), rows);
                assert!((cols - 1) * rows < count);
            }
        }
        assert_eq!(grid_cols(9, [0, 0, 1280, 800]), 3);
    }

    #[test]
    fn caption_names_only_a_live_drop_target_and_distinguishes_the_current_view() {
        let mut state = TagsOverviewState::new(&[win_frame(7, 1, WORK)], 1, WORK, 9);
        assert_eq!(state.caption(), "Workspace 1  ·  Current  ·  1 window");
        state.pending = Some(PendingCellPress {
            cell: 0,
            window: Some(7),
            dragging: true,
        });
        state.drag_target = Some(1);
        assert_eq!(state.caption(), "Move to Workspace 2");
        state.cells[1].output_number = Some(1);
        assert_eq!(state.caption(), "Move to Display 2 / Workspace 2");
        state.drag_target = None;
        assert!(!state.caption().starts_with("Move to"));
    }

    #[test]
    fn movement_clamps_at_the_grid_edges_instead_of_wrapping() {
        let mut state = TagsOverviewState::new(&[], 0b001, WORK, 9);
        assert_eq!(state.cols, 3);
        let cols = state.cols as usize;

        assert!(
            !state.move_selection(ExposeNavDirection::Left),
            "column 0 clamps left"
        );
        assert!(state.move_selection(ExposeNavDirection::Right));
        assert_eq!(state.selected, 1);
        assert!(
            !state.move_selection(ExposeNavDirection::Up),
            "the top row clamps up"
        );
        assert_eq!(state.selected, 1);

        // Walk to the last row, then Down onto the short row stays put.
        state.selected = 8;
        assert!(!state.move_selection(ExposeNavDirection::Down));
        assert_eq!(state.selected, 8);

        // Down moves a full column when the row below exists.
        state.selected = 0;
        assert!(state.move_selection(ExposeNavDirection::Down));
        assert_eq!(state.selected, cols);
    }

    #[test]
    fn movement_matches_the_drawn_grid_shape() {
        // The consistency property expose pins between expose_grid_cols and
        // build_expose_entries, here between grid_cols, move_selection and
        // the geometry both compositors draw.
        for (n, w, h) in [
            (1usize, 1920, 1080),
            (9, 1920, 1080),
            (31, 3440, 1440),
            (7, 1080, 1920),
        ] {
            let work = [0, 0, w, h];
            let cols = grid_cols(n, work);
            let geometry = crate::backend::compositor_common::tags_grid::grid_geometry(
                [0.0, 0.0, w as f32, h as f32],
                n,
                cols,
            );
            assert_eq!(
                geometry.cols, cols,
                "{n} tags: renderer and walker disagree"
            );

            let mut state = TagsOverviewState::new(&[], 1, work, n);
            if n > cols as usize {
                assert!(state.move_selection(ExposeNavDirection::Down));
                assert_eq!(
                    geometry.cells[0].cell[0], geometry.cells[state.selected].cell[0],
                    "{n} tags: Down must stay in the column"
                );
            }
        }
    }

    #[test]
    fn commit_mask_rejects_an_out_of_range_selection() {
        assert_eq!(commit_mask(0, 9), Some(1));
        assert_eq!(commit_mask(3, 9), Some(0b1000));
        assert_eq!(commit_mask(30, 31), Some(1 << 30));
        // A config reload shrank the list under the open panel.
        assert_eq!(commit_mask(9, 9), None);
        assert_eq!(commit_mask(2, 0), None);
        assert_eq!(commit_mask(40, 64), None);
    }

    #[test]
    fn a_press_arms_a_cell_cancels_the_scrim_and_dies_on_the_panel() {
        assert_eq!(plan_press(Some(2), true), TagsOverviewPress::Cell(2));
        // A cell never sits outside the panel, but the arm stays total.
        assert_eq!(plan_press(Some(2), false), TagsOverviewPress::Cell(2));
        assert_eq!(plan_press(None, false), TagsOverviewPress::Cancel);
        assert_eq!(plan_press(None, true), TagsOverviewPress::Keep);
    }

    #[test]
    fn every_outline_has_its_window_id_in_the_same_back_to_front_order() {
        let (cells, window_ids) = build_cells_with_ids(
            &[
                win_frame(11, 0b001, [100, 100, 400, 300]),
                win_frame(22, 0b001, [200, 200, 400, 300]),
                // Minimized: occupies, but draws and identifies nothing.
                TagClientFrame {
                    minimized: true,
                    ..win_frame(33, 0b001, [300, 300, 400, 300])
                },
                win_frame(44, 0b101, [400, 400, 400, 300]),
            ],
            0b001,
            WORK,
            9,
        );
        for (index, cell) in cells.iter().enumerate() {
            assert_eq!(
                cell.windows.len(),
                window_ids[index].len(),
                "cell {index}: ids must stay parallel to outlines"
            );
        }
        assert_eq!(window_ids[0], vec![11, 22, 44]);
        assert_eq!(window_ids[2], vec![44]);
    }

    #[test]
    fn the_snapshot_starts_without_a_pending_press() {
        let state =
            TagsOverviewState::new(&[win_frame(7, 0b001, [0, 0, 400, 300])], 0b001, WORK, 9);
        assert_eq!(state.window_ids[0], vec![7]);
        assert_eq!(state.pending, None);
        assert_eq!(state.monitor, None);
    }

    #[test]
    fn a_sticky_wireframe_draws_and_goes_live_but_never_arms_a_drag() {
        let sticky = TagClientFrame {
            sticky: true,
            ..win_frame(9, 0b001, [100, 100, 400, 300])
        };
        let plain = win_frame(7, 0b001, [500, 500, 400, 300]);
        let state = TagsOverviewState::new(&[sticky, plain], 0b001, WORK, 9);
        // Ids stay parallel to the outlines in every cell: the live cell
        // pairs each outline with its window, sticky included.
        assert_eq!(state.window_ids[0], vec![9, 7]);
        assert_eq!(state.window_ids[4], vec![9]);
        let live = live_cell(&state).expect("the on-screen tag goes live");
        assert_eq!(live.windows.len(), 2);
        assert_eq!(live.windows[0].0, WindowId::from_raw(9));
        // But the sticky outline is not a drag source, in any cell; the
        // press on it settles as the click. The plain one is.
        assert_eq!(state.drag_source(0, 0), None);
        assert_eq!(state.drag_source(4, 0), None);
        assert_eq!(state.drag_source(0, 1), Some(7));
        assert_eq!(state.drag_source(0, 2), None, "past the outlines");
        assert_eq!(state.drag_source(9, 0), None, "past the cells");
    }

    #[test]
    fn a_release_on_the_source_cell_is_a_click_without_a_drag() {
        // A plain press can click a workspace or one of its window outlines.
        for pending in [
            PendingCellPress {
                cell: 2,
                window: None,
                dragging: false,
            },
            PendingCellPress {
                cell: 2,
                window: Some(9),
                dragging: false,
            },
        ] {
            assert_eq!(
                plan_release(pending, Some(2)),
                TagsOverviewRelease::View(2),
                "{pending:?}"
            );
        }
    }

    #[test]
    fn a_drag_released_on_another_cell_moves_the_window() {
        let pending = PendingCellPress {
            cell: 0,
            window: Some(9),
            dragging: true,
        };
        assert_eq!(
            plan_release(pending, Some(4)),
            TagsOverviewRelease::MoveToTag {
                window: 9,
                target: 4
            }
        );
    }

    #[test]
    fn a_release_off_every_cell_only_disarms() {
        let drag = PendingCellPress {
            cell: 0,
            window: Some(9),
            dragging: true,
        };
        // The scrim — and the panel's dead space — commit nothing.
        assert_eq!(plan_release(drag, None), TagsOverviewRelease::Disarm);
        // A press that never became a drag settles nothing off its own cell:
        // without a wireframe in hand there is nothing to drop, and a bare
        // press-release straddling two cells is not a gesture the grid sells.
        let plain = PendingCellPress {
            cell: 0,
            window: None,
            dragging: false,
        };
        assert_eq!(plan_release(plain, Some(4)), TagsOverviewRelease::Disarm);
        let held_window_never_moved = PendingCellPress {
            cell: 0,
            window: Some(9),
            dragging: false,
        };
        assert_eq!(
            plan_release(held_window_never_moved, Some(4)),
            TagsOverviewRelease::Disarm,
            "a window drop requires the boundary-crossing motion"
        );
    }

    #[test]
    fn the_live_cell_pairs_each_outline_with_its_window_id() {
        let state = TagsOverviewState::new(
            &[
                win_frame(0x100, 0b001, [960, 540, 960, 540]),
                win_frame(0x200, 0b001, [0, 0, 480, 270]),
                win_frame(0x300, 0b010, [100, 100, 400, 300]),
            ],
            0b001,
            WORK,
            9,
        );
        let live = live_cell(&state).expect("the on-screen tag goes live");
        assert_eq!(live.cell, 0);
        // The payload reuses the wireframe's own rects, in the same order.
        let rects: Vec<[f32; 4]> = live.windows.iter().map(|(_, rect)| *rect).collect();
        assert_eq!(rects, state.cells[0].windows);
        let ids: Vec<u64> = live.windows.iter().map(|(id, _)| id.raw()).collect();
        assert_eq!(ids, state.window_ids[0]);
    }

    #[test]
    fn the_live_cell_is_the_lowest_active_tag_not_the_highlight() {
        // A multi-tag view live-draws its primary tag; the keyboard
        // highlight — which the user can move anywhere — never decides it.
        let mut state =
            TagsOverviewState::new(&[win_frame(0x100, 0b110, [0, 0, 960, 540])], 0b110, WORK, 9);
        state.selected = 2;
        let live = live_cell(&state).expect("a visible tag is live");
        assert_eq!(live.cell, 1);
        assert_eq!(live.windows.len(), 1);
    }

    #[test]
    fn nothing_visible_means_no_live_cell() {
        let state =
            TagsOverviewState::new(&[win_frame(0x100, 0b001, [0, 0, 960, 540])], 0, WORK, 9);
        assert_eq!(live_cell(&state), None);
    }

    #[test]
    fn the_live_cell_skips_outlineless_windows_like_the_wireframe_does() {
        let state = TagsOverviewState::new(
            &[
                TagClientFrame {
                    minimized: true,
                    ..win_frame(0x100, 0b001, [0, 0, 960, 540])
                },
                win_frame(0x200, 0b001, [100, 100, 400, 300]),
            ],
            0b001,
            WORK,
            9,
        );
        let live = live_cell(&state).expect("the on-screen tag goes live");
        assert_eq!(live.windows.len(), 1);
        assert_eq!(live.windows[0].0, WindowId::from_raw(0x200));
        assert!(
            state.cells[0].occupied,
            "the minimized window still occupies"
        );
    }
}
