//! One bounded, themed search surface for every Exposé renderer.
use crate::backend::compositor_common::{layout_strip::Rect, ui_theme};
use crate::backend::{api::ExposeSearch, compositor_font};

pub(crate) fn header_height(height: f32, font: f32) -> f32 {
    if !height.is_finite() || height <= 0. {
        return 0.;
    }
    (font.clamp(14., 32.) * 2.8 + 44.).min(height * 0.25)
}

pub(crate) struct SearchBar {
    pub rect: Rect,
    font: f32,
}

impl SearchBar {
    pub(crate) fn new([x, y, w, h]: Rect, font: f32) -> Option<Self> {
        if ![x, y, w, h, font].iter().all(|v| v.is_finite()) || w < 160. || h < 180. {
            return None;
        }
        let font = font.clamp(14., 32.);
        let width = (w - 24.).clamp(1., 720.);
        let height = (font * 2.8 + 18.).min(header_height(h, font) - 12.);
        Some(Self {
            rect: [x + (w - width) * 0.5, y + 12., width, height],
            font,
        })
    }

    /// Straight RGBA, with an opaque surface behind the glyphs. Callers cache
    /// this bitmap until the query, counts, font, theme or viewport changes.
    pub(crate) fn raster(&self, state: &ExposeSearch, font: &str) -> (Vec<u8>, u32, u32) {
        let ui = ui_theme::palette();
        let width = self.rect[2].round().max(1.) as u32;
        let height = self.rect[3].round().max(1.) as u32;
        let mut pixels = vec![0; (width * height * 4) as usize];
        let radius = 15f32.min(height as f32 * 0.3);
        for y in 0..height {
            for x in 0..width {
                let dx = (radius - (x.min(width - x - 1) as f32 + 0.5)).max(0.);
                let dy = (radius - (y.min(height - y - 1) as f32 + 0.5)).max(0.);
                let coverage = (radius - dx.hypot(dy) + 0.5).clamp(0., 1.);
                let edge = (1.5 - (radius - dx.hypot(dy))).clamp(0., 1.) * 0.18;
                let at = ((y * width + x) * 4) as usize;
                for c in 0..3 {
                    pixels[at + c] = (ui.panel[c].clamp(0., 1.) * 255. * (1. - edge)
                        + f32::from(ui.hint_ink[c]) * edge)
                        .round() as u8;
                }
                pixels[at + 3] = (coverage * 255.).round() as u8;
            }
        }
        let inset = 18u32;
        let compact = width < 520 || self.font > 26.;
        let counter = if compact && state.query.is_empty() {
            state.total.to_string()
        } else if state.query.is_empty() {
            format!(
                "{} {}",
                state.total,
                if state.total == 1 {
                    "window"
                } else {
                    "windows"
                }
            )
        } else {
            format!("{} / {}", state.matches, state.total)
        };
        let counter_width =
            (self.font * if compact { 3.5 } else { 6.2 }).min(self.rect[2] * 0.34) as u32;
        let icon_space = (self.font * 1.2 + 10.) as u32;
        let main_width = width.saturating_sub(counter_width + inset * 2 + icon_space);
        let icon_radius = (self.font * 0.30).clamp(5., 9.);
        let center = [inset as f32 + icon_radius + 1., 11. + icon_radius];
        let start = [
            center[0] + icon_radius * 0.70,
            center[1] + icon_radius * 0.70,
        ];
        let length = icon_radius * 0.9;
        for y in 8..(center[1] + icon_radius * 1.8 + 2.).ceil() as u32 {
            for x in inset..inset + icon_space {
                if x >= width || y >= height {
                    continue;
                }
                let [px, py] = [x as f32 + 0.5, y as f32 + 0.5];
                let ring = ((px - center[0]).hypot(py - center[1]) - icon_radius).abs();
                let t = (((px - start[0]) + (py - start[1])) / (2. * length)).clamp(0., 1.);
                let handle = (px - start[0] - t * length).hypot(py - start[1] - t * length);
                let coverage = (1.4 - ring.min(handle)).clamp(0., 1.);
                let at = ((y * width + x) * 4) as usize;
                for c in 0..3 {
                    pixels[at + c] = (f32::from(ui.item_ink[c]) * coverage
                        + f32::from(pixels[at + c]) * (1. - coverage))
                        .round() as u8;
                }
            }
        }
        let query = if state.query.is_empty() {
            if state.editing && !compact {
                "Type a window or application name".to_owned()
            } else {
                "Search windows".to_owned()
            }
        } else {
            state.query.clone()
        };
        let hint = if state.matches == 0 {
            if compact {
                "No matching windows"
            } else {
                "No matching windows · Esc to clear"
            }
        } else if state.editing || !state.query.is_empty() {
            if compact {
                "Enter opens · Esc clears"
            } else {
                "Arrows select · Enter opens · Esc clears"
            }
        } else if compact {
            "/ Search · M Move · Esc"
        } else {
            "Type to search · / to edit · M moves · Esc exits"
        };
        let mut blit = |text: &str, size: f32, x: u32, y: u32, budget: u32, ink, right: bool| {
            let fitted = if state.editing && text.ends_with('│') {
                compositor_font::fit_ui_text_tail(text, font, size, budget)
            } else {
                compositor_font::fit_ui_text(text, font, size, budget)
            };
            let (data, tw, th) = compositor_font::render_ui_text_to_rgba(&fitted, font, size, ink);
            let x = if right {
                width.saturating_sub(inset + tw)
            } else {
                x
            };
            for row in 0..th.min(height.saturating_sub(y)) {
                for col in 0..tw.min(width.saturating_sub(x)) {
                    let src = ((row * tw + col) * 4) as usize;
                    let dst = (((row + y) * width + col + x) * 4) as usize;
                    let alpha = f32::from(data[src + 3]) / 255.;
                    for c in 0..3 {
                        pixels[dst + c] = (f32::from(data[src + c]) * alpha
                            + f32::from(pixels[dst + c]) * (1. - alpha))
                            .round() as u8;
                    }
                }
            }
        };
        let query = if state.editing && !state.query.is_empty() {
            format!("{query}│")
        } else {
            query
        };
        blit(
            &query,
            self.font,
            inset + icon_space,
            10,
            main_width,
            ui.item_ink,
            false,
        );
        blit(
            &counter,
            self.font * 0.83,
            width.saturating_sub(counter_width + inset),
            12,
            counter_width,
            ui.hint_ink,
            true,
        );
        blit(
            hint,
            (self.font * 0.76).max(12.),
            inset,
            (self.font * 1.45 + 15.) as u32,
            width.saturating_sub(inset * 2),
            ui.hint_ink,
            false,
        );
        (pixels, width, height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn search_bar_reserves_space_for_large_fonts_and_offset_outputs() {
        for view in [[0., 0., 380., 650.], [-1280., 90., 1280., 800.]] {
            for font in [14., 18., 32.] {
                let bar = SearchBar::new(view, font).unwrap();
                assert!(bar.rect[0] >= view[0] && bar.rect[0] + bar.rect[2] <= view[0] + view[2]);
                assert!(bar.rect[1] + bar.rect[3] <= view[1] + header_height(view[3], font));
                let state = ExposeSearch {
                    query: "中文 window ".repeat(100),
                    matches: 0,
                    total: 5,
                    editing: true,
                };
                let (pixels, w, h) = bar.raster(&state, "DejaVu Sans 11");
                assert_eq!(pixels.len(), (w * h * 4) as usize);
                assert!(pixels.chunks_exact(4).any(|v| v[3] == 255));
            }
        }
        assert!(SearchBar::new([0., 0., 100., 100.], 18.).is_none());
    }
}
