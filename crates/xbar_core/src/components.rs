//! Toolkit-independent control styles for the header, edge panels and menus.
//! All measurements are logical pixels. Density is applied once by the host.
use crate::shell_palette::{Color, SemanticTokens, ShellPalette};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Interaction {
    #[default]
    Rest,
    Hover,
    Press,
    Disabled,
}

impl Interaction {
    pub const fn resolve(enabled: bool, hovered: bool, pressed: bool) -> Self {
        if !enabled {
            Self::Disabled
        } else if pressed {
            Self::Press
        } else if hovered {
            Self::Hover
        } else {
            Self::Rest
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ButtonStyle {
    pub top: Color,
    pub bottom: Color,
    pub ink: Color,
    pub rim: Color,
    /// Also used independently by flat icon buttons.
    pub wash: Option<Color>,
}

fn opacity(mut color: Color, factor: f32) -> Color {
    color[3] *= factor;
    color
}

impl ShellPalette {
    /// A selected control keeps its identity through hover and press. A
    /// contrasting label also allows light custom accents (Paper, Nord).
    pub fn button(self, selected: bool, interaction: Interaction) -> ButtonStyle {
        let (top, bottom, ink) = if selected {
            let [r, g, b, _] = self.accent;
            let linear = |v: f32| {
                if v <= 0.04045 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            let luminance = 0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b);
            let ink = if luminance > 0.179 {
                [0.0, 0.0, 0.0, 1.0]
            } else {
                [1.0; 4]
            };
            (self.accent, self.selection, ink)
        } else {
            (
                opacity(self.control_top, 0.44),
                opacity(self.control_bottom, 0.44),
                self.ink,
            )
        };
        let wash = match interaction {
            Interaction::Hover | Interaction::Press if selected => {
                let tone = 1.0 - ink[0];
                Some([
                    tone,
                    tone,
                    tone,
                    if interaction == Interaction::Press {
                        0.24
                    } else {
                        0.12
                    },
                ])
            }
            Interaction::Hover => Some(self.hover),
            Interaction::Press => Some(self.pressed),
            _ => None,
        };
        ButtonStyle {
            top,
            bottom,
            ink: if interaction == Interaction::Disabled {
                opacity(self.muted_ink, 0.56)
            } else {
                ink
            },
            rim: if !selected && wash.is_none() {
                opacity(self.rim, 0.35)
            } else {
                self.rim
            },
            wash,
        }
    }
}

/// Common radii for nested controls. A small or square theme remains small
/// or square. Outer panels may have much larger corners than their contents.
pub const BUTTON_RADIUS: f32 = 14.0;
pub const FIELD_RADIUS: f32 = 12.0;
pub const ROW_RADIUS: f32 = 9.0;
pub const CONTROL_GAP: f32 = 8.0;

/// Shape remains meaningful without color, animation or keyboard focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockIndicator {
    Focused,
    Running,
    Minimized,
}

impl DockIndicator {
    #[must_use]
    pub const fn for_task(focused: bool, minimized: bool) -> Self {
        if minimized {
            Self::Minimized
        } else if focused {
            Self::Focused
        } else {
            Self::Running
        }
    }

    /// Center the status mark in the gap below a fixed task slot.
    #[must_use]
    pub fn bounds(self, [x, y, w, h]: Rect) -> Rect {
        let (width, height) = match self {
            Self::Focused => (18_f32.min(w * 0.5), 3.),
            Self::Running => (4., 4.),
            Self::Minimized => (5., 5.),
        };
        [
            x + (w - width) * 0.5,
            y + h + 5. - height * 0.5,
            width,
            height,
        ]
    }
}

/// Toolkit-independent cosine-bell proximity magnification for Dock items.
///
/// Icons smoothly scale and lift toward the pointer while their clickable hit
/// targets remain completely stationary, preserving predictable pointer
/// ergonomics. Reduced motion (`motion_enabled == false`) always returns 1.0×.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DockMagnification {
    /// Maximum fractional scale boost at zero cursor distance (clamped `0..=0.5`).
    pub max_boost: f32,
    /// Influence radius along the Dock axis in logical pixels.
    pub radius: f32,
}

impl DockMagnification {
    pub const DEFAULT: Self = Self {
        max_boost: 0.32,
        radius: 190.0,
    };

