//! One geometry contract for the small divider handle and its pointer target.
//! Renderers cache only text. Window identities and drag decisions stay in WM.
use super::{
    system_ui_panel::{Control, Rect},
    ui_theme,
};
use crate::backend::{api::PairDivider, compositor_font};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Geometry {
    pub hit: Rect,
    pub handle: Rect,
    pub split: f32,
    pub work: Rect,
}

pub(crate) fn geometry(state: &PairDivider) -> Option<Geometry> {
    let area = state.work_area.normalized()?;
    let split = state.proposed_x.unwrap_or(state.split_x);
    if !state.split_x.is_finite()
        || !split.is_finite()
        || area.width < 80.
        || area.height < 100.
        || split <= area.x
        || split >= area.x + area.width
    {
        return None;
    }
    let height = 72f32.min(area.height * 0.4);
    let y = area.y + (area.height - height) * 0.5;
    Some(Geometry {
        hit: [split - 14., y - 8., 28., height + 16.],
        handle: [split - 5., y, 10., height],
        split,
        work: [area.x, area.y, area.width, area.height],
    })
}

fn outline(out: &mut Vec<Control>, [x, y, w, h]: Rect, color: Rect) {
    for rect in [
        [x, y, w, 2.],
        [x, y + h - 2., w, 2.],
        [x, y, 2., h],
        [x + w - 2., y, 2., h],
    ] {
        out.push(Control {
            rect,
            radius: 1.,
            fill: color,
            stroke: None,
        });
    }
}

pub(crate) fn controls(state: &PairDivider) -> Vec<Control> {
    let Some(g) = geometry(state) else {
        return Vec::new();
    };
    let ui = ui_theme::palette();
    let accent = ui.panel_accent(crate::config::CONFIG.load().behavior().snap_preview_color);
    let active = state.hovered || state.dragging;
    let mut out = Vec::with_capacity(12);
    if state.dragging {
        let [x, y, w, h] = g.work;
        let edge = ui_theme::UiPalette::faded(accent, 0.72);
        outline(&mut out, [x + 2., y + 2., g.split - x - 4., h - 4.], edge);
        outline(
            &mut out,
            [g.split + 2., y + 2., x + w - g.split - 4., h - 4.],
            edge,
        );
        out.push(Control {
            rect: [g.split - 1., y, 2., h],
            radius: 1.,
            fill: edge,
            stroke: None,
        });
    }
    let [x, y, w, h] = g.handle;
    let ring = if active {
        accent
    } else {
        ui_theme::UiPalette::ink(ui.hint_ink, 0.48)
    };
    out.push(Control {
        rect: [x - 2., y - 3., w + 4., h + 6.],
        radius: 7.,
        fill: ui_theme::UiPalette::faded(ui.panel, 0.96),
        stroke: Some(ring),
    });
    out.push(Control {
        rect: [x + 3., y + 10., 4., h - 20.],
        radius: 2.,
        fill: if active {
            accent
        } else {
            ui_theme::UiPalette::ink(ui.item_ink, 0.7)
        },
        stroke: None,
    });
    out
}

pub(crate) fn raster(state: &PairDivider) -> (Vec<u8>, u32, u32) {
    let Some(g) = geometry(state) else {
        return Default::default();
    };
    if !state.dragging && !state.hovered {
        return Default::default();
    }
    let config = crate::config::CONFIG.load();
    let font = config.system_ui_font();
    let px = compositor_font::ui_font_pixel_size(font).clamp(14., 32.);
    let percent = ((g.split - g.work[0]) / g.work[2] * 100.)
        .round()
        .clamp(1., 99.) as u32;
    let text = if state.dragging {
        format!("{percent}% / {}%  ·  Esc cancels", 100 - percent)
    } else {
        "Drag to resize · Double-click swaps · Right-click opens controls".into()
    };
    let budget = (g.work[2] - 28.).clamp(1., 640.) as u32;
    let text = if !state.dragging {
        [
            text,
            "Drag · Double-click swaps · Right-click controls".into(),
            "Drag to resize · Right-click for controls".into(),
            "Drag · Right-click controls".into(),
            "Right-click for controls".into(),
        ]
        .into_iter()
        .find(|text| compositor_font::fit_ui_text(text, font, px * 0.86, budget) == *text)
        .unwrap_or_else(|| "Right-click".into())
    } else {
        text
    };
    super::expose::label::raster(
        &text,
        font,
        px * 0.86,
        ui_theme::palette().item_ink,
        ui_theme::palette().panel,
        budget,
    )
}

