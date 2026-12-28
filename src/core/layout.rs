// src/core/layout.rs
use super::types::Rect;
use std::borrow::Borrow;
use std::sync::LazyLock;
use xbar_core::LayoutId;
use xbar_core::display::{
    CANONICAL_LAYOUTS, CanonicalLayout, canonical_layout, canonical_layout_by_name,
};

// 用于布局计算的客户端信息
#[derive(Clone, Copy)]
pub struct LayoutClient<K> {
    pub key: K,        // ClientKey, 用于标识
    pub factor: f32,   // client_fact
    pub border_w: i32, // border width
}

pub struct LayoutParams {
    pub screen_area: Rect,
    pub n_master: u32,
    pub m_fact: f32,
    pub gap: i32,
}

pub struct ScrollingParams {
    pub screen_area: Rect,
    pub column_width_ratio: f32, // 列宽占屏幕比例 (来自 m_fact)
    pub column_width_factors: Vec<f32>,
    pub gap: i32,
    pub viewport_x: f32, // 当前视口偏移
}

// 通用布局结果
pub struct LayoutResult<K> {
    pub key: K,
    pub rect: Rect,
}

fn bounded_gap(screen_area: Rect, gap: i32) -> i32 {
    let shortest_side = screen_area.w.max(0).min(screen_area.h.max(0));
    gap.clamp(0, shortest_side / 2)
}

fn usable_area(screen_area: Rect, gap: i32) -> Rect {
    let gap = bounded_gap(screen_area, gap);
    let inset = gap.saturating_mul(2);
    Rect::new(
        screen_area.x.saturating_add(gap),
        screen_area.y.saturating_add(gap),
        screen_area.w.saturating_sub(inset).max(1),
        screen_area.h.saturating_sub(inset).max(1),
    )
}

fn client_rect(x: i32, y: i32, w: i32, h: i32, border_w: i32) -> Rect {
    let border2 = border_w.max(0).saturating_mul(2);
    Rect::new(
        x,
        y,
        w.saturating_sub(border2).max(1),
        h.saturating_sub(border2).max(1),
    )
}

fn choose_grid_dimensions(n: usize, area: Rect) -> (i32, i32) {
    if n <= 1 {
        return (1, 1);
    }

    // Each cell needs at least one pixel. On very small outputs the aspect
    // score alone can choose a zero-width column or a zero-height row.
    let first = n.div_ceil(area.h as usize);
    let last = n.min(area.w as usize);
    if first > last {
        // More clients than pixels. Excess rows share the bottom edge.
        return (area.w, area.h);
    }

    let target_aspect = ((area.w as f32 / area.h as f32).sqrt()).clamp(1.0, 1.8);
    let mut best = (1, 1);
    let mut best_score = f32::MAX;
    for cols in first..=last {
        let rows = n.div_ceil(cols);
        let cell_aspect = (area.w as f32 / cols as f32) / (area.h as f32 / rows as f32);
        // As columns increase the cell aspect can only decrease. Once its
        // deficit alone reaches our best score, no later grid can win.
        if target_aspect - cell_aspect >= best_score {
            break;
        }
        let empty_cells = cols * rows - n;
        let score = (cell_aspect - target_aspect).abs() + empty_cells as f32 * 0.15;
        if score < best_score {
            best = (cols as i32, rows as i32);
            best_score = score;
        }
    }
    best
}

// Keep one content pixel per client where the extent permits it. Outer gaps
// and the separation between master and stack areas are intentionally separate.
fn fitting_inner_gap(extent: i32, count: usize, requested: i32) -> i32 {
    if count <= 1 {
        return 0;
    }
    let Ok(count) = i32::try_from(count) else {
        return 0;
    };
    let spare = extent.saturating_sub(count).max(0);
    requested.max(0).min(spare / (count - 1))
}

// Keep both edges of a master/stack pair flush with the usable area.
// Callers position the stack from the far edge, so a single remaining
// pixel can safely be shared without moving either client outside.
fn split_master_stack(extent: i32, gap: i32, ratio: f32) -> (i32, i32) {
    if extent <= 1 {
        return (1, 1);
    }
    let content = extent - fitting_inner_gap(extent, 2, gap);
    let master = ((content as f32 * ratio) as i32).clamp(1, content - 1);
    (master, content - master)
}

fn distribute_length(
    total: i32,
    gap: i32,
    used: i32,
    index: i32,
    count: i32,
    factor: f32,
    remaining_factor: f32,
) -> i32 {
    let inner_gaps = count.saturating_sub(1).max(0).saturating_mul(gap.max(0));
    let available = total.saturating_sub(inner_gaps).max(1);
    let remaining = available.saturating_sub(used).max(1);
    let later_count = count.saturating_sub(index).saturating_sub(1).max(0);
    // The final client owns the remainder. Repeated subtraction of fractional
    // factors can leave remaining_factor slightly above its actual factor;
    // another proportional truncation would then leave a visible pixel hole.
    if later_count == 0 {
        return remaining;
    }
    let maximum = remaining.saturating_sub(later_count).max(1);
    let proportional = if remaining_factor > 0.001 {
        (remaining as f32 * (factor.max(0.0) / remaining_factor)) as i32
    } else {
        remaining / count.saturating_sub(index).max(1)
    };
    proportional.clamp(1, maximum)
}

// A row and a column divide the same one-dimensional span. Borrowed
// iterators also let alternating side columns skip clients without copying
// either half into a temporary vector.
fn factor_segments<K>(
    clients: impl ExactSizeIterator<Item = LayoutClient<K>> + Clone,
    extent: i32,
    gap: i32,
) -> impl Iterator<Item = (LayoutClient<K>, i32, i32)> {
    let count = clients.len() as i32;
    let gap = fitting_inner_gap(extent, clients.len(), gap);
    // A singleton always receives the entire span. Avoid resolving a live
    // scrolling key twice in the common one-window-per-column case.
    let mut remaining_factor: f32 = if count > 1 {
        clients.clone().map(|c| c.factor.max(0.0)).sum()
    } else {
        0.0
    };
    let mut used = 0;
    clients.enumerate().map(move |(i, c)| {
        let length = distribute_length(
            extent,
            gap,
            used,
            i as i32,
            count,
            c.factor,
            remaining_factor,
        );
        // More clients than pixels: share the last pixel instead of
        // walking off the edge of this output and into its neighbour.
        let offset = (used + i as i32 * gap).min(extent - 1);
        used += length;
        remaining_factor -= c.factor.max(0.0);
        (c, offset, length)
    })
}

fn push_factor_row<K: Copy>(
    results: &mut Vec<LayoutResult<K>>,
    clients: &[LayoutClient<K>],
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    gap: i32,
) {
    for (c, offset, cw) in factor_segments(clients.iter().copied(), w, gap) {
        results.push(LayoutResult {
            key: c.key,
            rect: client_rect(x.saturating_add(offset), y, cw, h, c.border_w),
        });
    }
}

fn push_factor_column<K: Copy, C: Borrow<LayoutClient<K>>>(
    results: &mut Vec<LayoutResult<K>>,
    clients: impl IntoIterator<Item = C, IntoIter: ExactSizeIterator + Clone>,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    gap: i32,
) {
    let clients = clients.into_iter().map(|c| *c.borrow());
    for (c, offset, ch) in factor_segments(clients, h, gap) {
        results.push(LayoutResult {
            key: c.key,
            rect: client_rect(x, y.saturating_add(offset), w, ch, c.border_w),
        });
    }
}

fn push_deck_previews<K: Copy>(
    results: &mut Vec<LayoutResult<K>>,
    clients: &[LayoutClient<K>],
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    gap: i32,
) {
    let preview_step = gap.clamp(6, 16);
    let maximum_offset = w.min(h).saturating_sub(1).max(0);
    for (i, c) in clients.iter().enumerate() {
        let preview_offset = (i.min(5) as i32 * preview_step).min(maximum_offset);
        results.push(LayoutResult {
            key: c.key,
            rect: client_rect(
                x.saturating_add(preview_offset),
                y.saturating_add(preview_offset),
                w - preview_offset,
                h - preview_offset,
                c.border_w,
            ),
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutEnum(pub &'static str);

impl LayoutEnum {
    pub const TILE: Self = Self("tile");
    pub const FLOAT: Self = Self("float");
    pub const MONOCLE: Self = Self("monocle");
    pub const FIBONACCI: Self = Self("fibonacci");
    pub const CENTERED_MASTER: Self = Self("centeredmaster");
    pub const BSTACK: Self = Self("bstack");
    pub const GRID: Self = Self("grid");
    pub const DECK: Self = Self("deck");
    pub const THREE_COL: Self = Self("threecol");
    pub const TATAMI: Self = Self("tatami");
    pub const FULLSCREEN: Self = Self("fullscreen");
    pub const SCROLLING: Self = Self("scrolling");
    pub const VSTACK: Self = Self("vstack");
    pub const ANY: Self = Self("");

    /// The row this layout occupies in the shared protocol catalog, if any.
    /// `LayoutEnum::ANY` and any name outside the catalog have none.
    fn canonical(&self) -> Option<&'static CanonicalLayout> {
        canonical_layout_by_name(self.0)
    }

    pub fn symbol(&self) -> &str {
        self.canonical().map_or("", |layout| layout.symbol)
    }

    /// Identifier this layout travels under on the status-bar protocol. A
    /// layout outside the catalog has no wire representation and reports
    /// `None` rather than a plausible-looking zero.
    pub fn protocol_id(&self) -> Option<u32> {
        self.canonical().map(|layout| layout.id.0)
    }

    pub fn is_tile(&self) -> bool {
        matches!(
            self.0,
            "tile"
                | "fibonacci"
                | "centeredmaster"
                | "bstack"
                | "grid"
                | "deck"
                | "threecol"
                | "tatami"
                | "fullscreen"
                | "scrolling"
                | "vstack"
        )
    }
    pub fn is_float(&self) -> bool {
        self.0 == "float"
    }
    pub fn is_monocle(&self) -> bool {
        self.0 == "monocle" || self.0 == "fullscreen"
    }

    pub fn is_fullscreen_layout(&self) -> bool {
        self.0 == "fullscreen"
    }

    /// 所有布局的循环顺序 — the shared catalog's own order, so the cycle, the
    /// picker's film strip and every status bar's layout menu offer exactly
    /// the same layouts without three lists to keep in step.
    fn cycle() -> &'static [LayoutEnum] {
        static CYCLE: LazyLock<Vec<LayoutEnum>> = LazyLock::new(|| {
            CANONICAL_LAYOUTS
                .iter()
                .map(|layout| LayoutEnum(layout.name))
                .collect()
        });
        &CYCLE
    }

    pub fn cycle_next(&self) -> &'static LayoutEnum {
        let cycle = Self::cycle();
        let idx = cycle.iter().position(|l| l == self).unwrap_or(0);
        &cycle[(idx + 1) % cycle.len()]
    }

    pub fn cycle_prev(&self) -> &'static LayoutEnum {
        let cycle = Self::cycle();
        let idx = cycle.iter().position(|l| l == self).unwrap_or(0);
        &cycle[(idx + cycle.len() - 1) % cycle.len()]
    }

    /// Every layout, in the order the cycle visits them. This is what the
    /// layout picker lays out on its film strip.
    pub fn all() -> &'static [LayoutEnum] {
        Self::cycle()
    }

    /// Position in [`LayoutEnum::all`], or 0 for a layout that is not in it.
    pub fn cycle_index(&self) -> usize {
        Self::cycle().iter().position(|l| l == self).unwrap_or(0)
    }

    /// The layout `name` identifies — `tile`, `fibonacci`, `centeredmaster`, …
    /// — or `None` when nothing goes by that name.
    ///
    /// Resolving against [`LayoutEnum::all`] rather than a second list of
    /// names is what keeps a layout added to the cycle immediately settable
    /// from a keybinding and restorable from a saved per-tag entry, instead of
    /// silently missing from one of them.
    pub fn from_name(name: &str) -> Option<&'static LayoutEnum> {
        let name = name.trim().to_ascii_lowercase();
        Self::cycle().iter().find(|layout| layout.0 == name)
    }

    /// Human-facing name, for UI that has room for more than the symbol.
    pub fn label(&self) -> &'static str {
        self.canonical().map_or("Layout", |layout| layout.label)
    }
}

/// Windows a layout thumbnail is drawn with.
///
/// Four is enough for a master column plus a stack and for fibonacci's second
/// turn; the layouts whose signature only appears once the grid has to fold
/// ask for more.
pub fn preview_window_count(layout: &LayoutEnum) -> usize {
    match layout.0 {
        // Tatami weaves rows of different heights together, which a 2x2 grid
        // cannot show — at four windows it is indistinguishable from Grid.
        "tatami" => 6,
        _ => 4,
    }
}

/// The frames of one layout thumbnail, in `0.0..=1.0` of the thumbnail box.
///
/// Produced by running the layout's own geometry function over a virtual
/// monitor, so a thumbnail cannot describe a layout the window manager does
/// not actually produce. Rects are returned front-to-back in stacking order,
/// which is what makes the deck and float cascades read correctly.
pub fn preview_frames(layout: &LayoutEnum, count: usize) -> Vec<[f32; 4]> {
    /// Virtual monitor the preview is computed on: 16:10, large enough that
    /// integer rounding inside the layouts stays under a thumbnail pixel.
    const W: i32 = 1600;
    const H: i32 = 1000;
    const GAP: i32 = 28;

    let count = count.max(1);
    let clients: Vec<LayoutClient<usize>> = (0..count)
        .map(|key| LayoutClient {
            key,
            factor: 1.0,
            border_w: 0,
        })
        .collect();
    let params = LayoutParams {
        screen_area: Rect::new(0, 0, W, H),
        n_master: 1,
        m_fact: 0.55,
        gap: GAP,
    };

    contextual_preview(layout, &params, &clients).frames
}