    /// Compute the visual scale factor in `[1.0, 1.0 + max_boost]` for an item
    /// centered at `item_axis` given an optional pointer coordinate along the
    /// same axis.
    #[must_use]
    pub fn scale_for_item(
        self,
        item_axis: f32,
        pointer_axis: Option<f32>,
        motion_enabled: bool,
    ) -> f32 {
        if !motion_enabled || !self.radius.is_finite() || self.radius <= 0.0 {
            return 1.0;
        }
        let Some(pointer) = pointer_axis.filter(|v| v.is_finite()) else {
            return 1.0;
        };
        if !item_axis.is_finite() {
            return 1.0;
        }
        let dist = (item_axis - pointer).abs();
        if dist >= self.radius {
            return 1.0;
        }
        let boost = if self.max_boost.is_finite() {
            self.max_boost.clamp(0.0, 0.5)
        } else {
            0.0
        };
        let bell = 0.5 * (1.0 + (std::f32::consts::PI * (dist / self.radius)).cos());
        1.0 + boost * bell
    }

    /// Subtle visual lift in logical pixels proportional to the active boost.
    #[must_use]
    pub fn lift_px(self, scale: f32, max_lift: f32) -> f32 {
        if !scale.is_finite()
            || !max_lift.is_finite()
            || max_lift <= 0.0
            || !self.max_boost.is_finite()
            || self.max_boost <= f32::EPSILON
        {
            return 0.0;
        }
        let boost = self.max_boost.clamp(0.0, 0.5);
        let t = ((scale - 1.0) / boost).clamp(0.0, 1.0);
        t * max_lift
    }
}

/// A time-based Dock hover animation. Pointer acquisition starts at the
/// actual coordinate, including negative output coordinates. Leaving fades
/// the influence at its last location. Geometry and hit targets stay owned
/// by the host.
#[derive(Clone, Debug, Default)]
pub struct DockMotion {
    axis: Option<f64>,
    axis_velocity: f64,
    strength: f64,
    strength_velocity: f64,
    target: Option<f32>,
    last: Option<std::time::Instant>,
}

impl DockMotion {
    /// Advance once per frame. Returns whether the visual state changed.
    pub fn update(
        &mut self,
        pointer: Option<f32>,
        motion_enabled: bool,
        now: std::time::Instant,
    ) -> bool {
        let previous = (self.axis, self.strength);
        if !motion_enabled {
            *self = Self::default();
            return previous != (None, 0.);
        }
        // A stationary Dock has no frame clock. Time spent sleeping must
        // not advance a new enter, leave or retarget past its first frame.
        let moving = self.animating();
        self.target = pointer.filter(|x| x.is_finite());
        if self.axis.is_none()
            && let Some(pointer) = self.target
        {
            self.axis = Some(f64::from(pointer));
        }
        let dt = self
            .last
            .filter(|_| moving)
            .map_or(0., |last| now.saturating_duration_since(last).as_secs_f64());
        self.last = Some(now);
        if let (Some(axis), Some(target)) = (&mut self.axis, self.target) {
            Self::advance(axis, &mut self.axis_velocity, f64::from(target), dt, 0.01);
        }
        Self::advance(
            &mut self.strength,
            &mut self.strength_velocity,
            if self.target.is_some() { 1. } else { 0. },
            dt,
            0.0001,
        );
        if self.strength == 0. && self.target.is_none() {
            self.axis = None;
            self.axis_velocity = 0.;
        }
        previous != (self.axis, self.strength)
    }

    // Exact critically damped solution, with a monotonic boundary on
    // retargeting so residual velocity cannot overshoot a new endpoint.
    fn advance(value: &mut f64, velocity: &mut f64, target: f64, dt: f64, epsilon: f64) {
        let old = *value;
        let offset = old - target;
        let rate = 28.;
        let c = *velocity + rate * offset;
        let decay = (-rate * dt.min(2.)).exp();
        *value =
            (target + (offset + c * dt.min(2.)) * decay).clamp(old.min(target), old.max(target));
        *velocity = (*velocity - rate * c * dt.min(2.)) * decay;
        if (*value - target).abs() < epsilon {
            *value = target;
            *velocity = 0.;
        }
    }

