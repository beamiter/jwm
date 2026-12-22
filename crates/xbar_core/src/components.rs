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
        max_boost: 0.22,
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

/// Logical rectangle `[x, y, width, height]`.
pub type Rect = [f32; 4];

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
