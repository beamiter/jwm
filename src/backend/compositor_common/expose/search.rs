//! One bounded, themed search surface for every Exposé renderer.
use crate::backend::compositor_common::{layout_strip::Rect, ui_theme};
use crate::backend::{api::ExposeSearch, compositor_font};

pub(crate) fn header_height(height: f32, font: f32) -> f32 {
    if !height.is_finite() || height <= 0. {
        return 0.;
    }
    (font.clamp(14., 32.) * 2.8 + 44.).min(height * 0.25)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CompareControl {
    Open,
    Back,
    Previous,
    Next,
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

    /// The complete application capsule is a back button. Leave enough
    /// space beside it for the query and the count on narrow outputs.
    pub(crate) fn application_rect(&self) -> Option<Rect> {
        let [x, y, width, height] = self.rect;
        if width < 280. || height < 46. {
            return None;
        }
        let w = (self.font * 10.5).min(width * 0.33).round();
        Some([x + width.round() - w - 7., y + 6., w, height.round() - 12.])
    }

    /// Both renderers and the input grab use these same device rectangles.
    pub(crate) fn compare_controls(
        &self,
        comparison: Option<(usize, usize)>,
        can_open: bool,
    ) -> impl Iterator<Item = (CompareControl, Rect)> + Clone {
        use CompareControl::*;
        let capsule = self.application_rect();
        let action = capsule.and_then(|rect| {
            if comparison.is_some() {
                Some((Back, rect))
            } else if can_open && self.rect[2] >= 470. {
                Some((Open, rect))
            } else {
                None
            }
        });
        let arrows = capsule.and_then(|[x, y, _, height]| {
            let (_, count) = comparison?;
            let w = height.clamp(36., 52.);
            if count < 2 || x - self.rect[0] - 2. * w - 20. < 6. * self.font {
                return None;
            }
            Some([
                (Previous, [x - 2. * w - 14., y, w, height]),
                (Next, [x - w - 7., y, w, height]),
            ])
        });
        action.into_iter().chain(arrows.into_iter().flatten())
    }

    /// Straight RGBA, with an opaque surface behind the glyphs. Callers cache
    /// this bitmap until the search state, font, theme or viewport changes.
    pub(crate) fn raster(&self, state: &ExposeSearch, font: &str) -> (Vec<u8>, u32, u32) {
        let ui = ui_theme::palette();
        let width = self.rect[2].round().max(1.) as u32;
        let height = self.rect[3].round().max(1.) as u32;
        let mut pixels = vec![0; (width * height * 4) as usize];
        let radius = 15f32.min(height as f32 * 0.3);
        let comparing = state.comparison.is_some();
        let opening = state.matches > 1 && state.application.is_none();
        let controls = self.compare_controls(state.comparison, opening);
        let capsule = if comparing {
            Some("Back to grid")
        } else if opening && controls.clone().next().is_some() {
            Some("Compare")
        } else {
            state.application.as_deref()
        };
        let local = |[x, _, w, _]: Rect| ((x - self.rect[0]).round() as u32, w as u32);
        let app = capsule
            .zip(self.application_rect())
            .map(|(name, rect)| (name, local(rect)));
        let arrows: Vec<_> = controls
            .filter_map(|(control, rect)| match control {
                CompareControl::Previous => Some(("←", local(rect))),
                CompareControl::Next => Some(("→", local(rect))),
                _ => None,
            })
            .collect();
        let accent = ui.panel_accent(ui_theme::UiPalette::configured_accent(
            &crate::config::CONFIG.load(),
        ));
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
                if y >= 6
                    && y < height - 6
                    && let Some(&(_, (left, w))) = app
                        .iter()
                        .chain(&arrows)
                        .find(|(_, (left, w))| x >= *left && x < *left + *w)
                {
                    let dx = (10. - (x - left).min(left + w - 1 - x) as f32 - 0.5).max(0.);
                    let dy = (10. - (y - 6).min(height - 7 - y) as f32 - 0.5).max(0.);
                    let edge = 10. - dx.hypot(dy);
                    let tint =
                        (edge + 0.5).clamp(0., 1.) * (0.15 + (1.5 - edge).clamp(0., 1.) * 0.30);
                    for c in 0..3 {
                        pixels[at + c] = (f32::from(pixels[at + c]) * (1. - tint)
                            + accent[c] * 255. * tint)
                            .round() as u8;
                    }
                }
            }
        }
        let inset = 18u32;
        let content_width = arrows
            .first()
            .copied()
            .or(app)
            .map_or(width, |(_, (left, _))| left);
        let compact = content_width < 490 || self.font > 26.;
        let counter = if let Some((position, total)) = state.comparison {
            format!("{position} / {total}")
        } else if compact && state.query.is_empty() {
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
            (self.font * if compact { 3.5 } else { 6.2 }).min(content_width as f32 * 0.34) as u32;
        let icon_space = if comparing {
            0
        } else {
            (self.font * 1.2 + 10.) as u32
        };
        let main_width = content_width.saturating_sub(counter_width + inset * 2 + icon_space);
        let icon_radius = (self.font * 0.30).clamp(5., 9.);
        let center = [inset as f32 + icon_radius + 1., 11. + self.font * 0.47];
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
        let query = if comparing {
            if main_width as f32 >= self.font * 8. {
                "Compare windows".into()
            } else {
                "Compare".into()
            }
        } else if state.query.is_empty() {
            if state.editing && !compact {
                "Type a window or application name".to_owned()
            } else {
                "Search windows".to_owned()
            }
        } else {
            state.query.clone()
        };
        let hint = if let Some((_, total)) = state.comparison {
            if content_width < 300 && total > 1 {
                "← → compare · Tab selects"
            } else if content_width < 300 {
                "Tab selects · Esc back"
            } else if total < 2 {
                "Tab switches sides · Enter opens"
            } else {
                "← → compare · Tab selects · Enter opens"
            }
        } else if let Some(name) = state.application.as_deref().filter(|_| app.is_none()) {
            name
        } else if state.matches == 0 {
            if compact {
                "No matching windows"
            } else {
                "No matching windows · Esc to clear"
            }
        } else if state.matches > 1
            && (app.is_none() || state.application.is_some())
            && state.compare_shortcut
        {
            "F2 compare · Enter opens · Esc back"
        } else if !state.query.is_empty() {
            if compact {
                "Enter opens · Esc clears"
            } else if app.is_none() && state.application_shortcut {
                "Ctrl+Tab shows this app · Enter opens · Esc clears"
            } else {
                "Arrows select · Enter opens · Esc clears"
            }
        } else if state.application.is_some() {
            if compact {
                "Esc back"
            } else {
                "Type to search · Enter opens · Esc returns"
            }
        } else if !state.application_shortcut {
            "Ctrl+click for this app · Esc exits"
        } else if compact {
            "Ctrl+Tab this app · Esc exits"
        } else if state.editing {
            "Ctrl+Tab shows this app · Arrows select · Enter opens"
        } else {
            "Ctrl+Tab or Ctrl+click for this app · / Search · M Move · Esc Exit"
        };
        let mut blit = |text: &str, size: f32, x: u32, y: u32, budget: u32, ink, right: bool| {
            let fitted = if state.editing && text.ends_with('│') {
                compositor_font::fit_ui_text_tail(text, font, size, budget)
            } else {
                compositor_font::fit_ui_text(text, font, size, budget)
            };
            let (data, tw, th) = compositor_font::render_ui_text_to_rgba(&fitted, font, size, ink);
            let x = if right {
                x + budget.saturating_sub(tw)
            } else {
                x
            };
            for row in 0..th.min(height.saturating_sub(y)) {
                for col in 0..tw.min(budget).min(width.saturating_sub(x)) {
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
        let query = if !comparing && state.editing && !state.query.is_empty() {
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
            content_width.saturating_sub(counter_width + inset),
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
            content_width.saturating_sub(inset * 2),
            ui.hint_ink,
            false,
        );
        for (glyph, (x, w)) in arrows {
            let tw = compositor_font::measure_ui_text_width(glyph, font, self.font);
            let pad = w.saturating_sub(tw) / 2;
            blit(
                glyph,
                self.font,
                x + pad,
                height.saturating_sub(self.font.ceil() as u32) / 2,
                w - pad,
                ui.item_ink,
                false,
            );
        }
        if let Some((name, (left, w))) = app {
            let budget = w.saturating_sub(22);
            blit(
                name,
                self.font * 0.94,
                left + 11,
                10,
                budget,
                ui.item_ink,
                false,
            );
            let back = if comparing {
                "Esc"
            } else if opening {
                if !state.compare_shortcut {
                    "Shift+click"
                } else if w as f32 >= self.font * 8. {
                    "F2 · Shift+click"
                } else {
                    "F2"
                }
            } else if state.application_shortcut && w as f32 >= self.font * 8. {
                "×  Back · Ctrl+Tab"
            } else {
                "×  Back"
            };
            blit(
                back,
                (self.font * 0.76).max(12.),
                left + 11,
                (self.font * 1.45 + 15.) as u32,
                budget,
                ui.item_ink,
                false,
            );
        }
        (pixels, width, height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expose_compare_buttons_fit_the_header_and_share_no_hit_region() {
        use CompareControl::*;
        for width in [240., 400., 640., 1280.] {
            for font in [14., 21., 32.] {
                let bar = SearchBar::new([-400., 90., width, 570.], font).unwrap();
                let controls = bar
                    .compare_controls(Some((1, 4)), false)
                    .collect::<Vec<_>>();
                if width >= 640. {
                    assert_eq!(
                        controls.iter().map(|c| c.0).collect::<Vec<_>>(),
                        [Back, Previous, Next]
                    );
                    assert_eq!(bar.compare_controls(None, true).next().unwrap().0, Open);
                }
                for (index, &(_, [x, y, w, h])) in controls.iter().enumerate() {
                    assert!(x >= bar.rect[0] && x + w <= bar.rect[0] + bar.rect[2]);
                    assert!(y >= bar.rect[1] && y + h <= bar.rect[1] + bar.rect[3]);
                    for &(_, [left, _, other, _]) in &controls[..index] {
                        assert!(x + w <= left || left + other <= x);
                    }
                }
                assert!(
                    bar.compare_controls(Some((1, 1)), false)
                        .all(|(action, _)| action == Back)
                );
            }
        }
    }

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
                    application: None,
                    application_shortcut: true,
                    ..Default::default()
                };
                let (pixels, w, h) = bar.raster(&state, "DejaVu Sans 11");
                assert_eq!(pixels.len(), (w * h * 4) as usize);
                assert!(pixels.chunks_exact(4).any(|v| v[3] == 255));
                let [x, y, cw, ch] = bar.application_rect().unwrap();
                assert!(x > bar.rect[0] + bar.rect[2] * 0.5 && x + cw <= bar.rect[0] + bar.rect[2]);
                assert!(y >= bar.rect[1] && y + ch <= bar.rect[1] + bar.rect[3]);
                let scoped = ExposeSearch {
                    application: Some("Application 中文 ".repeat(50)),
                    ..state
                };
                let (active, aw, ah) = bar.raster(&scoped, "DejaVu Sans 11");
                assert_eq!((aw, ah), (w, h));
                assert_ne!(active, pixels);
            }
        }
        assert!(SearchBar::new([0., 0., 100., 100.], 18.).is_none());
    }
}
