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
}
