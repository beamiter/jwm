//! Expose / Mission Control grid layout and animation.
//!
//! Platform-neutral: the entry's window identifier is generic so the X11
//! compositor can instantiate it with `u32` XIDs and the Wayland compositor
//! with its `u64` window ids. Previously the layout and tick logic existed
//! twice (X11 tree and an inline Wayland copy) and had already drifted; this
//! module is the single canonical implementation.

pub(crate) mod label;
pub(crate) mod search;
pub mod shelf;

use crate::backend::api::ExposeNavDirection;

/// Entry for Expose/Mission Control mode.
pub struct ExposeEntry<Id> {
    pub id: Id,
    /// The window's sanitized title and space available in this grid cell.
    pub title: String,
    pub cell_width: f32,
    /// Pixel dimensions of the actual caption, zero if no texture is available.
    pub label_size: [f32; 2],
    pub orig_x: f32,
    pub orig_y: f32,
    pub orig_w: f32,
    pub orig_h: f32,
    pub target_x: f32,
    pub target_y: f32,
    pub target_w: f32,
    pub target_h: f32,
    pub current_x: f32,
    pub current_y: f32,
    pub current_w: f32,
    pub current_h: f32,
    pub is_hovered: bool,
}

impl<Id> ExposeEntry<Id> {
    /// A narrow portrait surface can use the empty space in its own column.
    /// Keep the client's natural aspect ratio and the grid's vertical alignment.
    pub(crate) fn title_budget(&self) -> u32 {
        let normal = super::window_tabs::title_budget(self.target_w);
        normal.max(self.cell_width.min(180.) as u32)
    }

    pub(crate) fn caption(&self, [x, y, w, h]: [f32; 4], [tw, th]: [f32; 2]) -> Option<[f32; 4]> {
        if tw <= 0. || th <= 0. {
            return None;
        }
        // Bound a travelling label to its cell as the thumbnail settles.
        let centre = x + w * 0.5;
        let distance = (centre - (self.target_x + self.target_w * 0.5)).abs();
        let available = w.max((self.cell_width - 2. * distance).min(tw));
        expose_label_rect(centre - available * 0.5, y, available, h, tw, th)
    }
}

pub struct ExposeTickResult {
    pub keep_animating: bool,
    pub clear_entries: bool,
}

/// Column count of the expose grid for `n` entries on a `screen_w`×`screen_h`
/// output. Shared by [`build_expose_entries`] and keyboard navigation so the
/// hit geometry and the arrow-key walk can never disagree on the grid shape.
///
/// Never more columns than entries: cells fill from the left, so a spare
/// column would leave an empty strip on the right (one window on a 16:9
/// output would sit in the left half).
pub(crate) fn expose_grid_cols(n: usize, screen_w: f32, screen_h: f32) -> u32 {
    let screen_w = if screen_w.is_finite() {
        screen_w.max(1.0)
    } else {
        1.0
    };
    let screen_h = if screen_h.is_finite() {
        screen_h.max(1.0)
    } else {
        1.0
    };
    // Two landscape thumbnails are legible stacked on portrait displays.
    if n == 2 && screen_w < screen_h {
        return 1;
    }
    let screen_aspect = screen_w / screen_h.max(1.0);
    let max_cols = u32::try_from(n).unwrap_or(u32::MAX).max(1);
    (((n as f32 * screen_aspect).sqrt()).ceil() as u32).clamp(1, max_cols)
}

/// Move the keyboard selection one step through the expose grid laid out by
/// [`build_expose_entries`] (row-major order).
///
/// No selection yet picks the first entry regardless of direction; movement
/// clamps at row and grid edges instead of wrapping, and Down onto a short
/// last row stays put rather than landing past the end.
pub(crate) fn move_expose_selection(
    current: Option<usize>,
    dir: ExposeNavDirection,
    len: usize,
    cols: u32,
) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let cols = cols.max(1) as usize;
    let idx = match current {
        None => return Some(0),
        Some(i) => i.min(len - 1),
    };
    let col = idx % cols;
    let next = match dir {
        ExposeNavDirection::Left if col == 0 => idx,
        ExposeNavDirection::Left => idx - 1,
        ExposeNavDirection::Right if col + 1 >= cols => idx,
        ExposeNavDirection::Right if idx + 1 >= len => idx,
        ExposeNavDirection::Right => idx + 1,
        ExposeNavDirection::Up if idx < cols => idx,
        ExposeNavDirection::Up => idx - cols,
        ExposeNavDirection::Down if idx + cols >= len => idx,
        ExposeNavDirection::Down => idx + cols,
    };
    Some(next)
}