    #[must_use]
    pub fn scale_for_item(&self, item_axis: f32) -> f32 {
        let scale =
            DockMagnification::DEFAULT.scale_for_item(item_axis, self.axis.map(|x| x as f32), true);
        1. + (scale - 1.) * self.strength as f32
    }

    #[must_use]
    pub fn animating(&self) -> bool {
        let strength = if self.target.is_some() { 1. } else { 0. };
        self.strength != strength
            || self
                .target
                .is_some_and(|target| self.axis != Some(f64::from(target)))
    }
}

/// Logical rectangle `[x, y, width, height]`.
pub type Rect = [f32; 4];

/// Dock browsing never changes window focus. A wheel step moves one slot;
/// activating the overflow control advances a full page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockStep {
    Previous,
    Next,
    Page,
}

impl DockStep {
    pub fn offset(self, current: usize, visible: usize, count: usize) -> usize {
        if visible == 0 || visible >= count {
            return 0;
        }
        let start = current % count;
        match self {
            Self::Previous => start.checked_sub(1).unwrap_or(count - 1),
            Self::Next => (start + 1) % count,
            Self::Page => start
                .checked_add(visible)
                .filter(|&i| i < count)
                .unwrap_or(0),
        }
    }
}

/// The Dock follows a new focused window, but leaves a manually browsed
/// page alone across title, media and other updates. Keep stable identities
/// instead of retaining old task snapshots or matching on a window title.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DockTaskPage<K> {
    first_pair: Option<(K, K)>,
    focused: Option<K>,
    start: usize,
    browsing: bool,
}

impl<K: Copy + Eq + Default> DockTaskPage<K> {
    /// `requested` is the previous result unless a wheel or page command
    /// changed it. Return the new start and any off-page focus indicator.
    pub fn reconcile<T>(
        &mut self,
        requested: usize,
        visible: usize,
        tasks: &[T],
        focused: Option<usize>,
        key: impl Fn(&T) -> K,
    ) -> (usize, Option<usize>) {
        let count = tasks.len();
        if visible == 0 || visible >= count {
            *self = Self::default();
            return (0, None);
        }

        let mut start = requested % count;
        let navigating = requested != self.start;
        if navigating {
            self.browsing = true;
        } else if let Some((first, successor)) = self.first_pair
            && key(&tasks[start]) != first
        {
            // Insertion or reordering before the page must not displace
            // its first window. If it closed, move its neighbour into place.
            let locate = |wanted| tasks.iter().position(|task| key(task) == wanted);
            if let Some(index) = locate(first).or_else(|| locate(successor)) {
                start = index;
            } else {
                start = 0;
                self.browsing = false;
            }
        }

        let mut off_page = None;
        if let Some(index) = focused.filter(|&index| index < count) {
            let focus = key(&tasks[index]);
            if !navigating && self.focused != Some(focus) {
                self.browsing = false;
            }
            // Keep the last real focus during a transient loss of app focus.
            self.focused = Some(focus);
            let distance = if index >= start {
                index - start
            } else {
                count - start + index
            };
            if distance >= visible {
                if self.browsing {
                    off_page = Some(index);
                } else {
                    start = index / visible * visible;
                }
            }
        }
        self.start = start;
        self.first_pair = Some((key(&tasks[start]), key(&tasks[(start + 1) % count])));
        (start, off_page)
    }
}

/// Running-window slots in the space between the media card and Dock shortcuts.
/// Keep the final button reachable when long titles collapse into icons. Its
/// position depends on the inventory size, never on the active window or page.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DockTaskLayout {
    pub visible: usize,
    pub task_width: f64,
    pub gap: f64,
    pub more_width: f64,
}

impl DockTaskLayout {
    pub const LABEL_MIN: f64 = 96.;
    pub const MORE_WIDTH: f64 = 40.;