/// Hard limit for the picker, independent of the number of managed windows.
pub const MAX_PREVIEW_CLIENTS: usize = 64;

pub struct LayoutPreview {
    pub frames: Vec<[f32; 4]>,
    /// Minimum computed client width and height before viewport clipping.
    /// These are estimates, not application minimum-size guarantees.
    pub smallest: Option<(i32, i32)>,
}

/// Run the real geometry on a bounded snapshot of the selected output.
/// Output origins are intentionally discarded: thumbnails are output-local.
/// Scrolling uses one window per column as an illustrative arrangement;
/// float is a cascade because that layout has no tiling geometry.
pub fn contextual_preview(
    layout: &LayoutEnum,
    params: &LayoutParams,
    clients: &[LayoutClient<usize>],
) -> LayoutPreview {
    let clients = &clients[..clients.len().min(MAX_PREVIEW_CLIENTS)];
    let count = clients.len();
    let width = params.screen_area.w.clamp(1, 65536);
    let height = params.screen_area.h.clamp(1, 65536);
    let params = LayoutParams {
        screen_area: Rect::new(0, 0, width, height),
        n_master: params.n_master,
        m_fact: params.m_fact,
        gap: bounded_gap(Rect::new(0, 0, width, height), params.gap),
    };
    let mut results = match layout.0 {
        "tile" => calculate_tile(&params, clients),
        "fibonacci" => calculate_fibonacci(&params, clients),
        "centeredmaster" => calculate_centered_master(&params, clients),
        "bstack" => calculate_bstack(&params, clients),
        "grid" => calculate_grid(&params, clients),
        "deck" => calculate_deck(&params, clients),
        "threecol" => calculate_three_col(&params, clients),
        "tatami" => calculate_tatami(&params, clients),
        "monocle" => calculate_monocle(&params, clients),
        "fullscreen" => calculate_fullscreen(&params, clients),
        "vstack" => calculate_vstack(&params, clients),
        "scrolling" => {
            // One window per column is what the strip is about; the focused
            // column sits centred and its neighbours are cut off by the
            // monitor edge, which is exactly what the thumbnail should show.
            let columns: Vec<Vec<LayoutClient<usize>>> = (0..count)
                .map(|key| {
                    vec![LayoutClient {
                        key,
                        factor: 1.0,
                        border_w: 0,
                    }]
                })
                .collect();
            let scrolling = ScrollingParams {
                screen_area: params.screen_area,
                column_width_ratio: params.m_fact,
                column_width_factors: Vec::new(),
                gap: params.gap,
                viewport_x: 0.0,
            };
            calculate_scrolling(&scrolling, &columns, count / 2).0
        }
        // Float has no tiling function: nothing places these windows, so the
        // thumbnail shows the cascade a user ends up with by hand.
        _ => {
            let step = (width / 12).min(height / 8);
            (0..count)
                .map(|i| {
                    let i = i as i32;
                    LayoutResult {
                        key: i as usize,
                        rect: Rect::new(
                            params.gap + i * step,
                            params.gap + i * step,
                            width / 2,
                            (height * 5) / 9,
                        ),
                    }
                })
                .collect()
        }
    };

    let smallest = results
        .iter()
        .map(|r| (r.rect.w, r.rect.h))
        .reduce(|(w, h), (rw, rh)| (w.min(rw), h.min(rh)));
    // Monocle stacks every window in the same place; drawing them all would
    // just thicken one outline.
    results.dedup_by(|a, b| a.rect == b.rect);

    let frames = results
        .into_iter()
        .filter_map(|result| {
            let r = result.rect;
            if r.w <= 0 || r.h <= 0 {
                return None;
            }
            // Clip to the monitor: the scrolling strip runs off both edges.
            let x0 = r.x.max(0);
            let y0 = r.y.max(0);
            let x1 = (r.x + r.w).min(width);
            let y1 = (r.y + r.h).min(height);
            if x1 <= x0 || y1 <= y0 {
                return None;
            }
            Some([
                x0 as f32 / width as f32,
                y0 as f32 / height as f32,
                (x1 - x0) as f32 / width as f32,
                (y1 - y0) as f32 / height as f32,
            ])
        })
        .collect();
    LayoutPreview { frames, smallest }
}

/// Protocol identifier → layout, as a status bar's `SetLayout` sends it.
///
/// An identifier outside the shared catalog resolves to [`LayoutEnum::ANY`],
/// which `setlayout` treats as "leave the layout alone" — a bar built against a
/// newer catalog cannot push this compositor into a layout it does not have.
impl From<u32> for LayoutEnum {
    fn from(value: u32) -> Self {
        canonical_layout(LayoutId(value)).map_or(LayoutEnum::ANY, |layout| LayoutEnum(layout.name))
    }
}

pub fn calculate_tile<K: Copy>(
    params: &LayoutParams,
    clients: &[LayoutClient<K>],
) -> Vec<LayoutResult<K>> {
    let n = clients.len() as u32;
    if n == 0 {
        return Vec::new();
    }

    let mut results = Vec::with_capacity(clients.len());
    let LayoutParams {
        screen_area,
        n_master,
        m_fact,
        gap,
    } = params;
    let gap = bounded_gap(*screen_area, *gap);

    // 外边距：缩小可用区域。gap 已夹到短边的一半，极端配置会退化成
    // 中心的一像素可用区，而不会让后续分割算术溢出。
    let area = usable_area(*screen_area, gap);
    let (wx, wy, ww, wh) = (area.x, area.y, area.w, area.h);

    if *n_master == 0 || *n_master >= n {
        push_factor_column(&mut results, clients, wx, wy, ww, wh, gap);
        return results;
    }

    let ratio = m_fact.clamp(0.05, 0.95);
    if wh > ww {
        let (mh, sh) = split_master_stack(wh, gap, ratio);
        let master_end = (*n_master as usize).min(clients.len());
        push_factor_row(&mut results, &clients[..master_end], wx, wy, ww, mh, gap);
        push_factor_row(
            &mut results,
            &clients[master_end..],
            wx,
            wy.saturating_add(wh - sh),
            ww,
            sh,
            gap,
        );
        return results;
    }

    let (mw, stack_w) = split_master_stack(ww, gap, ratio);
    let master_end = (*n_master as usize).min(clients.len());
    push_factor_column(&mut results, &clients[..master_end], wx, wy, mw, wh, gap);
    push_factor_column(
        &mut results,
        &clients[master_end..],
        wx.saturating_add(ww - stack_w),
        wy,
        stack_w,
        wh,
        gap,
    );

    results
}

pub fn calculate_monocle<K: Copy>(
    params: &LayoutParams,
    clients: &[LayoutClient<K>],
) -> Vec<LayoutResult<K>> {
    let LayoutParams { screen_area, .. } = params;
    // monocle 模式不使用 gap，窗口占满整个工作区
    let (wx, wy, ww, wh) = (screen_area.x, screen_area.y, screen_area.w, screen_area.h);

    clients
        .iter()
        .map(|c| LayoutResult {
            key: c.key,
            rect: client_rect(wx, wy, ww, wh, c.border_w),
        })
        .collect()
}

pub fn calculate_fibonacci<K: Copy>(
    params: &LayoutParams,
    clients: &[LayoutClient<K>],
) -> Vec<LayoutResult<K>> {
    let n = clients.len() as u32;
    if n == 0 {
        return Vec::new();
    }

    let mut results = Vec::with_capacity(clients.len());
    let LayoutParams {
        screen_area,
        n_master,
        m_fact,
        gap,
    } = params;
    let gap = bounded_gap(*screen_area, *gap);

    // 外边距
    let area = usable_area(*screen_area, gap);
    let (wx, wy, ww, wh) = (area.x, area.y, area.w, area.h);

    let (masters, stack) = clients.split_at(clients.len().min(*n_master as usize));
    let (mw, mut sw) = if masters.is_empty() || stack.is_empty() {
        (ww, ww)
    } else {
        split_master_stack(ww, gap, m_fact.clamp(0.05, 0.95))
    };
    push_factor_column(&mut results, masters, wx, wy, mw, wh, gap);

    let mut sx = wx.saturating_add(ww - sw);
    let mut sy = wy;
    let mut sh = wh;
    let mut splitting_stopped = false;

    for (i, c) in stack.iter().enumerate() {
        // Once a split cannot leave a positive pixel on both sides,
        // overlap all remaining clients in this last usable area.
        let split_extent = if i % 2 == 0 { sh } else { sw };
        splitting_stopped |= split_extent < gap.saturating_add(2);
        let (w, h) = if splitting_stopped || i == stack.len() - 1 {
            (sw, sh)
        } else if i % 2 == 0 {
            (sw, (sh - gap) / 2)
        } else {
            ((sw - gap) / 2, sh)
        };
        results.push(LayoutResult {
            key: c.key,
            rect: client_rect(sx, sy, w, h, c.border_w),
        });
        if w < sw {
            sx = sx.saturating_add(w + gap);
            sw -= w + gap;
        } else if h < sh {
            sy = sy.saturating_add(h + gap);
            sh -= h + gap;
        }
    }

    results
}

/// 三列骨架：左 Stack | 中 Master | 右 Stack。
/// centered_master 与 three_col 共用；`shrink_master` 控制 stack 窗口增多时
/// 是否收窄 master（centered_master 的设计），three_col 保持固定 m_fact。
/// With exactly one stack window the skeleton degrades to a two-column
/// master | stack split, because the second side column would stay empty.
fn centered_columns<K: Copy>(
    params: &LayoutParams,
    clients: &[LayoutClient<K>],
    shrink_master: bool,
) -> Vec<LayoutResult<K>> {
    let n = clients.len() as u32;
    if n == 0 {
        return Vec::new();
    }

    let n_master = params.n_master;
    if n_master == 0 {
        return calculate_grid(params, clients);
    }

    let gap = bounded_gap(params.screen_area, params.gap);

    let area = usable_area(params.screen_area, gap);
    let (wx, wy, ww, wh) = (area.x, area.y, area.w, area.h);

    let n_stack = n.saturating_sub(n_master).min(i32::MAX as u32) as i32;

    if n_stack > 0 && wh > ww {
        return calculate_bstack(params, clients);
    }

    let mut results = Vec::with_capacity(clients.len());
    if n_stack == 0 {
        // 全部是 master：纵向排满，与其他布局一样尊重 client_fact
        push_factor_column(&mut results, clients, wx, wy, ww, wh, gap);
        return results;
    }

    let mfact = params.m_fact.clamp(0.25, 0.75);
    let master_end = (n_master as usize).min(clients.len());

    if n_stack == 1 {
        // A lone stack window has nothing to balance it on the other side, so
        // reserving both side columns would leave one of them as bare
        // wallpaper. Split master | stack across the whole width instead, the
        // way dwm's centeredmaster and xmonad's ThreeCol handle this case.
        let (mw, sw) = split_master_stack(ww, gap, mfact);
        push_factor_column(&mut results, &clients[..master_end], wx, wy, mw, wh, gap);
        push_factor_column(
            &mut results,
            &clients[master_end..],
            wx.saturating_add(ww - sw),
            wy,
            sw,
            wh,
            gap,
        );
        return results;
    }

    let master_bias = if !shrink_master || n_stack <= 2 {
        1.0
    } else {
        (2.0 / n_stack as f32).max(0.7)
    };
    // Two column separators share the width with three columns of at least
    // one pixel each; raw gaps pushed the right column off a small output.
    let column_gap = fitting_inner_gap(ww, 3, gap);
    let content_w = ww.saturating_sub(column_gap.saturating_mul(2)).max(3);
    let mw = ((content_w as f32 * mfact * master_bias) as i32).clamp(1, content_w - 2);
    let side_w_total = (content_w - mw).max(2);
    let left_w = (side_w_total / 2).max(1);
    let right_w = (side_w_total - left_w).max(1);

    let master_x = wx.saturating_add((left_w + column_gap).min(ww - 1));
    let right_x = wx.saturating_add(ww - right_w);

    // Stack 交替分到左右两列
    let stack = &clients[master_end..];
    let left_clients = stack.iter().step_by(2);
    let right_clients = stack.iter().skip(1).step_by(2);

    push_factor_column(
        &mut results,
        &clients[..master_end],
        master_x,
        wy,
        mw,
        wh,
        gap,
    );
    push_factor_column(&mut results, left_clients, wx, wy, left_w, wh, gap);
    push_factor_column(&mut results, right_clients, right_x, wy, right_w, wh, gap);

    results
}

/// Centered Master: Master 居中，Stack 分列两侧
pub fn calculate_centered_master<K: Copy>(
    params: &LayoutParams,
    clients: &[LayoutClient<K>],
) -> Vec<LayoutResult<K>> {
    centered_columns(params, clients, true)
}