/// Pixels between a thumbnail's top edge and its title label.
pub(crate) const EXPOSE_LABEL_TOP_INSET: f32 = 6.0;

/// Title rectangle centred on the thumbnail and inset from its top edge.
/// The rectangle follows the in-flight thumbnail geometry and is clipped to
/// its pixels, so a flying-in cell cannot paint its name off the tile.
#[must_use]
pub(crate) fn expose_label_rect(
    thumb_x: f32,
    thumb_y: f32,
    thumb_w: f32,
    thumb_h: f32,
    text_w: f32,
    text_h: f32,
) -> Option<[f32; 4]> {
    let finite = [thumb_x, thumb_y, thumb_w, thumb_h, text_w, text_h]
        .into_iter()
        .all(f32::is_finite);
    if !finite || thumb_w <= 0.0 || thumb_h <= 0.0 {
        return None;
    }
    let inset = if thumb_h.is_finite() && thumb_h > 0.0 && thumb_h < 8.0 * EXPOSE_LABEL_TOP_INSET {
        EXPOSE_LABEL_TOP_INSET
            .min(thumb_h * 0.12)
            .max(1.0)
            .min(thumb_h)
    } else {
        EXPOSE_LABEL_TOP_INSET.min(thumb_h.max(0.0))
    };
    let w = text_w.max(0.0).min(thumb_w);
    let x = if text_w > thumb_w {
        thumb_x
    } else {
        thumb_x + (thumb_w - w) * 0.5
    };
    let y = thumb_y + inset;
    let h = text_h.max(0.0).min((thumb_y + thumb_h - y).max(0.0));
    Some([x, y, w, h])
}

/// How far the exposé hover-brightened title ink mixes toward white.
///
/// The label texture bakes the theme's `title_ink` in at raster time and the
/// text shader clamps its opacity to `1.0`, so once the exposé fade has
/// arrived no uniform can push the drawn label brighter — the hover cue's
/// brighter copy is a second texture rasterised with this ink instead.
pub(crate) const EXPOSE_TITLE_HOVER_BRIGHTEN: f32 = 0.35;

/// The ink an exposé title's hover-brightened copy is rasterised with: the
/// theme ink's RGB mixed toward white by [`EXPOSE_TITLE_HOVER_BRIGHTEN`],
/// alpha untouched (the overlay's fade owns opacity). Mixing toward white —
/// rather than scaling the channels — lifts a dark light-theme ink as surely
/// as a pale dark-theme one, and white is a fixed point so re-applying can
/// never overshoot.
pub(crate) fn brightened_title_ink(ink: [u8; 4]) -> [u8; 4] {
    let brighten = |channel: u8| {
        channel + ((255 - channel) as f32 * EXPOSE_TITLE_HOVER_BRIGHTEN).round() as u8
    };
    [brighten(ink[0]), brighten(ink[1]), brighten(ink[2]), ink[3]]
}

/// Small per-motion payload. Indices always refer to the published
/// Exposé grid and shelf. Client and monitor identities stay with the WM.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TransferCue {
    pub source: usize,
    pub target: Option<usize>,
    pub pointer: Option<[f32; 2]>,
}

/// The shelf miniatures, large cells and pointer proxy all sample the
/// same live textures. A faint original stays behind as a visual anchor.
/// Only the original cells participate in window hit testing.
pub(crate) fn paint_order<'a, Id>(
    entries: &'a [ExposeEntry<Id>],
    cue: Option<TransferCue>,
    shelf: Option<&'a shelf::Shelf>,
    screen: [f32; 2],
) -> impl Iterator<Item = (usize, Option<[f32; 4]>)> + 'a {
    let live = shelf
        .into_iter()
        .flat_map(|s| s.live.iter())
        .filter(|(i, _)| *i < entries.len())
        .map(|&(i, rect)| (i, Some(rect)));
    let proxy = cue.and_then(|c| {
        let entry = entries.get(c.source)?;
        let rect = transfer_rect(entry, c.source, cue, shelf, screen)?;
        Some((c.source, Some(rect)))
    });
    live.chain((0..entries.len()).map(|i| (i, None)))
        .chain(proxy)
}