pub(crate) fn label_rect(state: &PairDivider, size: [f32; 2]) -> Option<Rect> {
    let g = geometry(state)?;
    if size[0] <= 0. || size[1] <= 0. || size[0] > g.work[2] - 8. {
        return None;
    }
    let [x, y, w, h] = g.work;
    Some([
        (g.split - size[0] * 0.5).clamp(x + 4., (x + w - size[0] - 4.).max(x + 4.)),
        (g.handle[1] - size[1] - 14.).clamp(y + 4., (y + h - size[1] - 4.).max(y + 4.)),
        size[0],
        size[1],
    ])
}

struct Badge<T> {
    state: PairDivider,
    font: String,
    ink: [u8; 4],
    panel: Rect,
    palette: Option<crate::backend::api::PairPalette>,
    texture: T,
    size: [f32; 2],
}
pub(crate) struct Overlay<T> {
    state: Option<PairDivider>,
    palette: Option<crate::backend::api::PairPalette>,
    badge: Option<Badge<T>>,
}
impl<T> Default for Overlay<T> {
    fn default() -> Self {
        Self {
            state: None,
            palette: None,
            badge: None,
        }
    }
}
impl<T> Overlay<T> {
    pub(crate) fn state(&self) -> Option<PairDivider> {
        self.state
    }
    pub(crate) fn set(&mut self, state: Option<PairDivider>) -> bool {
        let state = state.filter(|s| geometry(s).is_some());
        if self.state == state {
            return false;
        }
        self.state = state;
        if state.is_none() {
            self.palette = None;
        }
        true
    }
    /// The palette holds a modal grab. Draw it with modal panels, above
    /// transient feedback, while the ordinary handle stays in the snap pass.
    pub(crate) fn palette_open(&self) -> bool {
        self.palette.is_some()
    }

    pub(crate) fn set_palette(
        &mut self,
        palette: Option<crate::backend::api::PairPalette>,
    ) -> bool {
        if self.palette == palette {
            return false;
        }
        self.palette = palette;
        true
    }

    pub(crate) fn release(&mut self, mut delete: impl FnMut(T)) {
        if let Some(b) = self.badge.take() {
            delete(b.texture);
        }
    }
    pub(crate) fn refresh(
        &mut self,
        mut upload: impl FnMut(&[u8], u32, u32) -> Option<T>,
        delete: impl FnMut(T),
    ) {
        let Some(state) = self
            .state
            .filter(|s| s.hovered || s.dragging || self.palette.is_some())
        else {
            self.release(delete);
            return;
        };
        let cfg = crate::config::CONFIG.load();
        let font = cfg.system_ui_font();
        let ui = ui_theme::palette();
        if self.badge.as_ref().is_some_and(|b| {
            b.state == state
                && b.palette == self.palette
                && b.font == font
                && b.ink == ui.item_ink
                && b.panel == ui.panel
        }) {
            return;
        }
        self.release(delete);
        let (data, w, h) = self
            .palette
            .as_ref()
            .map_or_else(|| raster(&state), super::pair_palette::raster);
        if w > 0
            && h > 0
            && let Some(texture) = upload(&data, w, h)
        {
            self.badge = Some(Badge {
                state,
                palette: self.palette.clone(),
                font: font.into(),
                ink: ui.item_ink,
                panel: ui.panel,
                texture,
                size: [w as f32, h as f32],
            });
        }
    }
    pub(crate) fn badge(&self) -> Option<(&T, Rect)> {
        let state = self.state?;
        let b = self.badge.as_ref()?;
        let rect = if let Some(palette) = &self.palette {
            super::pair_palette::geometry(palette)?.panel
        } else {
            label_rect(&state, b.size)?
        };
        Some((&b.texture, rect))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::api::CompositorRect;
    #[test]
    fn hit_handle_and_preview_use_the_same_negative_origin_split() {
        let state = PairDivider {
            work_area: CompositorRect::new(-741., 52., 741., 598.),
            split_x: -371.,
            proposed_x: Some(-494.),
            hovered: true,
            dragging: true,
        };
        let g = geometry(&state).unwrap();
        assert_eq!(g.split, -494.);
        assert!(g.handle[0] >= g.hit[0] && g.handle[0] + g.handle[2] <= g.hit[0] + g.hit[2]);
        assert!(
            controls(&state)
                .iter()
                .all(|c| c.rect.iter().all(|v| v.is_finite()))
        );
        let (pixels, w, h) = raster(&state);
        assert_eq!(pixels.len(), (w * h * 4) as usize);
        let r = label_rect(&state, [w as f32, h as f32]).unwrap();
        assert!(r[0] >= -741. && r[0] + r[2] <= 0.);
        let mut bad = state;
        bad.proposed_x = Some(f32::NAN);
        assert!(geometry(&bad).is_none());
    }
}