/// Bottom Stack: Master 在上，Stack 横排在下
pub fn calculate_bstack<K: Copy>(
    params: &LayoutParams,
    clients: &[LayoutClient<K>],
) -> Vec<LayoutResult<K>> {
    let n = clients.len() as u32;
    if n == 0 {
        return Vec::new();
    }

    let n_master = params.n_master;
    if n_master == 0 {
        return calculate_grid(params, clients);
    }

    let mut results = Vec::with_capacity(clients.len());
    let gap = bounded_gap(params.screen_area, params.gap);

    let area = usable_area(params.screen_area, gap);
    let (wx, wy, ww, wh) = (area.x, area.y, area.w, area.h);

    let n_master_count = n.min(n_master) as i32;
    let n_stack = n.saturating_sub(n_master).min(i32::MAX as u32) as i32;

    let has_stack = n_stack > 0 && n_master_count > 0;
    let stack_rows: i32 = if n_stack > 4 { 2 } else { 1 };
    // The master row and every stack row keep at least one pixel between
    // separators that fit the height; raw gaps put stack rows below the
    // output on a short area or with a very large gap.
    let row_gap = if has_stack {
        fitting_inner_gap(wh, 1 + stack_rows as usize, gap)
    } else {
        0
    };
    let mh = if has_stack {
        let stack_minimum = stack_rows.saturating_mul(row_gap.saturating_add(1));
        (((wh - row_gap) as f32 * params.m_fact) as i32).clamp(1, (wh - stack_minimum).max(1))
    } else {
        wh
    };

    let stack_cols = if n_stack > 0 {
        (n_stack + stack_rows - 1) / stack_rows
    } else {
        0
    };
    let stack_total_h = (wh - mh - row_gap).max(1);
    let stack_cell_h =
        ((stack_total_h - (stack_rows - 1).max(0) * row_gap) / stack_rows.max(1)).max(1);

    let master_end = (n_master as usize).min(clients.len());
    push_factor_row(&mut results, &clients[..master_end], wx, wy, ww, mh, gap);

    let stack_clients = &clients[master_end..];
    for row in 0..stack_rows {
        let row_start = (row * stack_cols) as usize;
        if row_start >= stack_clients.len() {
            break;
        }
        let row_len = if row == stack_rows - 1 {
            (n_stack - row * stack_cols).max(0) as usize
        } else {
            stack_cols as usize
        };
        let row_end = (row_start + row_len).min(stack_clients.len());
        // 末行吸收整除余数，与工作区底边齐平
        let row_h = if row == stack_rows - 1 {
            (stack_total_h - row * (stack_cell_h + row_gap)).max(1)
        } else {
            stack_cell_h
        };
        push_factor_row(
            &mut results,
            &stack_clients[row_start..row_end],
            wx,
            wy.saturating_add((mh + row_gap + row * (stack_cell_h + row_gap)).min(wh - 1)),
            ww,
            row_h,
            gap,
        );
    }

    results
}

/// Grid: 等大小网格排列
pub fn calculate_grid<K: Copy>(
    params: &LayoutParams,
    clients: &[LayoutClient<K>],
) -> Vec<LayoutResult<K>> {
    let n = clients.len();
    if n == 0 {
        return Vec::new();
    }

    let mut results = Vec::with_capacity(n);
    let gap = bounded_gap(params.screen_area, params.gap);

    let area = usable_area(params.screen_area, gap);
    let (wx, wy, ww, wh) = (area.x, area.y, area.w, area.h);

    let (cols, rows) = choose_grid_dimensions(n, area);

    let row_gap = fitting_inner_gap(wh, rows as usize, gap);
    let cell_h = (wh - (rows - 1) * row_gap) / rows;

    for (row, cells) in clients.chunks(cols as usize).enumerate() {
        let row = row.min((rows - 1) as usize) as i32;
        let y_off = row * (cell_h + row_gap);
        let y = wy.saturating_add(y_off);
        let h = if row == rows - 1 { wh - y_off } else { cell_h };

        // The final row can have fewer columns. Compute its spacing once
        // and let the rightmost cell absorb the division remainder.
        let row_cols = cells.len() as i32;
        let column_gap = fitting_inner_gap(ww, cells.len(), gap);
        let cell_w = (ww - (row_cols - 1) * column_gap) / row_cols;
        for (col, c) in cells.iter().enumerate() {
            let x_off = col as i32 * (cell_w + column_gap);
            let w = if col as i32 == row_cols - 1 {
                ww - x_off
            } else {
                cell_w
            };
            results.push(LayoutResult {
                key: c.key,
                rect: client_rect(wx.saturating_add(x_off), y, w, h, c.border_w),
            });
        }
    }

    results
}

/// Deck: Master 在左，Stack 区所有窗口重叠
pub fn calculate_deck<K: Copy>(
    params: &LayoutParams,
    clients: &[LayoutClient<K>],
) -> Vec<LayoutResult<K>> {
    let n = clients.len() as u32;
    if n == 0 {
        return Vec::new();
    }

    let mut results = Vec::with_capacity(clients.len());
    let gap = bounded_gap(params.screen_area, params.gap);

    let area = usable_area(params.screen_area, gap);
    let (wx, wy, ww, wh) = (area.x, area.y, area.w, area.h);

    let n_master = params.n_master;

    if n_master == 0 {
        push_deck_previews(&mut results, clients, wx, wy, ww, wh, gap);
        return results;
    }

    if n <= n_master {
        push_factor_column(&mut results, clients, wx, wy, ww, wh, gap);
        return results;
    }

    if wh > ww {
        let (mh, sh) = split_master_stack(wh, gap, params.m_fact.clamp(0.25, 0.75));
        let master_end = (n_master as usize).min(clients.len());
        push_factor_row(&mut results, &clients[..master_end], wx, wy, ww, mh, gap);
        push_deck_previews(
            &mut results,
            &clients[master_end..],
            wx,
            wy.saturating_add(wh - sh),
            ww,
            sh,
            gap,
        );
        return results;
    }

    let (mw, sw) = split_master_stack(ww, gap, params.m_fact);
    let master_end = (n_master as usize).min(clients.len());
    push_factor_column(&mut results, &clients[..master_end], wx, wy, mw, wh, gap);
    push_deck_previews(
        &mut results,
        &clients[master_end..],
        wx.saturating_add(ww - sw),
        wy,
        sw,
        wh,
        gap,
    );

    results
}

/// Three Column: 左Stack | 中Master | 右Stack
pub fn calculate_three_col<K: Copy>(
    params: &LayoutParams,
    clients: &[LayoutClient<K>],
) -> Vec<LayoutResult<K>> {
    centered_columns(params, clients, false)
}

/// Tatami: 日式榻榻米布局，根据窗口数量选择不同的排列图案
pub fn calculate_tatami<K: Copy>(
    params: &LayoutParams,
    clients: &[LayoutClient<K>],
) -> Vec<LayoutResult<K>> {
    let n = clients.len();
    if n == 0 {
        return Vec::new();
    }

    if n > 10 {
        return calculate_grid(params, clients);
    }

    let mut results = Vec::with_capacity(n);
    let gap = bounded_gap(params.screen_area, params.gap);

    // Preserve the outer inset. Interior splits fit their own gap budget;
    // genuinely sub-pixel cells still use client_rect's one-pixel fallback.
    let area = usable_area(params.screen_area, gap);
    let (wx, wy, ww, wh) = (area.x, area.y, area.w, area.h);

    if n <= 4 {
        // 少量窗口直接铺
        match n {
            1 => {
                results.push(LayoutResult {
                    key: clients[0].key,
                    rect: client_rect(wx, wy, ww, wh, clients[0].border_w),
                });
            }
            2 => {
                // The right window absorbs the division remainder so the pair
                // reaches the right work-area edge, as in the 3-window pattern.
                let gap = fitting_inner_gap(ww, 2, gap);
                let lw = (ww - gap) / 2;
                let rw = ww - lw - gap;
                results.push(LayoutResult {
                    key: clients[0].key,
                    rect: client_rect(wx, wy, lw, wh, clients[0].border_w),
                });
                results.push(LayoutResult {
                    key: clients[1].key,
                    rect: client_rect(wx + lw + gap, wy, rw, wh, clients[1].border_w),
                });
            }
            3 => {
                let column_gap = fitting_inner_gap(ww, 2, gap);
                let row_gap = fitting_inner_gap(wh, 2, gap);
                let lw = (ww - column_gap) / 2;
                let rw = ww - lw - column_gap;
                let rh = (wh - row_gap) / 2;
                results.push(LayoutResult {
                    key: clients[0].key,
                    rect: client_rect(wx, wy, lw, wh, clients[0].border_w),
                });
                results.push(LayoutResult {
                    key: clients[1].key,
                    rect: client_rect(wx + lw + column_gap, wy, rw, rh, clients[1].border_w),
                });
                results.push(LayoutResult {
                    key: clients[2].key,
                    rect: client_rect(
                        wx + lw + column_gap,
                        wy + rh + row_gap,
                        rw,
                        wh - rh - row_gap,
                        clients[2].border_w,
                    ),
                });
            }
            4 => {
                let column_gap = fitting_inner_gap(ww, 2, gap);
                let row_gap = fitting_inner_gap(wh, 2, gap);
                let cw = (ww - column_gap) / 2;
                let ch = (wh - row_gap) / 2;
                // The right column and bottom row absorb the division
                // remainder so the 2x2 pattern stays flush with the work area.
                let last_w = ww - cw - column_gap;
                let last_h = wh - ch - row_gap;
                for (i, c) in clients.iter().enumerate() {
                    let col = i as i32 % 2;
                    let row = i as i32 / 2;
                    results.push(LayoutResult {
                        key: c.key,
                        rect: client_rect(
                            wx + col * (cw + column_gap),
                            wy + row * (ch + row_gap),
                            if col == 1 { last_w } else { cw },
                            if row == 1 { last_h } else { ch },
                            c.border_w,
                        ),
                    });
                }
            }
            _ => {}
        }
    } else {
        // 5+ 窗口：分组，每组 5 个，交替使用两种榻榻米图案
        let mut idx = 0;
        let groups = (n + 4) / 5;
        let group_gap = fitting_inner_gap(wh, groups, gap);
        let row_h = (wh - (groups as i32 - 1) * group_gap) / groups as i32;

        for g in 0..groups {
            let remaining = n - idx;
            let count = remaining.min(5);
            let gy = wy + g as i32 * (row_h + group_gap);
            // 末组吸收整除余数，与工作区底边齐平
            let row_h = if g == groups - 1 {
                (wh - g as i32 * (row_h + group_gap)).max(1)
            } else {
                row_h
            };

            if count < 5 {
                // 不足 5 个的尾部组用 grid 方式铺
                let cols = count as i32;
                let gap = fitting_inner_gap(ww, count, gap);
                let cw = (ww - (cols - 1) * gap) / cols;
                for j in 0..count {
                    let actual_w = if j as i32 == cols - 1 {
                        ww - (cols - 1) * (cw + gap)
                    } else {
                        cw
                    };
                    results.push(LayoutResult {
                        key: clients[idx + j].key,
                        rect: client_rect(
                            wx + j as i32 * (cw + gap),
                            gy,
                            actual_w,
                            row_h,
                            clients[idx + j].border_w,
                        ),
                    });
                }
            } else {
                // 5 个窗口：经典榻榻米
                let row_gap = fitting_inner_gap(row_h, 2, gap);
                let top_h = (row_h - row_gap) / 2;
                let bot_h = row_h - top_h - row_gap;

                if g % 2 == 0 {
                    // 图案 A: 上 3 下 2
                    let top_gap = fitting_inner_gap(ww, 3, gap);
                    let bottom_gap = fitting_inner_gap(ww, 2, gap);
                    let tw = (ww - 2 * top_gap) / 3;
                    let tw_last = ww - 2 * (tw + top_gap);
                    let bw = (ww - bottom_gap) / 2;
                    let bw_last = ww - bw - bottom_gap;
                    results.push(LayoutResult {
                        key: clients[idx].key,
                        rect: client_rect(wx, gy, tw, top_h, clients[idx].border_w),
                    });
                    results.push(LayoutResult {
                        key: clients[idx + 1].key,
                        rect: client_rect(
                            wx + tw + top_gap,
                            gy,
                            tw,
                            top_h,
                            clients[idx + 1].border_w,
                        ),
                    });
                    results.push(LayoutResult {
                        key: clients[idx + 2].key,
                        rect: client_rect(
                            wx + 2 * (tw + top_gap),
                            gy,
                            tw_last,
                            top_h,
                            clients[idx + 2].border_w,
                        ),
                    });
                    results.push(LayoutResult {
                        key: clients[idx + 3].key,
                        rect: client_rect(
                            wx,
                            gy + top_h + row_gap,
                            bw,
                            bot_h,
                            clients[idx + 3].border_w,
                        ),
                    });
                    results.push(LayoutResult {
                        key: clients[idx + 4].key,
                        rect: client_rect(
                            wx + bw + bottom_gap,
                            gy + top_h + row_gap,
                            bw_last,
                            bot_h,
                            clients[idx + 4].border_w,
                        ),
                    });
                } else {
                    // 图案 B: 上 2 下 3
                    let top_gap = fitting_inner_gap(ww, 2, gap);
                    let bottom_gap = fitting_inner_gap(ww, 3, gap);
                    let tw = (ww - top_gap) / 2;
                    let tw_last = ww - tw - top_gap;
                    let bw = (ww - 2 * bottom_gap) / 3;
                    let bw_last = ww - 2 * (bw + bottom_gap);
                    results.push(LayoutResult {
                        key: clients[idx].key,
                        rect: client_rect(wx, gy, tw, top_h, clients[idx].border_w),
                    });
                    results.push(LayoutResult {
                        key: clients[idx + 1].key,
                        rect: client_rect(
                            wx + tw + top_gap,
                            gy,
                            tw_last,
                            top_h,
                            clients[idx + 1].border_w,
                        ),
                    });
                    results.push(LayoutResult {
                        key: clients[idx + 2].key,
                        rect: client_rect(
                            wx,
                            gy + top_h + row_gap,
                            bw,
                            bot_h,
                            clients[idx + 2].border_w,
                        ),
                    });
                    results.push(LayoutResult {
                        key: clients[idx + 3].key,
                        rect: client_rect(
                            wx + bw + bottom_gap,
                            gy + top_h + row_gap,
                            bw,
                            bot_h,
                            clients[idx + 3].border_w,
                        ),
                    });
                    results.push(LayoutResult {
                        key: clients[idx + 4].key,
                        rect: client_rect(
                            wx + 2 * (bw + bottom_gap),
                            gy + top_h + row_gap,
                            bw_last,
                            bot_h,
                            clients[idx + 4].border_w,
                        ),
                    });
                }
            }
            idx += count;
        }
    }

    results
}