pub(crate) fn transfer_rect<Id>(
    entry: &ExposeEntry<Id>,
    index: usize,
    cue: Option<TransferCue>,
    shelf: Option<&shelf::Shelf>,
    screen: [f32; 2],
) -> Option<[f32; 4]> {
    let cue = cue.filter(|c| c.source == index)?;
    let shelf = shelf?;
    let frame = if let Some(cell) = cue.target.and_then(|i| shelf.geometry.cells.get(i)) {
        cell.frame
    } else {
        let [x, y] = cue.pointer?;
        let w = (entry.target_w * 0.6).clamp(80., 210.).min(screen[0]);
        let h = (entry.target_h * 0.6).clamp(52., 138.).min(screen[1]);
        [
            (x - w * 0.5).clamp(0., (screen[0] - w).max(0.)),
            (y - h - 12.).clamp(0., (screen[1] - h).max(0.)),
            w,
            h,
        ]
    };
    super::system_ui_panel::letterbox(frame, entry.target_w, entry.target_h)
}

/// Preserve surviving windows' in-flight positions across a move or a
/// close. A reduced-motion frame starts at its final geometry.
pub(crate) fn rebuild<Id: Copy + Eq + std::hash::Hash>(
    screen: [f32; 2],
    gap: f32,
    windows: Vec<(Id, i32, i32, u32, u32, String)>,
    previous: &[ExposeEntry<Id>],
    shelf: Option<&shelf::Shelf>,
    motion: bool,
) -> Vec<ExposeEntry<Id>> {
    let [w, h] = screen;
    let top = shelf.map_or(h, |s| s.geometry.panel[1].clamp(h * 0.25, h));
    let config = crate::config::CONFIG.load();
    let font = crate::backend::compositor_font::ui_font_pixel_size(config.system_ui_font());
    let header = search::header_height(h, font).min((top - 1.).max(0.));
    let mut entries = layout(
        w,
        (top - header).max(1.),
        expose_grid_cols(windows.len(), w, h),
        gap,
        windows,
    );
    for entry in &mut entries {
        entry.target_y += header;
    }
    let old: std::collections::HashMap<_, _> = previous.iter().map(|e| (e.id, e)).collect();
    for entry in &mut entries {
        let rect = if !motion {
            [
                entry.target_x,
                entry.target_y,
                entry.target_w,
                entry.target_h,
            ]
        } else if let Some(e) = old.get(&entry.id) {
            [e.current_x, e.current_y, e.current_w, e.current_h]
        } else {
            continue;
        };
        [
            entry.current_x,
            entry.current_y,
            entry.current_w,
            entry.current_h,
        ] = rect;
    }
    entries
}

pub(crate) fn hit<Id: Copy>(entries: &[ExposeEntry<Id>], x: f32, y: f32) -> Option<Id> {
    entries
        .iter()
        .rev()
        .find(|entry| {
            let thumb = [
                entry.current_x,
                entry.current_y,
                entry.current_w,
                entry.current_h,
            ];
            let contains =
                |[left, top, w, h]: [f32; 4]| x >= left && x < left + w && y >= top && y < top + h;
            contains(thumb) || entry.caption(thumb, entry.label_size).is_some_and(contains)
        })
        .map(|entry| entry.id)
}

/// Compute Expose/Mission Control targets for a set of window rectangles.
///
/// Takes the windows by value so each entry can own its title without a
/// second allocation per window.
pub fn build_expose_entries<Id: Copy>(
    screen_w: f32,
    screen_h: f32,
    gap: f32,
    windows: Vec<(Id, i32, i32, u32, u32, String)>,
) -> Vec<ExposeEntry<Id>> {
    layout(
        screen_w,
        screen_h,
        expose_grid_cols(windows.len(), screen_w, screen_h),
        gap,
        windows,
    )
}