    #[must_use]
    pub fn fit(available: f64, count: usize) -> Self {
        const MIN_TARGET: f64 = 24.;
        const ICON_WIDTH: f64 = 60.;
        let available = available.max(0.);
        // Prefer a full 42px task button, a normal gap, and the launcher.
        let cramped = available < 42. + 12. + Self::MORE_WIDTH;
        let gap = if cramped { 4. } else { 12. };
        // Keep the same 24px minimum for both targets when the overflow
        // button turns into the application launcher on the last task.
        let more_width = if count == 0 {
            available.min(Self::MORE_WIDTH)
        } else if available >= 2. * MIN_TARGET + gap {
            (available - gap - MIN_TARGET).min(Self::MORE_WIDTH)
        } else {
            0.
        };
        let space = available - more_width;
        let gap = if more_width > 0. { gap } else { 0. };
        let capacity =
            ((space / (ICON_WIDTH + gap)) as usize).max(usize::from(space >= MIN_TARGET + gap));
        let visible = count.min(capacity);
        let width = (space / visible.max(1) as f64).floor() - gap;
        let task_width = if width >= Self::LABEL_MIN {
            width.min(142.)
        } else {
            width.clamp(0., ICON_WIDTH)
        };
        Self {
            visible,
            task_width,
            gap,
            more_width,
        }
    }

    #[must_use]
    pub fn span(self) -> f64 {
        (self.task_width + self.gap) * self.visible as f64 + self.more_width
    }
}

/// Horizontal span of one tile inside a 2-column Control Center bento grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BentoTileSpan {
    /// Occupies one column (half of the bento width, minus the gutter).
    Half,
    /// Spans the entire bento width (media card, capsule sliders, focus bar).
    Full,
}

/// Requested dimensions for a Control Center bento tile.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BentoTileSpec {
    pub span: BentoTileSpan,
    pub height: f32,
}

/// Resolved placement of one bento tile inside its parent container.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BentoTileRect {
    pub index: usize,
    pub rect: Rect,
}

/// Pure 2-column Bento grid layout shared by compositor Control Center panels
/// and native shell surfaces. Automatically collapses to 1 column on narrow
/// viewports below `min_two_col_width`.
#[derive(Clone, Debug, PartialEq)]
pub struct BentoGridLayout {
    pub tiles: Vec<BentoTileRect>,
    pub total_height: f32,
    pub columns: usize,
}

impl BentoGridLayout {
    /// Minimum container width in logical pixels required to place two `Half`
    /// tiles side-by-side without cramping labels.
    pub const MIN_TWO_COL_WIDTH: f32 = 300.0;

    #[must_use]
    pub fn compute(origin: [f32; 2], width: f32, gap: f32, specs: &[BentoTileSpec]) -> Self {
        let [ox, oy] = origin;
        if !ox.is_finite() || !oy.is_finite() || !width.is_finite() || width <= 0.0 {
            return Self {
                tiles: Vec::new(),
                total_height: 0.0,
                columns: 1,
            };
        }
        let gap = if gap.is_finite() && gap >= 0.0 {
            gap.min(width * 0.25)
        } else {
            0.0
        };
        let columns = if width >= Self::MIN_TWO_COL_WIDTH {
            2
        } else {
            1
        };
        let col_w = if columns == 2 {
            ((width - gap) * 0.5).max(1.0)
        } else {
            width
        };

        let mut tiles = Vec::with_capacity(specs.len());
        let mut cursor_y = oy;
        let mut col = 0usize;
        let mut row_height: f32 = 0.0;

        for (index, spec) in specs.iter().enumerate() {
            let h = if spec.height.is_finite() && spec.height > 0.0 {
                spec.height
            } else {
                0.0
            };
            let is_full = columns == 1 || spec.span == BentoTileSpan::Full;
            if is_full {
                if col > 0 {
                    cursor_y += row_height + gap;
                    col = 0;
                    row_height = 0.0;
                }
                tiles.push(BentoTileRect {
                    index,
                    rect: [ox, cursor_y, width, h],
                });
                cursor_y += h + gap;
            } else {
                let x = ox + col as f32 * (col_w + gap);
                tiles.push(BentoTileRect {
                    index,
                    rect: [x, cursor_y, col_w, h],
                });
                row_height = row_height.max(h);
                col += 1;
                if col >= columns {
                    cursor_y += row_height + gap;
                    col = 0;
                    row_height = 0.0;
                }
            }
        }
        if col > 0 {
            cursor_y += row_height;
        } else if !tiles.is_empty() {
            cursor_y = (cursor_y - gap).max(oy);
        }

        Self {
            tiles,
            total_height: (cursor_y - oy).max(0.0),
            columns,
        }
    }