/// Fullscreen: 真全屏，占满整个显示器，无边框无 gap
pub fn calculate_fullscreen<K: Copy>(
    params: &LayoutParams,
    clients: &[LayoutClient<K>],
) -> Vec<LayoutResult<K>> {
    let LayoutParams { screen_area, .. } = params;
    // screen_area 由调用方传入完整显示器区域 (m_x, m_y, m_w, m_h)
    clients
        .iter()
        .map(|c| LayoutResult {
            key: c.key,
            rect: Rect::new(screen_area.x, screen_area.y, screen_area.w, screen_area.h),
        })
        .collect()
}

/// Scrolling tiling layout (Niri-style):
/// Columns arranged horizontally in a strip, focused column centered.
/// Returns (layout results, new viewport_x).
pub fn calculate_scrolling<K: Copy>(
    params: &ScrollingParams,
    columns: &[Vec<LayoutClient<K>>],
    focus_col: usize,
) -> (Vec<LayoutResult<K>>, f32) {
    let layout = LayoutParams {
        screen_area: params.screen_area,
        m_fact: params.column_width_ratio,
        n_master: 0,
        gap: params.gap,
    };
    calculate_scrolling_by(
        &layout,
        &params.column_width_factors,
        columns,
        focus_col,
        |c| *c,
    )
}

/// Lay out a borrowed strip without materializing a second set of columns.
/// The projection must be stable across the weight and placement passes.
pub(crate) fn calculate_scrolling_by<T, K: Copy>(
    params: &LayoutParams,
    column_width_factors: &[f32],
    columns: &[Vec<T>],
    focus_col: usize,
    project: impl Fn(&T) -> LayoutClient<K>,
) -> (Vec<LayoutResult<K>>, f32) {
    if columns.is_empty() {
        return (Vec::new(), 0.0);
    }

    let gap = bounded_gap(params.screen_area, params.gap);
    let screen = &params.screen_area;
    let area = usable_area(*screen, gap);
    let base_col_w = ((screen.w as f32 * params.m_fact) as i32).max(1);
    let column_width = |index: usize| {
        let factor = column_width_factors
            .get(index)
            .copied()
            .unwrap_or(1.0)
            .clamp(0.25, 2.5);
        ((base_col_w as f32 * factor) as i32).max(1)
    };

    // Only the focused column needs its position before placement. Measure
    // its prefix without allocating a width and position table for the strip.
    let focus_col = focus_col.min(columns.len() - 1);
    let focus_x = (0..focus_col).fold(0i32, |x, i| {
        x.saturating_add(column_width(i)).saturating_add(gap)
    });
    let focus_col_center = focus_x as f32 + column_width(focus_col) as f32 / 2.0;
    let new_viewport_x = focus_col_center - screen.w as f32 / 2.0;

    // One integer shift for every column: strip positions are integers, so
    // shifting them all by the same amount keeps the configured spacing.
    // Rounding each column on its own (`.round()` is half away from zero)
    // made the gap one pixel wider wherever the fractional half straddled
    // x = 0, so the spacing depended on the output's absolute position.
    let viewport_shift = (f64::from(screen.x) - f64::from(new_viewport_x)).floor();

    let mut results = Vec::with_capacity(columns.iter().map(Vec::len).sum());
    let mut strip_x = 0i32;
    for (col_idx, col) in columns.iter().enumerate() {
        let col_w = column_width(col_idx);
        let screen_x = (f64::from(strip_x) + viewport_shift)
            .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
        push_factor_column(
            &mut results,
            col.iter().map(&project),
            screen_x,
            area.y,
            col_w,
            area.h,
            gap,
        );
        strip_x = strip_x.saturating_add(col_w).saturating_add(gap);
    }

    (results, new_viewport_x)
}