fn layout<Id: Copy>(
    screen_w: f32,
    screen_h: f32,
    cols: u32,
    gap: f32,
    windows: Vec<(Id, i32, i32, u32, u32, String)>,
) -> Vec<ExposeEntry<Id>> {
    let n = windows.len();
    if n == 0 {
        return Vec::new();
    }

    let screen_w = if screen_w.is_finite() {
        screen_w.max(1.0)
    } else {
        1.0
    };
    let screen_h = if screen_h.is_finite() {
        screen_h.max(1.0)
    } else {
        1.0
    };
    let rows = (n as u32).div_ceil(cols).max(1);

    // Leave at least one pixel for every row and column. A configured gap is
    // user input and may be much larger than a small output; allowing it to
    // consume the whole grid produces negative thumbnails and reversed hit
    // boxes on both compositors.
    let requested_gap = if gap.is_finite() { gap.max(0.0) } else { 0.0 };
    let max_gap_w = ((screen_w - cols as f32) / (cols as f32 + 1.0)).max(0.0);
    let max_gap_h = ((screen_h - rows as f32) / (rows as f32 + 1.0)).max(0.0);
    let gap = requested_gap.min(max_gap_w.min(max_gap_h));
    let cell_w = ((screen_w - gap * (cols as f32 + 1.0)) / cols as f32).max(1.0);
    let cell_h = ((screen_h - gap * (rows as f32 + 1.0)) / rows as f32).max(1.0);

    windows
        .into_iter()
        .enumerate()
        .map(|(i, (id, x, y, w, h, title))| {
            let col = i as u32 % cols;
            let row = i as u32 / cols;

            let cell_x = gap + col as f32 * (cell_w + gap);
            let cell_y = gap + row as f32 * (cell_h + gap);

            let win_aspect = w as f32 / h.max(1) as f32;
            let cell_aspect = cell_w / cell_h.max(1.0);
            let (tw, th) = if win_aspect > cell_aspect {
                (cell_w, cell_w / win_aspect)
            } else {
                (cell_h * win_aspect, cell_h)
            };
            let tx = cell_x + (cell_w - tw) * 0.5;
            let ty = cell_y + (cell_h - th) * 0.5;

            let title = {
                let trimmed = title.trim();
                if trimmed.is_empty() {
                    "Untitled".to_string()
                } else {
                    title
                }
            };
            ExposeEntry {
                cell_width: cell_w,
                label_size: [0.; 2],
                id,
                title,
                orig_x: x as f32,
                orig_y: y as f32,
                orig_w: w as f32,
                orig_h: h as f32,
                target_x: tx,
                target_y: ty,
                target_w: tw,
                target_h: th,
                current_x: x as f32,
                current_y: y as f32,
                current_w: w as f32,
                current_h: h as f32,
                is_hovered: false,
            }
        })
        .collect()
}

pub fn tick_expose_entries<Id>(
    entries: &mut Vec<ExposeEntry<Id>>,
    active: bool,
    opacity: &mut f32,
    dt: f32,
) -> ExposeTickResult {
    if entries.is_empty() {
        return ExposeTickResult {
            keep_animating: false,
            clear_entries: false,
        };
    }

    let ease_speed = 12.0_f32;
    let t = 1.0 - (-ease_speed * dt).exp();
    let mut any_moving = false;

    if active {
        *opacity = (*opacity + dt * 4.0).min(1.0);
        if *opacity < 1.0 {
            any_moving = true;
        }

        for entry in entries.iter_mut() {
            any_moving |= tick_entry_towards(
                entry,
                entry.target_x,
                entry.target_y,
                entry.target_w,
                entry.target_h,
                t,
            );
        }
    } else {
        for entry in entries.iter_mut() {
            any_moving |= tick_entry_towards(
                entry,
                entry.orig_x,
                entry.orig_y,
                entry.orig_w,
                entry.orig_h,
                t,
            );
        }

        let fade_speed = if any_moving { 8.0 } else { 20.0 };
        *opacity = (*opacity - dt * fade_speed).max(0.0);
        if *opacity > 0.0 {
            any_moving = true;
        }

        if *opacity <= 0.0 && !any_moving {
            return ExposeTickResult {
                keep_animating: false,
                clear_entries: true,
            };
        }
    }

    ExposeTickResult {
        keep_animating: any_moving || (*opacity > 0.0 && *opacity < 1.0),
        clear_entries: false,
    }
}