    /// Hit-test a logical point against resolved bento tiles.
    #[must_use]
    pub fn hit_test(&self, px: f32, py: f32) -> Option<usize> {
        if !px.is_finite() || !py.is_finite() {
            return None;
        }
        self.tiles.iter().find_map(|tile| {
            let [x, y, w, h] = tile.rect;
            (px >= x && px < x + w && py >= y && py < y + h).then_some(tile.index)
        })
    }
}

/// Pure dual-pane split for Spotlight/Launcher, Clipboard, and Notification
/// panels: a primary results list beside an optional live detail/preview pane.
/// Collapses gracefully to a single list pane on narrow viewports.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DualPaneLayout {
    pub list: Rect,
    pub preview: Option<Rect>,
}

impl DualPaneLayout {
    /// Minimum logical content width to show both list and live preview panes.
    pub const MIN_SPLIT_WIDTH: f32 = 560.0;

    #[must_use]
    pub fn compute(content: Rect, gap: f32, list_fraction: f32) -> Self {
        let [x, y, w, h] = content;
        if !content.iter().all(|v| v.is_finite()) || w <= 0.0 || h <= 0.0 {
            return Self {
                list: [0.0; 4],
                preview: None,
            };
        }
        if w < Self::MIN_SPLIT_WIDTH {
            return Self {
                list: content,
                preview: None,
            };
        }
        let gap = if gap.is_finite() && gap >= 0.0 {
            gap.min(w * 0.15)
        } else {
            0.0
        };
        let ratio = if list_fraction.is_finite() {
            list_fraction.clamp(0.35, 0.70)
        } else {
            0.52
        };
        let usable = (w - gap).max(1.0);
        let list_w = (usable * ratio).round().clamp(1.0, usable);
        let preview_w = (usable - list_w).max(0.0);
        if preview_w < 160.0 {
            return Self {
                list: content,
                preview: None,
            };
        }
        Self {
            list: [x, y, list_w, h],
            preview: Some([x + list_w + gap, y, preview_w, h]),
        }
    }
}

impl SemanticTokens {
    pub fn button_radius(self) -> f32 {
        self.radius.clamp(0.0, BUTTON_RADIUS)
    }