/// V-Stack: all windows are half-monitor size.  The focused window
/// (clients[0]) is centred at the bottom edge.  The remaining windows fan
/// out in a V-shape – odd indices go right-up, even indices go left-up –
/// each step offset at 30° from horizontal (tan 30° ≈ 0.577).
pub fn calculate_vstack<K: Copy>(
    params: &LayoutParams,
    clients: &[LayoutClient<K>],
) -> Vec<LayoutResult<K>> {
    let n = clients.len();
    if n == 0 {
        return Vec::new();
    }

    let mut results = Vec::with_capacity(n);
    let gap = bounded_gap(params.screen_area, params.gap);

    let area = usable_area(params.screen_area, gap);
    let (wx, wy, ww, wh) = (area.x, area.y, area.w, area.h);

    // Keep the roomy half-monitor feel for a few windows, then shrink the
    // cards gradually so dense V-stacks remain readable.
    let scale = if n <= 5 {
        1.0
    } else {
        (5.0 / n as f32).sqrt().clamp(0.35, 1.0)
    };
    let half_w = (((ww as f32 / 2.0) * scale) as i32).max(1);
    let half_h = (((wh as f32 / 2.0) * scale) as i32).max(1);

    // Focused (main) client: centred horizontally, flush with the bottom
    let center_x = wx.saturating_add((ww - half_w) / 2);
    let bottom_y = wy.saturating_add(wh - half_h);

    // Dynamic step: spread the V arms as wide as possible while keeping
    // every window inside the monitor.  max_depth is the largest depth
    // value among all non-focused windows (depth = 1,1,2,2,3,3,...).
    const TAN30: f32 = 0.57735; // tan(30°)
    let max_depth = if n <= 1 { 1 } else { n as i32 / 2 };

    // Horizontal limit: the outermost window edge must stay inside.
    //   center_x ± max_depth*step_x + half_w  <=  wx + ww
    //   ⇒ step_x <= (ww - half_w) / (2 * max_depth)       [= ww/4 / max_depth]
    let max_step_x = (ww - half_w) / (2 * max_depth);

    // Vertical limit: the topmost window must not go above the monitor.
    //   bottom_y - max_depth*step_y >= wy  ⇒  step_y <= (wh-half_h) / max_depth
    //   step_y = step_x * tan30  ⇒  step_x <= (wh-half_h) / (max_depth * tan30)
    let max_step_y = ((wh - half_h) as f32 / (max_depth as f32 * TAN30)) as i32;

    // A configured gap cannot override the containment limit. Dense or
    // tiny outputs intentionally overlap cards rather than push them offscreen.
    let step_x = max_step_x.min(max_step_y).max(0);
    let step_y = (step_x as f32 * TAN30) as i32;

    for (i, c) in clients.iter().enumerate() {
        let (x, y) = if i == 0 {
            (center_x, bottom_y)
        } else {
            let depth = ((i as i32) + 1) / 2; // 1,1,2,2,3,3,...
            let is_right = (i % 2) == 1;
            let dx = depth * step_x;
            let dy = depth * step_y;
            let x = if is_right {
                center_x.saturating_add(dx)
            } else {
                center_x.saturating_sub(dx)
            };
            let y = bottom_y.saturating_sub(dy);
            (x, y)
        };

        results.push(LayoutResult {
            key: c.key,
            rect: client_rect(x, y, half_w, half_h, c.border_w),
        });
    }

    results
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(key: u32, factor: f32) -> LayoutClient<u32> {
        LayoutClient {
            key,
            factor,
            border_w: 1,
        }
    }

    fn params(w: i32, h: i32) -> LayoutParams {
        LayoutParams {
            screen_area: Rect::new(0, 0, w, h),
            n_master: 1,
            m_fact: 0.55,
            gap: 0,
        }
    }

    // -----------------------------------------------------------------------
    // LayoutEnum
    // -----------------------------------------------------------------------

    #[test]
    fn contextual_preview_is_output_local_and_caps_input() {
        let clients: Vec<_> = (0..1000)
            .map(|key| LayoutClient {
                key,
                factor: 1.0,
                border_w: 1,
            })
            .collect();
        let mut params = LayoutParams {
            screen_area: Rect::new(-1920, 200, 720, 1280),
            n_master: 1,
            m_fact: 0.55,
            gap: 5,
        };
        let a = contextual_preview(&LayoutEnum::GRID, &params, &clients);
        params.screen_area.x = 1000;
        params.screen_area.y = -500;
        let b = contextual_preview(&LayoutEnum::GRID, &params, &clients[..MAX_PREVIEW_CLIENTS]);
        assert_eq!(a.frames, b.frames);
        assert_eq!(a.smallest, b.smallest);
        assert_eq!(a.frames.len(), MAX_PREVIEW_CLIENTS);
    }

    #[test]
    fn test_layout_enum_symbol_tile() {
        assert_eq!(LayoutEnum::TILE.symbol(), "[]=");
    }

    #[test]
    fn test_layout_enum_symbol_float() {
        assert_eq!(LayoutEnum::FLOAT.symbol(), "><>");
    }

    #[test]
    fn test_layout_enum_symbol_monocle() {
        assert_eq!(LayoutEnum::MONOCLE.symbol(), "[M]");
    }

    #[test]
    fn test_layout_enum_symbol_unknown() {
        assert_eq!(LayoutEnum::ANY.symbol(), "");
    }

    /// The cycle, the picker and every status bar's layout menu are the same
    /// list seen from three places. If this drifts, a bar offers a layout this
    /// compositor cannot enter, or hides one it can.
    #[test]
    fn the_cycle_is_the_shared_protocol_catalog() {
        let names: Vec<&str> = LayoutEnum::all().iter().map(|layout| layout.0).collect();
        let catalog: Vec<&str> = CANONICAL_LAYOUTS.iter().map(|row| row.name).collect();
        assert_eq!(names, catalog);
    }

    /// Round-tripping every wire identifier is what makes a bar's layout pill
    /// land on the layout it drew.
    #[test]
    fn every_protocol_id_round_trips_through_the_layout_it_names() {
        for row in CANONICAL_LAYOUTS {
            let layout = LayoutEnum::from(row.id.0);
            assert_eq!(layout.0, row.name);
            assert_eq!(layout.protocol_id(), Some(row.id.0));
            assert_eq!(layout.symbol(), row.symbol);
            assert_eq!(layout.label(), row.label);
            assert_eq!(LayoutEnum::from_name(row.name), Some(&layout));
        }
    }

    /// A bar built against a newer catalog must not be able to push this
    /// compositor into a layout it has no arrangement for.
    #[test]
    fn an_unknown_protocol_id_resolves_to_no_layout_at_all() {
        assert_eq!(LayoutEnum::from(u32::MAX), LayoutEnum::ANY);
        assert_eq!(
            LayoutEnum::from(CANONICAL_LAYOUTS.len() as u32 + 1),
            LayoutEnum::ANY
        );
        assert_eq!(LayoutEnum::ANY.protocol_id(), None);
    }

    #[test]
    fn test_layout_enum_is_tile() {
        assert!(LayoutEnum::TILE.is_tile());
        assert!(LayoutEnum::FIBONACCI.is_tile());
        assert!(LayoutEnum::GRID.is_tile());
        assert!(!LayoutEnum::FLOAT.is_tile());
        assert!(!LayoutEnum::MONOCLE.is_tile());
    }

    #[test]
    fn test_layout_enum_is_float() {
        assert!(LayoutEnum::FLOAT.is_float());
        assert!(!LayoutEnum::TILE.is_float());
    }

    #[test]
    fn test_layout_enum_is_monocle() {
        assert!(LayoutEnum::MONOCLE.is_monocle());
        assert!(LayoutEnum::FULLSCREEN.is_monocle());
        assert!(!LayoutEnum::TILE.is_monocle());
    }

    #[test]
    fn test_layout_enum_is_fullscreen_layout() {
        assert!(LayoutEnum::FULLSCREEN.is_fullscreen_layout());
        assert!(!LayoutEnum::MONOCLE.is_fullscreen_layout());
    }

    #[test]
    fn test_layout_enum_cycle_next_wraps() {
        // Float is the last in CYCLE; next should wrap to TILE
        let next = LayoutEnum::FLOAT.cycle_next();
        assert_eq!(next, &LayoutEnum::TILE);
    }

    #[test]
    fn test_layout_enum_cycle_prev_wraps() {
        // TILE is the first in CYCLE; prev should wrap to FLOAT
        let prev = LayoutEnum::TILE.cycle_prev();
        assert_eq!(prev, &LayoutEnum::FLOAT);
    }

    #[test]
    fn test_layout_enum_cycle_next_from_tile() {
        let next = LayoutEnum::TILE.cycle_next();
        assert_eq!(next, &LayoutEnum::FIBONACCI);
    }

    #[test]
    fn test_layout_enum_from_u32_known() {
        assert_eq!(LayoutEnum::from(0), LayoutEnum::TILE);
        assert_eq!(LayoutEnum::from(1), LayoutEnum::FLOAT);
        assert_eq!(LayoutEnum::from(2), LayoutEnum::MONOCLE);
        assert_eq!(LayoutEnum::from(6), LayoutEnum::GRID);
    }

    #[test]
    fn test_layout_enum_from_u32_unknown() {
        assert_eq!(LayoutEnum::from(99), LayoutEnum::ANY);
    }

    // -----------------------------------------------------------------------
    // calculate_tile
    // -----------------------------------------------------------------------

    #[test]
    fn test_tile_empty_clients() {
        let p = params(1920, 1080);
        let result = calculate_tile::<u32>(&p, &[]);
        assert!(result.is_empty());
    }

    #[test]
    fn test_tile_single_client_fills_screen() {
        let p = params(1920, 1080);
        let clients = [client(1, 1.0)];
        let result = calculate_tile(&p, &clients);
        assert_eq!(result.len(), 1);
        let r = result[0].rect;
        assert_eq!(r.x, 0);
        assert_eq!(r.y, 0);
        // width = screen_w - border2 (2*1=2)
        assert_eq!(r.w, 1920 - 2);
        assert_eq!(r.h, 1080 - 2);
    }

    #[test]
    fn test_tile_master_and_stack() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 1920, 1080),
            n_master: 1,
            m_fact: 0.5,
            gap: 0,
        };
        let clients = [client(1, 1.0), client(2, 1.0)];
        let result = calculate_tile(&p, &clients);
        assert_eq!(result.len(), 2);
        let master = result[0].rect;
        let stack = result[1].rect;
        // master on the left, stack on the right
        assert!(master.x < stack.x, "master should be left of stack");
        // Both should have the same height (within rounding)
        assert!((master.h - stack.h).abs() <= 2);
    }

    #[test]
    fn test_tile_keys_preserved() {
        let p = params(1920, 1080);
        let clients = [client(42, 1.0), client(99, 1.0)];
        let result = calculate_tile(&p, &clients);
        assert_eq!(result[0].key, 42);
        assert_eq!(result[1].key, 99);
    }

    #[test]
    fn test_tile_no_overlap_between_master_and_stack() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 1920, 1080),
            n_master: 1,
            m_fact: 0.55,
            gap: 4,
        };
        let clients = [client(1, 1.0), client(2, 1.0)];
        let result = calculate_tile(&p, &clients);
        let master = result[0].rect;
        let stack = result[1].rect;
        // Right edge of master must not exceed left edge of stack
        let master_right = master.x + master.w + 2; // +border
        assert!(
            master_right <= stack.x,
            "master and stack should not overlap"
        );
    }

    #[test]
    fn test_tile_portrait_uses_top_bottom_split() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 900, 1600),
            n_master: 1,
            m_fact: 0.5,
            gap: 10,
        };
        let clients = [client(1, 1.0), client(2, 1.0)];
        let result = calculate_tile(&p, &clients);

        assert_eq!(result.len(), 2);
        assert!(result[0].rect.y < result[1].rect.y);
        assert_eq!(result[0].rect.x, result[1].rect.x);
    }

    #[test]
    fn test_tile_zero_master_stays_on_screen() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 1000, 700),
            n_master: 0,
            m_fact: 0.55,
            gap: 8,
        };
        let clients = [client(1, 1.0), client(2, 2.0)];
        let result = calculate_tile(&p, &clients);

        assert_eq!(result.len(), 2);
        for res in &result {
            assert!(res.rect.x >= 0);
            assert!(res.rect.x + res.rect.w <= 1000);
            assert!(res.rect.w > 0 && res.rect.h > 0);
        }
        assert!(result[1].rect.h > result[0].rect.h);
    }

    // -----------------------------------------------------------------------
    // calculate_monocle
    // -----------------------------------------------------------------------

    #[test]
    fn test_monocle_empty() {
        let p = params(1920, 1080);
        assert!(calculate_monocle::<u32>(&p, &[]).is_empty());
    }

    #[test]
    fn test_monocle_all_clients_same_rect() {
        let p = params(1920, 1080);
        let clients = [client(1, 1.0), client(2, 1.0), client(3, 1.0)];
        let result = calculate_monocle(&p, &clients);
        assert_eq!(result.len(), 3);
        // All windows get the same rect in monocle
        let r0 = result[0].rect;
        for r in &result {
            assert_eq!(r.rect, r0);
        }
    }

    #[test]
    fn test_monocle_fills_screen() {
        let p = params(1920, 1080);
        let clients = [client(7, 1.0)];
        let result = calculate_monocle(&p, &clients);
        let r = result[0].rect;
        assert_eq!(r.x, 0);
        assert_eq!(r.y, 0);
        assert_eq!(r.w, 1920 - 2); // border2
        assert_eq!(r.h, 1080 - 2);
    }

    // -----------------------------------------------------------------------
    // calculate_fibonacci
    // -----------------------------------------------------------------------

    #[test]
    fn test_fibonacci_empty() {
        let p = params(1920, 1080);
        assert!(calculate_fibonacci::<u32>(&p, &[]).is_empty());
    }

    #[test]
    fn test_fibonacci_single_fills_screen() {
        let p = params(1920, 1080);
        let clients = [client(1, 1.0)];
        let result = calculate_fibonacci(&p, &clients);
        assert_eq!(result.len(), 1);
        let r = result[0].rect;
        assert_eq!(r.w, 1920 - 2);
        assert_eq!(r.h, 1080 - 2);
    }

    #[test]
    fn test_fibonacci_multiple_produces_correct_count() {
        let p = params(1920, 1080);
        let clients: Vec<_> = (0..4).map(|i| client(i, 1.0)).collect();
        let result = calculate_fibonacci(&p, &clients);
        assert_eq!(result.len(), 4);
    }

    #[test]
    fn test_fibonacci_keys_preserved() {
        let p = params(1920, 1080);
        let clients = [client(10, 1.0), client(20, 1.0)];
        let result = calculate_fibonacci(&p, &clients);
        assert_eq!(result[0].key, 10);
        assert_eq!(result[1].key, 20);
    }

    #[test]
    fn test_fibonacci_master_uses_client_factors() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 1200, 900),
            n_master: 2,
            m_fact: 0.5,
            gap: 0,
        };
        let clients = [client(1, 2.0), client(2, 1.0), client(3, 1.0)];
        let result = calculate_fibonacci(&p, &clients);

        assert_eq!(result.len(), 3);
        assert!(result[0].rect.h > result[1].rect.h);
    }

    // -----------------------------------------------------------------------
    // calculate_grid
    // -----------------------------------------------------------------------

    #[test]
    fn test_grid_single_fills_screen() {
        let p = params(1920, 1080);
        let clients = [client(1, 1.0)];
        let result = calculate_grid(&p, &clients);
        assert_eq!(result.len(), 1);
    }

    #[test]
    fn test_grid_four_clients_two_by_two() {
        let p = params(1920, 1080);
        let clients: Vec<_> = (0..4).map(|i| client(i, 1.0)).collect();
        let result = calculate_grid(&p, &clients);
        assert_eq!(result.len(), 4);
        // All rects should be non-zero
        for r in &result {
            assert!(r.rect.w > 0 && r.rect.h > 0);
        }
    }

    #[test]
    fn test_grid_fills_work_area_flush() {
        // 整除余数由行尾/底行吸收：网格必须与可用区边缘齐平
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 1601, 999),
            n_master: 1,
            m_fact: 0.55,
            gap: 28,
        };
        for n in 1..=7 {
            let clients: Vec<_> = (0..n)
                .map(|key| LayoutClient {
                    key,
                    factor: 1.0,
                    border_w: 0,
                })
                .collect();
            let result = calculate_grid(&p, &clients);
            let right = result.iter().map(|r| r.rect.x + r.rect.w).max().unwrap();
            let bottom = result.iter().map(|r| r.rect.y + r.rect.h).max().unwrap();
            assert_eq!(right, 1601 - 28, "n={} right edge should be flush", n);
            assert_eq!(bottom, 999 - 28, "n={} bottom edge should be flush", n);
        }
    }

    #[test]
    fn test_tatami_groups_fill_work_area_flush() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 1601, 999),
            n_master: 1,
            m_fact: 0.55,
            gap: 28,
        };
        let clients: Vec<_> = (0..10)
            .map(|key| LayoutClient {
                key,
                factor: 1.0,
                border_w: 0,
            })
            .collect();
        let result = calculate_tatami(&p, &clients);
        let bottom = result.iter().map(|r| r.rect.y + r.rect.h).max().unwrap();
        assert_eq!(bottom, 999 - 28);
    }

    #[test]
    fn test_tatami_every_pattern_fills_work_area_flush() {
        // An odd usable width/height minus the gap must not leave a 1px
        // wallpaper strip: the 2- and 4-window patterns have to hand the
        // integer-division remainder to their right column / bottom row just
        // like the 3-window pattern and the 5+ groups do.
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 1601, 999),
            n_master: 1,
            m_fact: 0.55,
            gap: 28,
        };
        for n in 1..=10 {
            let clients: Vec<_> = (0..n)
                .map(|key| LayoutClient {
                    key,
                    factor: 1.0,
                    border_w: 0,
                })
                .collect();
            let result = calculate_tatami(&p, &clients);
            assert_eq!(result.len(), n as usize);
            let right = result.iter().map(|r| r.rect.x + r.rect.w).max().unwrap();
            let bottom = result.iter().map(|r| r.rect.y + r.rect.h).max().unwrap();
            assert_eq!(right, 1601 - 28, "n={} right edge should be flush", n);
            assert_eq!(bottom, 999 - 28, "n={} bottom edge should be flush", n);
        }
    }

    #[test]
    fn incomplete_grid_row_uses_its_own_width_and_keeps_remainders() {
        let p = LayoutParams {
            screen_area: Rect::new(-1921, -100, 1921, 1081),
            gap: 8,
            ..params(1921, 1081)
        };
        let grid = calculate_grid(&p, &borderless_clients(5));
        assert_eq!(grid[0].rect, Rect::new(-1913, -92, 629, 528));
        assert_eq!(grid[2].rect, Rect::new(-639, -92, 631, 528));
        assert_eq!(grid[3].rect, Rect::new(-1913, 444, 948, 529));
        assert_eq!(grid[4].rect, Rect::new(-957, 444, 949, 529));
    }

    #[test]
    fn grid_uses_all_available_pixels_before_overlapping_windows() {
        for (w, h, count) in [
            (6, 2, 11),
            (5, 5, 21),
            (4, 7, 25),
            (3, 2, 9),
            (740, 740, 761),
        ] {
            let p = LayoutParams {
                screen_area: Rect::new(-120, 130, w + 40, h + 40),
                gap: 20,
                ..params(w, h)
            };
            let area = usable_area(p.screen_area, p.gap);
            let grid = calculate_grid(&p, &borderless_clients(count));
            assert_eq!(grid.len(), count as usize);
            for (index, cell) in grid.iter().enumerate() {
                assert_inside(cell.rect, area);
                assert_eq!(cell.key as usize, index);
                if index < (w * h) as usize {
                    for previous in &grid[..index] {
                        let a = previous.rect;
                        let b = cell.rect;
                        assert!(a.x + a.w <= b.x || a.y + a.h <= b.y, "{a:?} overlaps {b:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn grid_fits_inner_gaps_for_dense_and_incomplete_rows() {
        for (screen, gap) in [
            (Rect::new(0, 0, 100, 100), 30),
            (Rect::new(-200, 150, 110, 90), 25),
            (Rect::new(10, -50, 120, 120), 55),
        ] {
            let params = LayoutParams {
                screen_area: screen,
                n_master: 1,
                m_fact: 0.55,
                gap,
            };
            let area = usable_area(screen, gap);
            for count in 1..=50 {
                let clients: Vec<_> = (0..count)
                    .map(|key| LayoutClient {
                        key,
                        factor: 1.0,
                        border_w: 0,
                    })
                    .collect();
                let result = calculate_grid(&params, &clients);
                assert_eq!(result.len(), clients.len());
                for (index, item) in result.iter().enumerate() {
                    assert_eq!(item.key, index);
                    let rect = item.rect;
                    assert!(rect.w > 0 && rect.h > 0);
                    assert!(rect.x >= area.x && rect.y >= area.y);
                    assert!(
                        rect.x + rect.w <= area.x + area.w,
                        "count={count}: {rect:?}"
                    );
                    assert!(
                        rect.y + rect.h <= area.y + area.h,
                        "count={count}: {rect:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn tatami_fits_inner_gaps_for_every_small_pattern() {
        for (screen, gap) in [
            (Rect::new(0, 0, 100, 100), 30),
            (Rect::new(-200, 150, 110, 90), 25),
            (Rect::new(10, -50, 120, 120), 55),
        ] {
            let params = LayoutParams {
                screen_area: screen,
                n_master: 1,
                m_fact: 0.55,
                gap,
            };
            let area = usable_area(screen, gap);
            for count in 1..=10 {
                let clients: Vec<_> = (0..count)
                    .map(|key| LayoutClient {
                        key,
                        factor: 1.0,
                        border_w: 0,
                    })
                    .collect();
                let result = calculate_tatami(&params, &clients);
                assert_eq!(result.len(), clients.len());
                for item in result {
                    let rect = item.rect;
                    assert!(rect.w > 0 && rect.h > 0);
                    assert!(rect.x >= area.x && rect.y >= area.y);
                    assert!(
                        rect.x + rect.w <= area.x + area.w,
                        "count={count}: {rect:?}"
                    );
                    assert!(
                        rect.y + rect.h <= area.y + area.h,
                        "count={count}: {rect:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_bstack_dense_stack_wraps_to_second_row() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 1600, 1000),
            n_master: 1,
            m_fact: 0.55,
            gap: 10,
        };
        let clients: Vec<_> = (0..7).map(|i| client(i, 1.0)).collect();
        let result = calculate_bstack(&p, &clients);

        assert_eq!(result.len(), 7);
        let first_stack_y = result[1].rect.y;
        assert!(
            result.iter().skip(2).any(|res| res.rect.y > first_stack_y),
            "dense bottom stack should wrap instead of staying in one row"
        );
    }

    #[test]
    fn test_bstack_master_uses_client_factors() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 1600, 900),
            n_master: 2,
            m_fact: 0.55,
            gap: 0,
        };
        let clients = [client(1, 2.0), client(2, 1.0), client(3, 1.0)];
        let result = calculate_bstack(&p, &clients);

        assert_eq!(result.len(), 3);
        assert!(result[0].rect.w > result[1].rect.w);
    }

    #[test]
    fn test_bstack_stack_uses_client_factors() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 1600, 900),
            n_master: 1,
            m_fact: 0.55,
            gap: 0,
        };
        let clients = [client(1, 1.0), client(2, 2.0), client(3, 1.0)];
        let result = calculate_bstack(&p, &clients);

        assert_eq!(result.len(), 3);
        assert!(result[1].rect.w > result[2].rect.w);
    }

    #[test]
    fn test_bstack_zero_master_falls_back_to_grid() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 900, 700),
            n_master: 0,
            m_fact: 0.55,
            gap: 8,
        };
        let clients: Vec<_> = (0..3).map(|i| client(i, 1.0)).collect();
        let bstack = calculate_bstack(&p, &clients);
        let grid = calculate_grid(&p, &clients);

        assert_eq!(bstack.len(), grid.len());
        assert_eq!(bstack[0].rect, grid[0].rect);
    }

    #[test]
    fn test_centered_master_portrait_uses_top_bottom_split() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 900, 1600),
            n_master: 1,
            m_fact: 0.55,
            gap: 10,
        };
        let clients: Vec<_> = (0..4).map(|i| client(i, 1.0)).collect();
        let result = calculate_centered_master(&p, &clients);

        assert_eq!(result.len(), 4);
        assert!(result[0].rect.y < result[1].rect.y);
        assert_eq!(result[0].rect.x, result[1].rect.x);
    }

    #[test]
    fn test_centered_master_uses_column_factors() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 1600, 900),
            n_master: 2,
            m_fact: 0.5,
            gap: 0,
        };
        let clients = [
            client(1, 2.0),
            client(2, 1.0),
            client(3, 3.0),
            client(4, 1.0),
            client(5, 1.0),
        ];
        let result = calculate_centered_master(&p, &clients);

        assert_eq!(result.len(), 5);
        let by_key = |key| result.iter().find(|res| res.key == key).unwrap().rect;
        assert!(by_key(1).h > by_key(2).h);
        assert!(by_key(3).h > by_key(5).h);
    }

    #[test]
    fn test_centered_columns_lone_stack_window_takes_whole_side() {
        // With exactly one stack window there is nothing to put in the second
        // side column, so reserving it would leave a band of bare wallpaper.
        // Both three-column layouts fall back to a master | stack split that
        // spans the whole usable width without overlap.
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 1920, 1080),
            n_master: 1,
            m_fact: 0.55,
            gap: 8,
        };
        let clients: Vec<_> = (0..2)
            .map(|key| LayoutClient {
                key,
                factor: 1.0,
                border_w: 0,
            })
            .collect();
        for (name, result) in [
            ("centeredmaster", calculate_centered_master(&p, &clients)),
            ("threecol", calculate_three_col(&p, &clients)),
        ] {
            assert_eq!(result.len(), 2, "{name}");
            let master = result.iter().find(|r| r.key == 0).unwrap().rect;
            let stack = result.iter().find(|r| r.key == 1).unwrap().rect;
            assert_eq!(master.x, 8, "{name}: master starts at the left edge");
            assert_eq!(
                stack.x,
                master.x + master.w + 8,
                "{name}: stack sits one gap right of the master"
            );
            assert_eq!(
                stack.x + stack.w,
                1920 - 8,
                "{name}: stack reaches the right edge"
            );
            assert_eq!(master.y, 8, "{name}");
            assert_eq!(stack.y, 8, "{name}");
            assert_eq!(master.h, 1080 - 16, "{name}");
            assert_eq!(stack.h, 1080 - 16, "{name}");
            assert!(master.w > stack.w, "{name}: m_fact 0.55 favours the master");
        }
    }

    #[test]
    fn test_centered_master_zero_master_falls_back_to_grid() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 1200, 800),
            n_master: 0,
            m_fact: 0.55,
            gap: 8,
        };
        let clients: Vec<_> = (0..4).map(|i| client(i, 1.0)).collect();
        let centered = calculate_centered_master(&p, &clients);
        let grid = calculate_grid(&p, &clients);

        assert_eq!(centered.len(), grid.len());
        assert_eq!(centered[0].rect, grid[0].rect);
    }

    #[test]
    fn test_deck_offsets_stack_previews() {
        let p = params(1200, 800);
        let clients: Vec<_> = (0..4).map(|i| client(i, 1.0)).collect();
        let result = calculate_deck(&p, &clients);

        assert_eq!(result.len(), 4);
        assert!(result[2].rect.x > result[1].rect.x);
        assert!(result[2].rect.y > result[1].rect.y);
    }

    #[test]
    fn test_deck_master_uses_client_factors() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 1200, 800),
            n_master: 2,
            m_fact: 0.55,
            gap: 0,
        };
        let clients = [client(1, 2.0), client(2, 1.0), client(3, 1.0)];
        let result = calculate_deck(&p, &clients);

        assert_eq!(result.len(), 3);
        assert!(result[0].rect.h > result[1].rect.h);
    }

    #[test]
    fn test_deck_portrait_uses_top_master_bottom_deck() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 900, 1600),
            n_master: 1,
            m_fact: 0.5,
            gap: 10,
        };
        let clients: Vec<_> = (0..3).map(|i| client(i, 1.0)).collect();
        let result = calculate_deck(&p, &clients);

        assert_eq!(result.len(), 3);
        assert!(result[0].rect.y < result[1].rect.y);
        assert!(result[2].rect.x > result[1].rect.x);
    }

    #[test]
    fn test_deck_zero_master_stays_on_screen() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 900, 700),
            n_master: 0,
            m_fact: 0.55,
            gap: 8,
        };
        let clients: Vec<_> = (0..3).map(|i| client(i, 1.0)).collect();
        let result = calculate_deck(&p, &clients);

        assert_eq!(result.len(), 3);
        for res in result {
            assert!(res.rect.x >= 0);
            assert!(res.rect.y >= 0);
            assert!(res.rect.x + res.rect.w <= 900);
            assert!(res.rect.y + res.rect.h <= 700);
        }
    }

    #[test]
    fn test_three_col_portrait_uses_top_bottom_split() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 900, 1600),
            n_master: 1,
            m_fact: 0.55,
            gap: 10,
        };
        let clients: Vec<_> = (0..4).map(|i| client(i, 1.0)).collect();
        let result = calculate_three_col(&p, &clients);

        assert_eq!(result.len(), 4);
        assert!(result[0].rect.y < result[1].rect.y);
        assert_eq!(result[0].rect.x, result[1].rect.x);
    }

    #[test]
    fn test_three_col_uses_column_factors() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 1600, 900),
            n_master: 2,
            m_fact: 0.5,
            gap: 0,
        };
        let clients = [
            client(1, 2.0),
            client(2, 1.0),
            client(3, 3.0),
            client(4, 1.0),
            client(5, 1.0),
        ];
        let result = calculate_three_col(&p, &clients);

        assert_eq!(result.len(), 5);
        let by_key = |key| result.iter().find(|res| res.key == key).unwrap().rect;
        assert!(by_key(1).h > by_key(2).h);
        assert!(by_key(3).h > by_key(5).h);
    }

    #[test]
    fn test_three_col_zero_master_falls_back_to_grid() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 1200, 800),
            n_master: 0,
            m_fact: 0.55,
            gap: 8,
        };
        let clients: Vec<_> = (0..4).map(|i| client(i, 1.0)).collect();
        let three_col = calculate_three_col(&p, &clients);
        let grid = calculate_grid(&p, &clients);

        assert_eq!(three_col.len(), grid.len());
        assert_eq!(three_col[0].rect, grid[0].rect);
    }

    #[test]
    fn test_tatami_dense_falls_back_to_adaptive_grid() {
        let p = params(1600, 900);
        let clients: Vec<_> = (0..12).map(|i| client(i, 1.0)).collect();
        let tatami = calculate_tatami(&p, &clients);
        let grid = calculate_grid(&p, &clients);

        assert_eq!(tatami.len(), grid.len());
        assert_eq!(tatami[0].rect, grid[0].rect);
    }

    #[test]
    fn test_layouts_keep_positive_rects_with_huge_gap() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 120, 90),
            n_master: 1,
            m_fact: 0.55,
            gap: 80,
        };
        let clients: Vec<_> = (0..4).map(|i| client(i, 1.0)).collect();
        let layouts = [
            calculate_tile(&p, &clients),
            calculate_monocle(&p, &clients),
            calculate_fibonacci(&p, &clients),
            calculate_centered_master(&p, &clients),
            calculate_bstack(&p, &clients),
            calculate_grid(&p, &clients),
            calculate_deck(&p, &clients),
            calculate_three_col(&p, &clients),
            calculate_tatami(&p, &clients),
            calculate_vstack(&p, &clients),
        ];

        for layout in layouts {
            assert_eq!(layout.len(), clients.len());
            for res in layout {
                assert!(res.rect.w > 0 && res.rect.h > 0);
            }
        }
    }

    #[test]
    fn a_huge_n_master_does_not_overflow_signed_stack_count() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 800, 600),
            n_master: 1 << 31,
            m_fact: 0.55,
            gap: 0,
        };
        let clients = vec![client(1, 1.0), client(2, 1.0)];
        let layouts = [
            calculate_centered_master(&p, &clients),
            calculate_bstack(&p, &clients),
            calculate_tile(&p, &clients),
            calculate_deck(&p, &clients),
        ];
        for layout in layouts {
            assert_eq!(layout.len(), clients.len());
            for res in layout {
                assert!(res.rect.w > 0 && res.rect.h > 0);
            }
        }
    }

    #[test]
    fn extreme_client_borders_collapse_safely_to_one_pixel() {
        let p = params(1920, 1080);
        let clients = [LayoutClient {
            key: 1,
            factor: 1.0,
            border_w: i32::MAX,
        }];

        let result = calculate_monocle(&p, &clients);

        assert_eq!(result[0].rect, Rect::new(0, 0, 1, 1));
    }

    // -----------------------------------------------------------------------
    // calculate_vstack
    // -----------------------------------------------------------------------

    #[test]
    fn vstack_keeps_dense_cards_inside_tiny_and_offset_outputs() {
        for (width, height) in [(1, 1), (32, 24), (320, 240), (1920, 1080)] {
            for gap in [0, 8, 80, i32::MAX] {
                for count in [1, 2, 5, 30, 100] {
                    let p = LayoutParams {
                        screen_area: Rect::new(-500, 200, width, height),
                        n_master: 1,
                        m_fact: 0.55,
                        gap,
                    };
                    let clients: Vec<_> = (0..count)
                        .map(|key| LayoutClient {
                            key,
                            factor: 1.0,
                            border_w: 0,
                        })
                        .collect();
                    for result in calculate_vstack(&p, &clients) {
                        let r = result.rect;
                        assert!(
                            r.x >= -500 && r.y >= 200,
                            "offscreen origin for {width}x{height}, gap {gap}, count {count}"
                        );
                        assert!(
                            r.x + r.w <= -500 + width && r.y + r.h <= 200 + height,
                            "offscreen edge for {width}x{height}, gap {gap}, count {count}"
                        );
                        assert!(r.w > 0 && r.h > 0);
                    }
                }
            }
        }
    }

    #[test]
    fn vstack_saturates_extreme_origins_and_borders() {
        for origin in [i32::MIN, i32::MAX] {
            for border_w in [i32::MIN, i32::MAX] {
                let p = LayoutParams {
                    screen_area: Rect::new(origin, origin, 1920, 1080),
                    n_master: 1,
                    m_fact: 0.55,
                    gap: 8,
                };
                let clients = [LayoutClient {
                    key: 0,
                    factor: 1.0,
                    border_w,
                }; 10];
                for result in calculate_vstack(&p, &clients) {
                    assert!(result.rect.w > 0 && result.rect.h > 0);
                }
            }
        }
    }

    #[test]
    fn test_vstack_single_fills_screen() {
        let p = params(1920, 1080);
        let clients = [client(1, 1.0)];
        let result = calculate_vstack(&p, &clients);
        assert_eq!(result.len(), 1);
        let r = result[0].rect;
        assert!(r.w > 0 && r.h > 0);
    }

    #[test]
    fn test_vstack_two_stacks_vertically() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 1920, 1080),
            n_master: 1,
            m_fact: 0.5,
            gap: 0,
        };
        let clients = [client(1, 1.0), client(2, 1.0)];
        let result = calculate_vstack(&p, &clients);
        assert_eq!(result.len(), 2);
    }

    #[test]
    fn test_vstack_many_windows_shrink() {
        let p = params(1920, 1080);
        let few_clients: Vec<_> = (0..5).map(|i| client(i, 1.0)).collect();
        let many_clients: Vec<_> = (0..10).map(|i| client(i, 1.0)).collect();

        let few = calculate_vstack(&p, &few_clients);
        let many = calculate_vstack(&p, &many_clients);

        assert!(many[0].rect.w < few[0].rect.w);
        assert!(many[0].rect.h < few[0].rect.h);
    }

    // -----------------------------------------------------------------------
    // calculate_scrolling
    // -----------------------------------------------------------------------

    #[test]
    fn scrolling_projects_reordered_keys_with_live_weights_and_borders() {
        use std::cell::Cell;
        let layout = LayoutParams {
            screen_area: Rect::new(-1000, 20, 1000, 600),
            m_fact: 0.5,
            gap: 10,
            n_master: 1,
        };
        let columns = [vec![2], vec![1, 0]];
        let reads = Cell::new(0);
        let (windows, viewport) =
            calculate_scrolling_by(&layout, &[0.5, 1.5], &columns, 1, |&key| {
                if key == 2 {
                    reads.set(reads.get() + 1);
                }
                LayoutClient {
                    key,
                    factor: if key == 1 { 2.0 } else { 1.0 },
                    border_w: if key == 0 { 0 } else { 2 },
                }
            });
        assert_eq!(reads.get(), 1);
        assert_eq!(viewport, 135.0);
        assert_eq!(
            windows.iter().map(|w| (w.key, w.rect)).collect::<Vec<_>>(),
            [
                (2, Rect::new(-1135, 30, 246, 576)),
                (1, Rect::new(-875, 30, 746, 376)),
                (0, Rect::new(-875, 420, 750, 190)),
            ],
        );
    }

    #[test]
    fn test_scrolling_column_uses_client_factors() {
        let p = ScrollingParams {
            screen_area: Rect::new(0, 0, 1000, 600),
            column_width_ratio: 0.5,
            column_width_factors: Vec::new(),
            gap: 0,
            viewport_x: 0.0,
        };
        let columns = vec![vec![client(1, 2.0), client(2, 1.0)]];

        let (result, _) = calculate_scrolling(&p, &columns, 0);

        assert_eq!(result.len(), 2);
        assert!(
            result[0].rect.h > result[1].rect.h,
            "larger factor should receive more column height"
        );
        assert!((result[0].rect.h - 398).abs() <= 2);
        assert!((result[1].rect.h - 198).abs() <= 2);
    }

    #[test]
    fn test_scrolling_centers_focused_column() {
        let p = ScrollingParams {
            screen_area: Rect::new(0, 0, 1000, 600),
            column_width_ratio: 0.5,
            column_width_factors: Vec::new(),
            gap: 10,
            viewport_x: 0.0,
        };
        let columns = vec![vec![client(1, 1.0)], vec![client(2, 1.0)]];

        let (result, viewport_x) = calculate_scrolling(&p, &columns, 1);

        assert!((viewport_x - 260.0).abs() < 1e-6);
        let focused = result.iter().find(|res| res.key == 2).unwrap().rect;
        assert_eq!(focused.x, 250);
    }

    #[test]
    fn test_scrolling_supports_per_column_widths() {
        let p = ScrollingParams {
            screen_area: Rect::new(0, 0, 1000, 600),
            column_width_ratio: 0.4,
            column_width_factors: vec![1.0, 1.5, 0.5],
            gap: 10,
            viewport_x: 0.0,
        };
        let columns = vec![
            vec![client(1, 1.0)],
            vec![client(2, 1.0)],
            vec![client(3, 1.0)],
        ];

        let (result, _) = calculate_scrolling(&p, &columns, 0);

        let first = result.iter().find(|res| res.key == 1).unwrap().rect;
        let second = result.iter().find(|res| res.key == 2).unwrap().rect;
        let third = result.iter().find(|res| res.key == 3).unwrap().rect;
        assert_eq!(first.w, 398);
        assert_eq!(second.w, 598);
        assert_eq!(third.w, 198);
        assert_eq!(second.x - first.x, 410);
        assert_eq!(third.x - second.x, 610);
    }

    #[test]
    fn test_scrolling_centers_variable_width_focused_column() {
        let p = ScrollingParams {
            screen_area: Rect::new(0, 0, 1000, 600),
            column_width_ratio: 0.4,
            column_width_factors: vec![1.0, 1.5],
            gap: 10,
            viewport_x: 0.0,
        };
        let columns = vec![vec![client(1, 1.0)], vec![client(2, 1.0)]];

        let (result, viewport_x) = calculate_scrolling(&p, &columns, 1);

        assert!((viewport_x - 210.0).abs() < 1e-6);
        let focused = result.iter().find(|res| res.key == 2).unwrap().rect;
        assert_eq!(focused.x, 200);
    }

    #[test]
    fn canonical_layouts_tolerate_extreme_gaps() {
        let clients: Vec<_> = (0..10).map(|key| client(key, 1.0)).collect();

        for gap in [i32::MAX, i32::MIN] {
            let params = LayoutParams {
                screen_area: Rect::new(100, 200, 320, 240),
                n_master: 1,
                m_fact: 0.55,
                gap,
            };

            for layout in LayoutEnum::all() {
                let results = match layout.0 {
                    "tile" => calculate_tile(&params, &clients),
                    "float" => continue,
                    "monocle" => calculate_monocle(&params, &clients),
                    "fibonacci" => calculate_fibonacci(&params, &clients),
                    "centeredmaster" => calculate_centered_master(&params, &clients),
                    "bstack" => calculate_bstack(&params, &clients),
                    "grid" => calculate_grid(&params, &clients),
                    "deck" => calculate_deck(&params, &clients),
                    "threecol" => calculate_three_col(&params, &clients),
                    "tatami" => calculate_tatami(&params, &clients),
                    "fullscreen" => calculate_fullscreen(&params, &clients),
                    "scrolling" => continue,
                    "vstack" => calculate_vstack(&params, &clients),
                    unknown => panic!("missing extreme-gap coverage for {unknown}"),
                };

                assert_eq!(results.len(), clients.len(), "{} with gap {gap}", layout.0);
                assert!(
                    results
                        .iter()
                        .all(|result| result.rect.w > 0 && result.rect.h > 0),
                    "{} produced a non-positive rectangle with gap {gap}",
                    layout.0
                );
            }
        }
    }

    #[test]
    fn scrolling_tolerates_extreme_gaps() {
        let columns = vec![
            vec![client(1, 1.0), client(2, 1.0)],
            vec![client(3, 1.0), client(4, 1.0)],
            vec![client(5, 1.0), client(6, 1.0)],
        ];

        for gap in [i32::MAX, i32::MIN] {
            let params = ScrollingParams {
                screen_area: Rect::new(100, 200, 320, 240),
                column_width_ratio: 0.5,
                column_width_factors: vec![1.0, 1.5, 0.5],
                gap,
                viewport_x: 0.0,
            };

            let (results, viewport_x) = calculate_scrolling(&params, &columns, 1);
            assert_eq!(results.len(), 6, "gap {gap}");
            assert!(viewport_x.is_finite(), "gap {gap}");
            assert!(
                results
                    .iter()
                    .all(|result| result.rect.w > 0 && result.rect.h > 0),
                "gap {gap} produced a non-positive rectangle"
            );
        }
    }

    #[test]
    fn scrolling_saturates_extreme_origins_offsets_and_borders() {
        let extreme_client = LayoutClient {
            key: 1,
            factor: 1.0,
            border_w: i32::MAX,
        };
        let columns = vec![vec![extreme_client; 4], vec![extreme_client; 4]];
        let params = ScrollingParams {
            screen_area: Rect::new(i32::MAX - 4, i32::MAX - 4, i32::MAX, i32::MAX),
            column_width_ratio: 1.0,
            column_width_factors: Vec::new(),
            gap: i32::MAX,
            viewport_x: 0.0,
        };

        let (results, viewport_x) = calculate_scrolling(&params, &columns, 1);

        assert_eq!(results.len(), 8);
        assert!(viewport_x.is_finite());
        assert!(results.iter().all(|result| {
            result.rect.y == i32::MAX && result.rect.w == 1 && result.rect.h == 1
        }));
    }

    fn borderless_clients(count: u32) -> Vec<LayoutClient<u32>> {
        (0..count)
            .map(|key| LayoutClient {
                key,
                factor: 1.0,
                border_w: 0,
            })
            .collect()
    }

    fn assert_inside(rect: Rect, area: Rect) {
        assert!(rect.w > 0 && rect.h > 0, "{rect:?}");
        assert!(rect.x >= area.x && rect.y >= area.y, "{rect:?} in {area:?}");
        assert!(
            i64::from(rect.x) + i64::from(rect.w) <= i64::from(area.x) + i64::from(area.w),
            "{rect:?} in {area:?}"
        );
        assert!(
            i64::from(rect.y) + i64::from(rect.h) <= i64::from(area.y) + i64::from(area.h),
            "{rect:?} in {area:?}"
        );
    }

    #[test]
    fn master_stack_splits_fit_large_gaps_on_offset_outputs() {
        let clients = borderless_clients(2);
        for (w, h) in [(86, 84), (84, 86), (81, 81)] {
            let p = LayoutParams {
                screen_area: Rect::new(-100, -250, w, h),
                gap: 40,
                ..params(w, h)
            };
            let area = usable_area(p.screen_area, p.gap);
            for results in [
                calculate_tile(&p, &clients),
                calculate_deck(&p, &clients),
                calculate_fibonacci(&p, &clients),
                calculate_centered_master(&p, &clients),
                calculate_three_col(&p, &clients),
                calculate_bstack(&p, &clients),
            ] {
                let (master, stack) = (results[0].rect, results[1].rect);
                assert_inside(master, area);
                assert_inside(stack, area);
                assert_eq!((master.x, master.y), (area.x, area.y));
                assert_eq!(stack.x + stack.w, area.x + area.w);
                assert_eq!(stack.y + stack.h, area.y + area.h);
                if area.w > 1 && area.h > 1 {
                    assert!(master.x + master.w <= stack.x || master.y + master.h <= stack.y);
                }
            }
        }
    }

    #[test]
    fn dense_layouts_overlap_inside_remaining_pixels() {
        let clients = borderless_clients(12);
        for (w, h) in [(43, 42), (42, 43), (41, 41)] {
            let p = LayoutParams {
                screen_area: Rect::new(-200, 100, w, h),
                n_master: 5,
                gap: 20,
                ..params(w, h)
            };
            let area = usable_area(p.screen_area, p.gap);
            for results in [
                calculate_tile(&p, &clients),
                calculate_deck(&p, &clients),
                calculate_fibonacci(&p, &clients),
                calculate_centered_master(&p, &clients),
                calculate_three_col(&p, &clients),
                calculate_bstack(&p, &clients),
            ] {
                assert_eq!(results.len(), clients.len());
                for result in results {
                    assert_inside(result.rect, area);
                }
            }
            let scrolling = ScrollingParams {
                screen_area: p.screen_area,
                column_width_ratio: 0.5,
                column_width_factors: Vec::new(),
                gap: p.gap,
                viewport_x: 0.0,
            };
            // Scrolling can exceed the output horizontally, but not vertically.
            let (results, _) = calculate_scrolling(&scrolling, std::slice::from_ref(&clients), 0);
            assert_eq!(results.len(), clients.len());
            let last = results.last().unwrap().rect;
            assert_eq!(last.y + last.h, area.y + area.h);
        }
    }

    #[test]
    fn fitting_inner_gap_reserves_content_and_handles_extremes() {
        assert_eq!(fitting_inner_gap(880, 14, 100), 66);
        assert_eq!(fitting_inner_gap(100, 3, 8), 8);
        assert_eq!(fitting_inner_gap(3, 3, 100), 0);
        assert_eq!(fitting_inner_gap(2, 3, 100), 0);
        assert_eq!(fitting_inner_gap(100, 0, 8), 0);
        assert_eq!(fitting_inner_gap(100, 1, 8), 0);
        assert_eq!(fitting_inner_gap(100, 3, -8), 0);
        assert_eq!(fitting_inner_gap(i32::MIN, 3, i32::MAX), 0);
        assert_eq!(fitting_inner_gap(i32::MAX, usize::MAX, i32::MAX), 0);
        assert_eq!(fitting_inner_gap(i32::MAX, 2, i32::MAX), i32::MAX - 2);
    }

    #[test]
    fn factor_rows_and_columns_fit_dense_inner_gaps() {
        // A 1920x1080 work area with 100px outer gaps leaves 880px vertically.
        // Rotate that extent too, so both helper cursors exercise fitted gaps.
        let clients = borderless_clients(14);
        let mut row = Vec::new();
        let mut column = Vec::new();
        push_factor_row(&mut row, &clients, -900, -200, 880, 1720, 100);
        push_factor_column(&mut column, &clients, -900, -200, 1720, 880, 100);
        for (i, (r, c)) in row.iter().zip(&column).enumerate() {
            assert_eq!(r.key, i as u32);
            assert_eq!(c.key, i as u32);
            assert_inside(r.rect, Rect::new(-900, -200, 880, 1720));
            assert_inside(c.rect, Rect::new(-900, -200, 1720, 880));
            if i > 0 {
                assert_eq!(r.rect.x - row[i - 1].rect.x - row[i - 1].rect.w, 66);
                assert_eq!(c.rect.y - column[i - 1].rect.y - column[i - 1].rect.h, 66);
            }
        }
        assert_eq!(row.last().unwrap().rect.x + row.last().unwrap().rect.w, -20);
        assert_eq!(
            column.last().unwrap().rect.y + column.last().unwrap().rect.h,
            680
        );
    }

    #[test]
    fn proportional_allocation_reserves_pixels_for_later_clients() {
        let clients: Vec<_> = [4.0, 0.25, 0.25]
            .into_iter()
            .enumerate()
            .map(|(key, factor)| LayoutClient {
                key,
                factor,
                border_w: 0,
            })
            .collect();
        let mut row = Vec::new();
        let mut column = Vec::new();
        push_factor_row(&mut row, &clients, 0, 0, 3, 10, 100);
        push_factor_column(&mut column, &clients, 0, 0, 10, 3, 100);
        for i in 0..3 {
            assert_eq!(row[i].rect, Rect::new(i as i32, 0, 1, 10));
            assert_eq!(column[i].rect, Rect::new(0, i as i32, 10, 1));
        }
    }

    #[test]
    fn factor_row_and_column_normal_geometry_is_unchanged() {
        let clients: Vec<_> = [2.0, 1.0, 1.0]
            .into_iter()
            .enumerate()
            .map(|(key, factor)| LayoutClient {
                key,
                factor,
                border_w: 0,
            })
            .collect();
        let mut row = Vec::new();
        let mut column = Vec::new();
        push_factor_row(&mut row, &clients, -100, -80, 100, 100, 8);
        push_factor_column(&mut column, &clients, -100, -80, 100, 100, 8);
        assert_eq!(
            row.iter().map(|r| r.rect).collect::<Vec<_>>(),
            vec![
                Rect::new(-100, -80, 42, 100),
                Rect::new(-50, -80, 21, 100),
                Rect::new(-21, -80, 21, 100),
            ]
        );
        assert_eq!(
            column.iter().map(|r| r.rect).collect::<Vec<_>>(),
            vec![
                Rect::new(-100, -80, 100, 42),
                Rect::new(-100, -30, 100, 21),
                Rect::new(-100, -1, 100, 21),
            ]
        );
    }

    #[test]
    fn fractional_factors_fill_rows_and_columns_without_rounding_holes() {
        let clients: Vec<_> = [0.25, 0.25, 0.7]
            .into_iter()
            .enumerate()
            .map(|(key, factor)| LayoutClient {
                key,
                factor,
                border_w: 0,
            })
            .collect();
        let mut row = Vec::new();
        let mut column = Vec::new();
        push_factor_row(&mut row, &clients, -100, -80, 100, 100, 0);
        push_factor_column(&mut column, &clients, -100, -80, 100, 100, 0);
        assert_eq!(
            row.iter().map(|r| r.rect.w).collect::<Vec<_>>(),
            [20, 21, 59]
        );
        assert_eq!(
            column.iter().map(|r| r.rect.h).collect::<Vec<_>>(),
            [20, 21, 59]
        );
        assert_eq!(row.last().unwrap().rect.x + row.last().unwrap().rect.w, 0);
        assert_eq!(
            column.last().unwrap().rect.y + column.last().unwrap().rect.h,
            20
        );
    }

    #[test]
    fn fractional_factors_fill_the_scrolling_column() {
        let p = ScrollingParams {
            screen_area: Rect::new(-100, -80, 100, 100),
            column_width_ratio: 0.5,
            column_width_factors: Vec::new(),
            gap: 0,
            viewport_x: 0.0,
        };
        let clients = [0.25, 0.25, 0.7]
            .into_iter()
            .enumerate()
            .map(|(key, factor)| LayoutClient {
                key,
                factor,
                border_w: 0,
            })
            .collect();
        let (results, _) = calculate_scrolling(&p, &[clients], 0);
        assert_eq!(
            results.iter().map(|r| r.rect.h).collect::<Vec<_>>(),
            [20, 21, 59]
        );
        let last = results.last().unwrap().rect;
        assert_eq!(last.y + last.h, p.screen_area.y + p.screen_area.h);
    }

    #[test]
    fn tile_and_fibonacci_master_columns_fit_fourteen_clients() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 1920, 1080),
            n_master: 14,
            m_fact: 0.55,
            gap: 100,
        };
        let clients = borderless_clients(14);
        let tile = calculate_tile(&p, &clients);
        let fibonacci = calculate_fibonacci(&p, &clients);
        for results in [&tile, &fibonacci] {
            assert_eq!(results.len(), 14);
            for (i, result) in results.iter().enumerate() {
                assert_eq!(result.key, i as u32);
                assert_inside(result.rect, Rect::new(100, 100, 1720, 880));
                if i > 0 {
                    let previous = results[i - 1].rect;
                    assert_eq!(result.rect.y - previous.y - previous.h, 66);
                }
            }
            let last = results.last().unwrap().rect;
            assert_eq!(last.y + last.h, 980);
        }
    }

    #[test]
    fn fibonacci_overlaps_remaining_clients_when_splits_run_out() {
        let p = LayoutParams {
            gap: 8,
            ..params(1920, 1080)
        };
        let clients = borderless_clients(30);
        let results = calculate_fibonacci(&p, &clients);
        assert_eq!(results.len(), 30);
        for (i, result) in results.iter().enumerate() {
            assert_eq!(result.key, i as u32);
            assert_inside(result.rect, Rect::new(8, 8, 1904, 1064));
        }
        let overlap_start = results
            .windows(2)
            .position(|pair| pair[0].rect == pair[1].rect)
            .expect("exhausted splits should leave overlapping clients");
        assert!(
            results[overlap_start..]
                .iter()
                .all(|r| r.rect == results[overlap_start].rect)
        );
    }

    #[test]
    fn fibonacci_stops_permanently_at_an_unsplittable_axis() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 100, 9),
            n_master: 0,
            m_fact: 0.5,
            gap: 3,
        };
        let results = calculate_fibonacci(&p, &borderless_clients(5));
        // Height 3 cannot fit gap 3 plus two pixels; width 94 could split,
        // but must not restart splitting on the next iteration's other axis.
        assert!(results.iter().all(|r| r.rect == Rect::new(3, 3, 94, 3)));
    }

    #[test]
    fn fibonacci_normal_geometry_is_unchanged() {
        let p = LayoutParams {
            screen_area: Rect::new(0, 0, 200, 120),
            n_master: 1,
            m_fact: 0.5,
            gap: 8,
        };
        let results = calculate_fibonacci(&p, &borderless_clients(4));
        assert_eq!(
            results.iter().map(|r| r.rect).collect::<Vec<_>>(),
            vec![
                Rect::new(8, 8, 88, 104),
                Rect::new(104, 8, 88, 48),
                Rect::new(104, 64, 40, 48),
                Rect::new(152, 64, 40, 48),
            ]
        );
    }

    #[test]
    fn scrolling_preserves_empty_columns_and_clamps_focus_to_the_last_column() {
        let p = ScrollingParams {
            screen_area: Rect::new(-1000, 100, 1000, 600),
            column_width_ratio: 0.4,
            column_width_factors: vec![1.0, 0.5, 1.5],
            gap: 10,
            viewport_x: 0.0,
        };
        let columns = vec![vec![client(1, 1.0)], vec![], vec![client(2, 1.0)]];
        let (results, viewport_x) = calculate_scrolling(&p, &columns, usize::MAX);
        assert_eq!(results.len(), 2);
        assert_eq!(viewport_x, 420.0);
        assert_eq!(results[0].rect, Rect::new(-1420, 110, 398, 578));
        assert_eq!(results[1].rect, Rect::new(-800, 110, 598, 578));
    }

    #[test]
    fn scrolling_column_spacing_is_independent_of_output_origin() {
        for origin in [-3000, -200, 0, 2000] {
            let p = ScrollingParams {
                screen_area: Rect::new(origin, 0, 1001, 600),
                column_width_ratio: 0.5,
                column_width_factors: Vec::new(),
                gap: 10,
                viewport_x: 0.0,
            };
            let columns = vec![vec![client(1, 1.0)], vec![client(2, 1.0)]];
            let (results, _) = calculate_scrolling(&p, &columns, 1);
            assert_eq!(
                results[1].rect.x - results[0].rect.x,
                510,
                "column spacing at origin {origin}"
            );
        }
    }

    #[test]
    fn bstack_and_centered_columns_stay_inside_tiny_areas() {
        for (width, height, gap) in [(100, 100, 30), (32, 24, 8), (32, 24, 10), (1920, 1080, 400)] {
            let screen = Rect::new(0, 0, width, height);
            for count in 3..=7 {
                let p = LayoutParams {
                    gap,
                    ..params(width, height)
                };
                let clients = borderless_clients(count);
                let area = usable_area(screen, bounded_gap(screen, gap));
                for (name, results) in [
                    ("bstack", calculate_bstack(&p, &clients)),
                    ("centeredmaster", calculate_centered_master(&p, &clients)),
                    ("threecol", calculate_three_col(&p, &clients)),
                ] {
                    assert_eq!(results.len(), count as usize, "{name}");
                    for result in &results {
                        assert!(
                            result.rect.w > 0 && result.rect.h > 0,
                            "{name} {:?}",
                            result.rect
                        );
                        assert_inside(result.rect, area);
                    }
                }
            }
        }
    }

    #[test]
    fn deck_previews_stay_inside_tiny_positive_areas() {
        for n_master in [0, 1] {
            let p = LayoutParams {
                n_master,
                gap: 8,
                ..params(32, 24)
            };
            let results = calculate_deck(&p, &borderless_clients(12));
            assert_eq!(results.len(), 12);
            for result in &results {
                assert_inside(result.rect, Rect::new(8, 8, 16, 8));
            }
            let stack = &results[n_master as usize..];
            let first = stack[0].rect;
            for result in stack {
                assert_inside(result.rect, first);
                assert_eq!(result.rect.x + result.rect.w, first.x + first.w);
                assert_eq!(result.rect.y + result.rect.h, first.y + first.h);
            }
            assert_eq!(stack[stack.len() - 1].rect, stack[stack.len() - 2].rect);
        }
    }

    #[test]
    fn deck_normal_preview_offsets_are_unchanged() {
        let mut results = Vec::new();
        push_deck_previews(&mut results, &borderless_clients(7), 10, 20, 200, 120, 8);
        for (i, result) in results.iter().enumerate() {
            let offset = i.min(5) as i32 * 8;
            assert_eq!(
                result.rect,
                Rect::new(10 + offset, 20 + offset, 200 - offset, 120 - offset)
            );
        }
    }

    #[test]
    fn scrolling_fits_each_columns_gap_without_changing_horizontal_geometry() {
        let p = ScrollingParams {
            screen_area: Rect::new(-1920, -500, 1920, 1080),
            column_width_ratio: 0.5,
            column_width_factors: vec![1.0, 1.5, 0.5],
            gap: 100,
            viewport_x: -999.0,
        };
        let columns = vec![
            borderless_clients(14),
            borderless_clients(2),
            borderless_clients(3),
        ];
        let (results, viewport) = calculate_scrolling(&p, &columns, 1);
        assert_eq!(results.len(), 19);
        assert_eq!(viewport, 820.0);
        let mut start = 0;
        for (column, (x, width, fitted_gap)) in
            columns
                .iter()
                .zip([(-2740, 960, 66), (-1680, 1440, 100), (-140, 480, 100)])
        {
            let column_results = &results[start..start + column.len()];
            for (i, result) in column_results.iter().enumerate() {
                assert_eq!(result.key, column[i].key);
                assert_eq!((result.rect.x, result.rect.w), (x, width));
                assert_inside(result.rect, Rect::new(x, -400, width, 880));
                if i > 0 {
                    let previous = column_results[i - 1].rect;
                    assert_eq!(result.rect.y - previous.y - previous.h, fitted_gap);
                }
            }
            let last = column_results.last().unwrap().rect;
            assert_eq!(last.y + last.h, 480);
            start += column.len();
        }
    }

    #[test]
    fn scrolling_reserves_later_clients_in_three_pixels() {
        let p = ScrollingParams {
            screen_area: Rect::new(-100, -20, 100, 3),
            column_width_ratio: 0.5,
            column_width_factors: Vec::new(),
            gap: 0,
            viewport_x: 0.0,
        };
        let column = [4.0, 0.25, 0.25]
            .into_iter()
            .enumerate()
            .map(|(key, factor)| LayoutClient {
                key,
                factor,
                border_w: 0,
            })
            .collect();
        let (results, viewport) = calculate_scrolling(&p, &[column], 0);
        assert_eq!(viewport, -25.0);
        for (i, result) in results.iter().enumerate() {
            assert_eq!(result.rect, Rect::new(-75, -20 + i as i32, 50, 1));
        }
    }

    #[test]
    fn scrolling_normal_vertical_geometry_is_unchanged() {
        let p = ScrollingParams {
            screen_area: Rect::new(-200, -50, 200, 120),
            column_width_ratio: 0.5,
            column_width_factors: Vec::new(),
            gap: 8,
            viewport_x: 0.0,
        };
        let mut clients = borderless_clients(3);
        clients[0].factor = 2.0;
        let (results, viewport) = calculate_scrolling(&p, &[clients], 0);
        assert_eq!(viewport, -50.0);
        assert_eq!(
            results.iter().map(|r| r.rect).collect::<Vec<_>>(),
            vec![
                Rect::new(-150, -42, 100, 44),
                Rect::new(-150, 10, 100, 22),
                Rect::new(-150, 40, 100, 22),
            ]
        );
    }
}