fn tick_entry_towards<Id>(
    entry: &mut ExposeEntry<Id>,
    target_x: f32,
    target_y: f32,
    target_w: f32,
    target_h: f32,
    t: f32,
) -> bool {
    let dx = target_x - entry.current_x;
    let dy = target_y - entry.current_y;
    let dw = target_w - entry.current_w;
    let dh = target_h - entry.current_h;

    if dx.abs() > 0.5 || dy.abs() > 0.5 || dw.abs() > 0.5 || dh.abs() > 0.5 {
        entry.current_x += dx * t;
        entry.current_y += dy * t;
        entry.current_w += dw * t;
        entry.current_h += dh * t;
        true
    } else {
        entry.current_x = target_x;
        entry.current_y = target_y;
        entry.current_w = target_w;
        entry.current_h = target_h;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expose_reflows_survivors_without_restarting_the_fly_in() {
        let windows = vec![
            (10, 60, 30, 400, 300, "A".into()),
            (20, 300, 100, 300, 200, "B".into()),
        ];
        let first = rebuild([1280., 800.], 20., windows.clone(), &[], None, false);
        let remaining = vec![windows[1].clone()];
        let live = rebuild([1280., 800.], 20., remaining.clone(), &first, None, true);
        assert_eq!(live[0].current_x, first[1].target_x);
        assert_ne!(live[0].current_x, live[0].target_x);
        let reduced = rebuild([1280., 800.], 20., remaining, &first, None, false);
        assert_eq!(reduced[0].current_x, reduced[0].target_x);
        assert_eq!(reduced[0].current_h, reduced[0].target_h);
        assert_eq!(
            hit(
                &reduced,
                reduced[0].target_x + reduced[0].target_w,
                reduced[0].target_y
            ),
            None
        );
    }

    #[test]
    fn expose_layout_preserves_aspect_and_count() {
        let windows = vec![
            (1u32, 10, 20, 800, 400, "one".to_string()),
            (2, 50, 60, 300, 600, "two".to_string()),
        ];
        let entries = build_expose_entries(1920.0, 1080.0, 20.0, windows);

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, 1);
        assert_eq!(entries[0].title, "one");
        assert_eq!(entries[0].orig_x, 10.0);
        assert_eq!(entries[0].orig_y, 20.0);
        assert!(entries[0].target_w > entries[0].target_h);
        assert!(entries[1].target_h > entries[1].target_w);
    }

    #[test]
    fn expose_layout_is_id_type_agnostic() {
        let windows = vec![(u64::MAX, 0, 0, 640, 480, String::new())];
        let entries = build_expose_entries(1920.0, 1080.0, 20.0, windows);
        assert_eq!(entries[0].id, u64::MAX);
        assert_eq!(entries[0].title, "Untitled");
    }

    #[test]
    fn expose_layout_clamps_extreme_gap_before_cells_can_invert() {
        let windows = vec![(1u32, 0, 0, 640, 480, "t".to_string())];
        for gap in [512.0, f32::INFINITY, f32::NAN, -20.0] {
            let entries = build_expose_entries(1280.0, 720.0, gap, windows.clone());
            let entry = &entries[0];
            assert!(entry.target_x.is_finite() && entry.target_y.is_finite());
            assert!(entry.target_w.is_finite() && entry.target_w >= 1.0);
            assert!(entry.target_h.is_finite() && entry.target_h >= 1.0);
            assert!(entry.target_x >= 0.0 && entry.target_y >= 0.0);
            assert!(entry.target_x + entry.target_w <= 1280.0);
            assert!(entry.target_y + entry.target_h <= 720.0);
        }
    }

    #[test]
    fn portrait_caption_uses_only_its_own_column_and_the_painted_text_is_clickable() {
        let windows = (0..5)
            .map(|i| (i, 0, 0, 55, 330, "Project Notes".into()))
            .collect();
        let mut entries = rebuild([380., 650.], 20., windows, &[], None, false);
        let first = &mut entries[0];
        let label = [first.title_budget() as f32, 26.];
        assert!(label[0] > first.current_w);
        let thumb = [
            first.current_x,
            first.current_y,
            first.current_w,
            first.current_h,
        ];
        let [left, top, width, _] = first.caption(thumb, label).unwrap();
        assert!(left >= 0. && left + width <= 190.);
        assert!(left + 1. < thumb[0]);
        assert_eq!(hit(&entries, left + 1., top + 1.), None);
        entries[0].label_size = label;
        assert_eq!(hit(&entries, left + 1., top + 1.), Some(0));
        assert_eq!(hit(&entries, left + 1., top + 28.), None);
    }

    #[test]
    fn expose_label_rect_centres_and_insets_inside_the_top_edge() {
        let [x, y, _, _] =
            expose_label_rect(100.0, 40.0, 300.0, 100.0, 120.0, 1.0).expect("label fits");
        assert_eq!(x, 100.0 + (300.0 - 120.0) * 0.5);
        assert_eq!(y, 40.0 + EXPOSE_LABEL_TOP_INSET);
    }

    #[test]
    fn expose_label_rect_clips_while_the_cell_is_still_narrow() {
        let [x, y, _, _] =
            expose_label_rect(10.0, 20.0, 50.0, 100.0, 200.0, 1.0).expect("name stays visible");
        assert_eq!(x, 10.0);
        assert_eq!(y, 20.0 + EXPOSE_LABEL_TOP_INSET);
        assert!(expose_label_rect(0.0, 0.0, 61.0, 100.0, 60.0, 1.0).is_some());
        let [lx, ly, lw, lh] =
            expose_label_rect(10.0, 20.0, 40.0, 8.0, 200.0, 20.0).expect("clipped");
        assert_eq!(lx, 10.0);
        assert_eq!(ly, 21.0);
        assert!(lw <= 40.0);
        assert!(lh <= 8.0);
        assert!(ly + lh <= 20.0 + 8.0 + 0.01);
    }

    #[test]
    fn expose_label_rect_rejects_non_finite_geometry() {
        assert_eq!(
            expose_label_rect(f32::NAN, 0.0, 100.0, 100.0, 50.0, 1.0),
            None
        );
        assert_eq!(
            expose_label_rect(0.0, 0.0, f32::INFINITY, 100.0, 50.0, 1.0),
            None
        );
        assert_eq!(
            expose_label_rect(0.0, 0.0, 100.0, 100.0, f32::NAN, 1.0),
            None
        );
    }

    #[test]
    fn brightened_title_ink_mixes_rgb_toward_white_by_the_pinned_factor() {
        // 0.35 of each channel's distance to white, rounded.
        assert_eq!(
            brightened_title_ink([100, 150, 200, 77]),
            [154, 187, 219, 77]
        );
        // A dark light-theme ink (GLASS's `title_ink`) lifts by the same
        // rule...
        assert_eq!(
            brightened_title_ink([22, 26, 34, 255]),
            [104, 106, 111, 255]
        );
        // ...and a pale dark-theme ink (the default `title_ink`) still has
        // headroom left to lift into.
        assert_eq!(
            brightened_title_ink([214, 228, 255, 255]),
            [228, 237, 255, 255]
        );
    }

    #[test]
    fn brightened_title_ink_preserves_alpha_and_is_idempotent_at_white() {
        // Alpha passes through untouched — the overlay fade owns opacity.
        assert_eq!(brightened_title_ink([0, 0, 0, 200]), [89, 89, 89, 200]);
        // White is the fixed point: re-applying never overshoots.
        assert_eq!(
            brightened_title_ink([255, 255, 255, 128]),
            [255, 255, 255, 128]
        );
        // The mix is a lift or a no-op on every channel, never a dim.
        for ink in [[9, 240, 128, 255], [255, 0, 64, 3]] {
            let bright = brightened_title_ink(ink);
            for channel in 0..3 {
                assert!(bright[channel] >= ink[channel]);
            }
        }
    }

    #[test]
    fn expose_move_with_no_selection_starts_at_first_entry() {
        for dir in [
            ExposeNavDirection::Left,
            ExposeNavDirection::Right,
            ExposeNavDirection::Up,
            ExposeNavDirection::Down,
        ] {
            assert_eq!(move_expose_selection(None, dir, 5, 2), Some(0));
        }
        assert_eq!(
            move_expose_selection(None, ExposeNavDirection::Right, 0, 3),
            None
        );
    }

    #[test]
    fn expose_move_left_right_clamps_at_row_edges() {
        // cols=2, len=5: grid is `0 1 / 2 3 / 4`.
        assert_eq!(
            move_expose_selection(Some(0), ExposeNavDirection::Left, 5, 2),
            Some(0)
        );
        assert_eq!(
            move_expose_selection(Some(2), ExposeNavDirection::Left, 5, 2),
            Some(2)
        );
        assert_eq!(
            move_expose_selection(Some(1), ExposeNavDirection::Left, 5, 2),
            Some(0)
        );
        assert_eq!(
            move_expose_selection(Some(0), ExposeNavDirection::Right, 5, 2),
            Some(1)
        );
        // Last column of a row stops instead of wrapping to the next row.
        assert_eq!(
            move_expose_selection(Some(1), ExposeNavDirection::Right, 5, 2),
            Some(1)
        );
        assert_eq!(
            move_expose_selection(Some(3), ExposeNavDirection::Right, 5, 2),
            Some(3)
        );
        // Right from the final entry never leaves the grid.
        assert_eq!(
            move_expose_selection(Some(4), ExposeNavDirection::Right, 5, 2),
            Some(4)
        );
    }

    #[test]
    fn expose_move_up_down_clamps_at_grid_edges() {
        // cols=2, len=5: grid is `0 1 / 2 3 / 4`.
        assert_eq!(
            move_expose_selection(Some(1), ExposeNavDirection::Up, 5, 2),
            Some(1)
        );
        assert_eq!(
            move_expose_selection(Some(3), ExposeNavDirection::Up, 5, 2),
            Some(1)
        );
        assert_eq!(
            move_expose_selection(Some(2), ExposeNavDirection::Down, 5, 2),
            Some(4)
        );
        // The short last row has no cell under 3 or 4, so Down stays put.
        assert_eq!(
            move_expose_selection(Some(3), ExposeNavDirection::Down, 5, 2),
            Some(3)
        );
        assert_eq!(
            move_expose_selection(Some(4), ExposeNavDirection::Down, 5, 2),
            Some(4)
        );
    }

    #[test]
    fn expose_move_single_entry_stays_put() {
        for dir in [
            ExposeNavDirection::Left,
            ExposeNavDirection::Right,
            ExposeNavDirection::Up,
            ExposeNavDirection::Down,
        ] {
            assert_eq!(move_expose_selection(Some(0), dir, 1, 1), Some(0));
        }
    }

    #[test]
    fn expose_move_treats_zero_cols_as_one_column() {
        assert_eq!(
            move_expose_selection(Some(0), ExposeNavDirection::Down, 3, 0),
            Some(1)
        );
        assert_eq!(
            move_expose_selection(Some(1), ExposeNavDirection::Right, 3, 0),
            Some(1)
        );
    }

    #[test]
    fn expose_grid_cols_matches_build_layout() {
        for (n, screen_w, screen_h) in [
            (1usize, 1920.0f32, 1080.0f32),
            (2, 1920.0, 1080.0),
            (2, 400.0, 570.0),
            (3, 1920.0, 1080.0),
            (5, 1920.0, 1080.0),
            (7, 1080.0, 1920.0),
            (11, 3440.0, 1440.0),
        ] {
            // Identical windows keep every cell of a row/column at the same
            // target coordinate, so the grid shape is readable off the targets.
            let windows: Vec<(u32, i32, i32, u32, u32, String)> = (0..n)
                .map(|i| (i as u32, 0, 0, 100, 100, String::new()))
                .collect();
            let entries = build_expose_entries(screen_w, screen_h, 20.0, windows);
            let cols = expose_grid_cols(n, screen_w, screen_h);

            let first_row = entries
                .iter()
                .filter(|entry| entry.target_y == entries[0].target_y)
                .count();
            assert_eq!(first_row as u32, cols.min(n as u32));

            let mut row_ys: Vec<f32> = entries.iter().map(|entry| entry.target_y).collect();
            row_ys.sort_by(f32::total_cmp);
            row_ys.dedup();
            assert_eq!(row_ys.len() as u32, (n as u32).div_ceil(cols));

            // Vertical moves stay in the column: entry i and i±cols share target_x.
            if n > cols as usize {
                let down = move_expose_selection(Some(0), ExposeNavDirection::Down, n, cols)
                    .expect("non-empty grid keeps a selection");
                assert_eq!(entries[0].target_x, entries[down].target_x);
            }
        }
    }

    #[test]
    fn expose_grid_never_has_more_columns_than_windows() {
        // Wide outputs used to ask for spare columns: one window on 16:9 got
        // two, and three windows across two side-by-side 1080p monitors got
        // four, leaving an empty strip on the right.
        for (n, screen_w, screen_h) in [
            (0usize, 1920.0f32, 1080.0f32),
            (1, 1920.0, 1080.0),
            (2, 3840.0, 1080.0),
            (3, 3840.0, 1080.0),
            (4, 5760.0, 1080.0),
        ] {
            let cols = expose_grid_cols(n, screen_w, screen_h);
            assert_eq!(cols, (n as u32).max(1), "{n} on {screen_w}x{screen_h}");
        }
        // Enough windows still get the aspect-driven shape.
        assert_eq!(expose_grid_cols(5, 1920.0, 1080.0), 3);
    }

    #[test]
    fn expose_single_window_is_centred_on_the_output() {
        let windows = vec![(1u32, 0, 0, 1920, 1080, String::new())];
        let entries = build_expose_entries(1920.0, 1080.0, 20.0, windows);
        let entry = &entries[0];
        let centre_x = entry.target_x + entry.target_w * 0.5;
        assert!((centre_x - 960.0).abs() < 1.0, "centre x {centre_x}");

        // A full row spans the output symmetrically on a wide screen too.
        let windows: Vec<(u32, i32, i32, u32, u32, String)> = (0..3)
            .map(|i| (i, 0, 0, 1920, 1080, String::new()))
            .collect();
        let entries = build_expose_entries(3840.0, 1080.0, 20.0, windows);
        let left = entries[0].target_x;
        let right = entries[2].target_x + entries[2].target_w;
        assert!((left - (3840.0 - right)).abs() < 1.0, "{left} .. {right}");
    }

    #[test]
    fn expose_tick_moves_towards_target_and_fades_in() {
        let windows = vec![(1u32, 0, 0, 800, 400, "t".to_string())];
        let mut entries = build_expose_entries(1920.0, 1080.0, 20.0, windows);
        let mut opacity = 0.0;

        let result = tick_expose_entries(&mut entries, true, &mut opacity, 1.0 / 60.0);

        assert!(result.keep_animating);
        assert!(!result.clear_entries);
        assert!(opacity > 0.0);
        assert!(entries[0].current_x > 0.0 || entries[0].current_y > 0.0);
    }

    #[test]
    fn expose_tick_requests_clear_after_fade_out_finishes() {
        let mut entries = vec![ExposeEntry {
            cell_width: 0.,
            label_size: [0.; 2],
            id: 1u32,
            title: String::new(),
            orig_x: 0.0,
            orig_y: 0.0,
            orig_w: 100.0,
            orig_h: 100.0,
            target_x: 0.0,
            target_y: 0.0,
            target_w: 100.0,
            target_h: 100.0,
            current_x: 0.0,
            current_y: 0.0,
            current_w: 100.0,
            current_h: 100.0,
            is_hovered: false,
        }];
        let mut opacity = 0.01;

        let result = tick_expose_entries(&mut entries, false, &mut opacity, 1.0 / 60.0);

        assert!(!result.keep_animating);
        assert!(result.clear_entries);
    }

    #[test]
    fn expose_fade_out_accelerates_once_geometry_converges() {
        // Entry still far from its origin: slow fade while windows fly back.
        let mut moving = vec![ExposeEntry {
            cell_width: 0.,
            label_size: [0.; 2],
            id: 7u32,
            title: "seven".to_string(),
            orig_x: 0.0,
            orig_y: 0.0,
            orig_w: 100.0,
            orig_h: 100.0,
            target_x: 500.0,
            target_y: 500.0,
            target_w: 200.0,
            target_h: 200.0,
            current_x: 500.0,
            current_y: 500.0,
            current_w: 200.0,
            current_h: 200.0,
            is_hovered: false,
        }];
        let mut slow_opacity = 1.0;
        tick_expose_entries(&mut moving, false, &mut slow_opacity, 1.0 / 60.0);

        let mut settled = vec![ExposeEntry {
            cell_width: 0.,
            label_size: [0.; 2],
            id: 7u32,
            title: "seven".to_string(),
            orig_x: 0.0,
            orig_y: 0.0,
            orig_w: 100.0,
            orig_h: 100.0,
            target_x: 500.0,
            target_y: 500.0,
            target_w: 200.0,
            target_h: 200.0,
            current_x: 0.0,
            current_y: 0.0,
            current_w: 100.0,
            current_h: 100.0,
            is_hovered: false,
        }];
        let mut fast_opacity = 1.0;
        tick_expose_entries(&mut settled, false, &mut fast_opacity, 1.0 / 60.0);

        assert!(
            fast_opacity < slow_opacity,
            "settled geometry should fade faster ({fast_opacity} vs {slow_opacity})"
        );
    }

    #[test]
    fn empty_titles_still_get_a_readable_placeholder() {
        let windows = vec![
            (1u32, 0, 0, 100, 100, String::new()),
            (2u32, 0, 0, 100, 100, "   ".to_string()),
            (3u32, 0, 0, 100, 100, "Firefox".to_string()),
        ];
        let entries = build_expose_entries(1920.0, 1080.0, 20.0, windows);
        assert_eq!(entries[0].title, "Untitled");
        assert_eq!(entries[1].title, "Untitled");
        assert_eq!(entries[2].title, "Firefox");
    }
}