    /// Keep rows generous at desktop sizes, giving up extra leading first
    /// on short outputs. The rasterizer always preserves its font ascent.
    pub fn list_row_height(self, font_px: f32, available: f32, rows: usize) -> f32 {
        let preferred = (font_px + CONTROL_GAP * 2.0 * self.density).round();
        preferred
            .min((available / rows.max(1) as f32).floor())
            .max(0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buttons_share_state_precedence_and_keep_their_labels() {
        assert_eq!(
            Interaction::resolve(false, true, true),
            Interaction::Disabled
        );
        assert_eq!(Interaction::resolve(true, true, true), Interaction::Press);
        for palette in [ShellPalette::LIGHT, ShellPalette::DARK] {
            for selected in [false, true] {
                let rest = palette.button(selected, Interaction::Rest);
                let hover = palette.button(selected, Interaction::Hover);
                let press = palette.button(selected, Interaction::Press);
                assert_eq!(rest.wash, None);
                assert_ne!(hover.wash, press.wash);
                assert_eq!(rest.ink, hover.ink);
                assert_eq!(rest.ink, press.ink);
                assert_eq!(rest.top, press.top);
                assert_ne!(rest.ink, rest.top);
            }
            assert_eq!(palette.button(true, Interaction::Rest).ink, [1.0; 4]);
        }
        let mut custom = ShellPalette::DARK.tokens();
        custom.accent = [1.0, 0.8, 0.3, 1.0];
        let paint = ShellPalette::DARK
            .with_tokens(custom)
            .button(true, Interaction::Rest);
        assert_eq!(paint.ink, [0.0, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn compact_outputs_limit_leading_and_custom_radii_survive() {
        let mut theme = ShellPalette::LIGHT.tokens();
        assert_eq!(theme.list_row_height(18.0, 600.0, 12), 34.0);
        assert_eq!(theme.list_row_height(18.0, 265.0, 12), 22.0);
        theme.density = 1.25;
        theme.radius = 5.0;
        assert_eq!(theme.list_row_height(18.0, 600.0, 12), 38.0);
        assert_eq!(theme.button_radius(), 5.0);
    }

    #[test]
    fn dock_pages_reach_every_task_then_wrap_without_a_partial_page_loop() {
        for count in 2usize..=50 {
            for visible in 1..count {
                let mut offset = 0;
                let mut visited = vec![false; count];
                for _ in 0..count.div_ceil(visible) {
                    for i in offset..offset + visible {
                        visited[i % count] = true;
                    }
                    offset = DockStep::Page.offset(offset, visible, count);
                }
                assert!(visited.into_iter().all(|seen| seen));
                assert_eq!(offset, 0);
                let last = DockStep::Previous.offset(0, visible, count);
                assert_eq!(last, count - 1);
                assert_eq!(DockStep::Next.offset(last, visible, count), 0);
            }
        }
        assert_eq!(DockStep::Next.offset(10, 0, 0), 0);
        assert_eq!(DockStep::Page.offset(10, 4, 3), 0);
    }

    #[test]
    fn dock_follows_focus_without_overriding_a_browsing_user() {
        let tasks = [1, 2, 3, 4, 5, 6, 7];
        let mut page = DockTaskPage::default();
        let mut draw = |start, focus| page.reconcile(start, 3, &tasks, focus, |id| *id);
        assert_eq!(draw(0, Some(5)), (3, None));
        // The focused window is already in view. Keep all targets in place.
        assert_eq!(draw(3, Some(4)), (3, None));
        assert_eq!(draw(3, Some(6)), (6, None));
        assert_eq!(draw(6, Some(0)), (6, None)); // wrapped slot
        // Manual page, redraw, transient focus loss, return, new focus.
        assert_eq!(draw(3, Some(0)), (3, Some(0)));
        assert_eq!(draw(3, Some(0)), (3, Some(0)));
        assert_eq!(draw(3, None), (3, None));
        assert_eq!(draw(3, Some(0)), (3, Some(0)));
        assert_eq!(draw(3, Some(1)), (0, None));
    }

    #[test]
    fn dock_tracks_window_identity_across_edits_and_resizes() {
        let mut page = DockTaskPage::default();
        let mut draw = |start, visible, tasks: &[u64]| {
            page.reconcile(
                start,
                visible,
                tasks,
                tasks.iter().position(|&id| id == 5),
                |id| *id,
            )
        };
        let tasks = [1, 2, 3, 4, 5, 6];
        assert_eq!(draw(0, 3, &tasks), (3, None));
        assert_eq!(draw(3, 1, &tasks), (4, None)); // keep 5 visible
        assert_eq!(draw(4, 6, &tasks), (0, None)); // all fit
        assert_eq!(draw(0, 2, &tasks), (4, None));
        assert_eq!(draw(1, 2, &tasks), (1, Some(4))); // browse to 2
        assert_eq!(draw(1, 2, &[9, 1, 2, 3, 4, 5, 6]), (2, Some(5)));
        assert_eq!(draw(2, 2, &[2, 3, 4, 5, 6]), (0, Some(3)));
        assert_eq!(draw(0, 2, &[9, 3, 4, 5, 6]), (1, Some(3))); // 2 closed
        assert_eq!(draw(1, 2, &[9, 8, 5, 6]), (2, None)); // both anchors closed
        assert_eq!(draw(2, 3, &[]), (0, None));
        assert_eq!(draw(0, 0, &tasks), (0, None));
        assert_eq!(draw(0, 2, &tasks), (4, None));
    }

    #[test]
    fn dock_tasks_compress_before_overflow_and_keep_a_reachable_last_button() {
        let few = DockTaskLayout::fit(540., 3);
        let crowded = DockTaskLayout::fit(540., 9);
        assert_eq!((few.visible, few.task_width), (3, 142.));
        assert_eq!(crowded.visible, 6);
        assert!(crowded.task_width < DockTaskLayout::LABEL_MIN);
        for count in [0, 1, 2, 4, 32, usize::MAX] {
            for width in 0..=1400 {
                let width = f64::from(width) + 0.25;
                let layout = DockTaskLayout::fit(width, count);
                assert!(layout.span() <= width);
                assert!(layout.visible <= count);
                if count > 0 && width >= 24. {
                    assert!(layout.visible > 0 && layout.task_width >= 24.);
                }
                if count > 0 && width >= 52. {
                    assert!(layout.more_width >= 24.);
                }
            }
        }
    }

    #[test]
    fn compact_dock_keeps_the_launcher_slot_when_the_last_background_task_closes() {
        for width in [52., 64.5, 86., 93.75, 94.] {
            let one = DockTaskLayout::fit(width, 1);
            let two = DockTaskLayout::fit(width, 2);
            assert_eq!(one, two, "task and launcher targets moved at {width}px");
            assert_eq!(one.visible, 1);
            assert!(one.task_width >= 24. && one.more_width >= 24.);
            assert!(one.span() <= width);

            let mut page = DockTaskPage::default();
            let mut draw = |start, tasks: &[u64], focus| {
                page.reconcile(start, one.visible, tasks, focus, |id| *id)
            };
            assert_eq!(draw(0, &[1, 2], Some(1)), (1, None));
            assert_eq!(draw(1, &[2], Some(0)), (0, None));
            assert_eq!(draw(0, &[2, 3], Some(0)), (0, None));
            assert_eq!(draw(0, &[2, 3], Some(1)), (1, None));
        }
        assert_eq!(DockTaskLayout::fit(51.75, 1).more_width, 0.);
        assert_eq!(DockTaskLayout::fit(540., 1).task_width, 142.);
    }

    #[test]
    fn dock_status_marks_share_a_center_and_clear_the_fixed_slot() {
        for (focused, minimized, expected) in [
            (true, false, DockIndicator::Focused),
            (false, false, DockIndicator::Running),
            (false, true, DockIndicator::Minimized),
            (true, true, DockIndicator::Minimized),
        ] {
            let mark = DockIndicator::for_task(focused, minimized);
            assert_eq!(mark, expected);
            let [x, y, w, h] = mark.bounds([10., 11., 142., 42.]);
            assert_eq!(x + w / 2., 81.);
            assert!(y > 53. && y + h <= 64.);
        }
    }

    #[test]
    fn dock_magnification_is_smooth_bounded_and_respects_reduced_motion() {
        let mag = DockMagnification::DEFAULT;
        assert_eq!(mag.scale_for_item(100.0, None, true), 1.0);
        assert_eq!(mag.scale_for_item(100.0, Some(100.0), false), 1.0);
        assert_eq!(mag.scale_for_item(100.0, Some(f32::NAN), true), 1.0);

        let peak = mag.scale_for_item(100.0, Some(100.0), true);
        let near = mag.scale_for_item(180.0, Some(100.0), true);
        let edge = mag.scale_for_item(290.0, Some(100.0), true);
        assert!((peak - (1.0 + mag.max_boost)).abs() < 1e-6);
        assert!(near > 1.0 && near < peak);
        assert_eq!(edge, 1.0);

        assert!((mag.lift_px(peak, 3.0) - 3.0).abs() < 1e-6);
        assert_eq!(mag.lift_px(1.0, 3.0), 0.0);
    }

    #[test]
    fn bento_grid_places_half_and_full_tiles_without_overlap_and_collapses_narrow() {
        let specs = [
            BentoTileSpec {
                span: BentoTileSpan::Half,
                height: 56.0,
            },
            BentoTileSpec {
                span: BentoTileSpan::Half,
                height: 56.0,
            },
            BentoTileSpec {
                span: BentoTileSpan::Full,
                height: 72.0,
            },
            BentoTileSpec {
                span: BentoTileSpan::Half,
                height: 48.0,
            },
        ];
        let wide = BentoGridLayout::compute([16.0, 20.0], 360.0, 10.0, &specs);
        assert_eq!(wide.columns, 2);
        assert_eq!(wide.tiles.len(), 4);
        assert_eq!(wide.tiles[0].rect, [16.0, 20.0, 175.0, 56.0]);
        assert_eq!(wide.tiles[1].rect, [201.0, 20.0, 175.0, 56.0]);
        assert_eq!(wide.tiles[2].rect, [16.0, 86.0, 360.0, 72.0]);
        assert_eq!(wide.tiles[3].rect, [16.0, 168.0, 175.0, 48.0]);
        assert!((wide.total_height - 196.0).abs() < 1e-5);
        assert_eq!(wide.hit_test(20.0, 30.0), Some(0));
        assert_eq!(wide.hit_test(210.0, 30.0), Some(1));
        assert_eq!(wide.hit_test(195.0, 30.0), None);
        assert_eq!(wide.hit_test(195.0, 100.0), Some(2));

        let narrow = BentoGridLayout::compute([0.0, 0.0], 240.0, 8.0, &specs);
        assert_eq!(narrow.columns, 1);
        assert!(narrow.tiles.iter().all(|tile| tile.rect[2] == 240.0));
    }

    #[test]
    fn dual_pane_splits_wide_cards_and_collapses_narrow_outputs() {
        let wide = DualPaneLayout::compute([10.0, 20.0, 720.0, 400.0], 16.0, 0.52);
        let preview = wide.preview.expect("wide card shows live preview pane");
        assert!(wide.list[2] + 16.0 + preview[2] <= 720.01);
        assert_eq!(preview[0], wide.list[0] + wide.list[2] + 16.0);
        assert_eq!(wide.list[3], 400.0);
        assert_eq!(preview[3], 400.0);

        let narrow = DualPaneLayout::compute([10.0, 20.0, 460.0, 400.0], 16.0, 0.52);
        assert!(narrow.preview.is_none());
        assert_eq!(narrow.list, [10.0, 20.0, 460.0, 400.0]);
    }
}

#[cfg(test)]
mod dock_motion_tests {
    use super::DockMotion;
    use std::time::{Duration, Instant};

    #[test]
    fn acquisition_and_leaving_settle_without_crossing_origin() {
        let start = Instant::now();
        let mut motion = DockMotion::default();
        motion.update(Some(-900.), true, start);
        assert_eq!(motion.axis, Some(-900.));
        assert!(motion.animating());
        for i in 1..100 {
            motion.update(Some(-900.), true, start + Duration::from_millis(i * 16));
            assert_eq!(motion.scale_for_item(0.), 1.);
        }
        assert!(!motion.animating());
        assert!(motion.scale_for_item(-900.) > 1.2);
        assert!(!motion.update(Some(-900.), true, start + Duration::from_secs(2)));
        motion.update(None, true, start + Duration::from_secs(2));
        for i in 1..100 {
            motion.update(
                None,
                true,
                start + Duration::from_secs(2) + Duration::from_millis(i * 16),
            );
        }
        assert!(!motion.animating());
        assert_eq!(motion.scale_for_item(-900.), 1.);
        assert_eq!(motion.axis, None);
    }

    #[test]
    fn sleeping_between_events_never_skips_the_exit_spring() {
        let start = Instant::now();
        let mut motion = DockMotion::default();
        motion.update(Some(50.), true, start);
        motion.update(Some(50.), true, start + Duration::from_secs(1));
        assert!(!motion.animating());
        let leave = start + Duration::from_secs(10);
        motion.update(None, true, leave);
        assert!(motion.animating());
        assert!(motion.scale_for_item(50.) > 1.2);
        motion.update(None, true, leave + Duration::from_millis(60));
        assert!((1.02..1.2).contains(&motion.scale_for_item(50.)));
    }

    #[test]
    fn retargeting_and_reduced_motion_are_bounded() {
        let start = Instant::now();
        let mut motion = DockMotion::default();
        motion.update(Some(800.), true, start);
        motion.update(Some(800.), true, start + Duration::from_secs(1));
        motion.update(Some(900.), true, start + Duration::from_millis(1016));
        assert!(motion.axis.unwrap() >= 800. && motion.axis.unwrap() <= 900.);
        motion.update(Some(750.), true, start + Duration::from_millis(1032));
        assert!(motion.axis.unwrap() >= 750. && motion.axis.unwrap() <= 900.);
        assert!(motion.update(Some(900.), false, start + Duration::from_secs(2)));
        assert_eq!(motion.scale_for_item(900.), 1.);
        assert!(!motion.animating());
        assert!(!motion.update(Some(f32::NAN), true, start + Duration::from_secs(3)));
    }
}
