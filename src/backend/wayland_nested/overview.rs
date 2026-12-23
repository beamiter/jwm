//! Live Exposé scene for both nested Wayland hosts. The grid, navigation,
//! transfer proxy and shelf use the same physical coordinates as the WM.
//! Only glyphs and controls are cached. Client pixels stay on the live trees.
use super::{
    Builder, CONFIG, Canvas, Color32F, Id, Instant, JwmWaylandState, Kind, MemoryRenderBuffer,
    MemoryRenderBufferRenderElement, NestedElement, Physical, Rect, Rectangle,
    SolidColorRenderElement, UiPalette, panel, pixmap, sheet_buffer, ui_theme, workspace_preview,
};
use crate::backend::{
    api::{ExposeNavDirection, ExposeSearch},
    common_define::WindowId,
    compositor_common::expose::{self, ExposeEntry, TransferCue, search::SearchBar, shelf::Shelf},
    compositor_font,
};
use std::sync::Arc;

struct Image {
    buffer: MemoryRenderBuffer,
    size: [f32; 2],
}

impl Image {
    fn from_rgba(bitmap: (Vec<u8>, u32, u32)) -> Option<Self> {
        pixmap(bitmap).as_ref().map(Self::new)
    }

    fn new(image: &tiny_skia::Pixmap) -> Self {
        Self {
            buffer: sheet_buffer(image),
            size: [image.width() as f32, image.height() as f32],
        }
    }

    fn draw(&self, b: &mut Builder<'_>, [x, y, w, h]: Rect, alpha: f32) {
        let size =
            smithay::utils::Size::<i32, Physical>::from((w.round() as i32, h.round() as i32));
        if size.is_empty() {
            return;
        }
        if let Ok(element) = MemoryRenderBufferRenderElement::from_buffer(
            b.renderer,
            (x.round() as f64, y.round() as f64),
            &self.buffer,
            Some(alpha),
            None,
            Some(size.to_f64().to_logical(b.scale).to_i32_round()),
            Kind::Unspecified,
        ) {
            b.frame.elements.push(NestedElement::Memory(element));
        }
    }
}

#[derive(Default)]
pub(crate) struct Overview {
    active: bool,
    entries: Vec<ExposeEntry<WindowId>>,
    screen: [f32; 2],
    last_tick: Option<Instant>,
    opacity: f32,
    cue: Option<TransferCue>,
    search: Option<ExposeSearch>,
    shade: Option<(Id, Rect)>,
    pub(crate) shelf: Option<Arc<Shelf>>,
    field: Option<(Rect, Image)>,
    titles: Vec<Option<Image>>,
    shelf_labels: Vec<Option<Image>>,
    shelf_art: Option<(Rect, Image)>,
}

impl Overview {
    pub(crate) fn active(&self) -> bool {
        self.active
    }

    pub(crate) fn set_search(&mut self, next: Option<ExposeSearch>) -> bool {
        if self.search == next {
            return false;
        }
        self.search = next;
        // A click can begin editing without rebuilding the grid.
        self.field = None;
        self.active
    }

    pub(crate) fn hover(&mut self, x: f32, y: f32) -> bool {
        self.active && self.cue.is_none() && self.select(self.hit(x, y))
    }

    pub(crate) fn animating(&self) -> bool {
        self.last_tick.is_some()
    }

    pub(crate) fn set(
        &mut self,
        active: bool,
        windows: Vec<(WindowId, i32, i32, u32, u32, String)>,
        screen: [f32; 2],
    ) {
        if !active {
            *self = Self::default();
            return;
        }
        let config = CONFIG.load();
        let motion = config.motion_enabled() && !windows.is_empty();
        let gap = config.behavior().expose_gap;
        self.entries = expose::rebuild(
            screen,
            if gap.is_finite() {
                gap.clamp(0., 512.)
            } else {
                20.
            },
            windows,
            &self.entries,
            self.shelf.as_deref(),
            motion,
        );
        self.screen = screen;
        self.cue = None;
        self.shelf_art = None;
        self.opacity = if !self.active && motion { 0. } else { 1. };
        self.last_tick = motion.then(Instant::now);
        self.active = true;
        let font = config.system_ui_font();
        let px = compositor_font::ui_font_pixel_size(font);
        let ui = ui_theme::palette();
        self.titles = self
            .entries
            .iter()
            .map(|entry| {
                Image::from_rgba(expose::label::raster(
                    &entry.title,
                    font,
                    px,
                    ui.title_ink,
                    ui.panel,
                    entry.title_budget(),
                ))
            })
            .collect();
        for (entry, title) in self.entries.iter_mut().zip(&self.titles) {
            entry.label_size = title.as_ref().map_or([0.; 2], |image| image.size);
        }
        self.shelf_labels = self
            .shelf
            .as_ref()
            .map(|shelf| {
                shelf
                    .labels(font, px)
                    .into_iter()
                    .map(Image::from_rgba)
                    .collect()
            })
            .unwrap_or_default();
        self.field = None;
    }

    pub(crate) fn transfer(&mut self, cue: Option<TransferCue>) -> bool {
        if !self.active || self.cue == cue {
            return false;
        }
        if self.cue.and_then(|c| c.target) != cue.and_then(|c| c.target) {
            self.shelf_art = None;
        }
        self.cue = cue;
        true
    }

    pub(crate) fn hit(&self, x: f32, y: f32) -> Option<WindowId> {
        expose::hit(&self.entries, x, y)
    }

    pub(crate) fn selected(&self) -> Option<WindowId> {
        self.entries.iter().find(|e| e.is_hovered).map(|e| e.id)
    }

    pub(crate) fn select(&mut self, window: Option<WindowId>) -> bool {
        let mut changed = false;
        for entry in &mut self.entries {
            let hover = Some(entry.id) == window;
            changed |= entry.is_hovered != hover;
            entry.is_hovered = hover;
        }
        changed
    }

    pub(crate) fn step(&mut self, dir: ExposeNavDirection) -> bool {
        let current = self.entries.iter().position(|e| e.is_hovered);
        let cols = expose::expose_grid_cols(self.entries.len(), self.screen[0], self.screen[1]);
        let next = expose::move_expose_selection(current, dir, self.entries.len(), cols)
            .map(|idx| self.entries[idx].id);
        self.select(next)
    }

    fn tick(&mut self, now: Instant) {
        if let Some(last) = self.last_tick {
            let dt = now
                .saturating_duration_since(last)
                .as_secs_f32()
                .clamp(0.001, 0.1);
            let result =
                expose::tick_expose_entries(&mut self.entries, true, &mut self.opacity, dt);
            self.last_tick = result.keep_animating.then_some(now);
        }
    }

    fn shelf(&mut self, b: &mut Builder<'_>, style: &panel::ControlStyle<'_>) {
        let Some(shelf) = &self.shelf else {
            return;
        };
        for (index, [cx, cy]) in shelf.label_positions(self.cue) {
            if let Some(Some(label)) = self.shelf_labels.get(index) {
                let [w, h] = label.size;
                label.draw(b, [cx - w * 0.5, cy - h * 0.5, w, h], 1.);
            }
        }
        if self.shelf_art.is_none() {
            let rect = shelf.geometry.panel;
            let labels = Default::default();
            if let Some(mut canvas) = Canvas::new(rect, 1., &labels) {
                for control in shelf.controls(style, self.cue.and_then(|c| c.target)) {
                    canvas.control(control);
                }
                let image = Image::new(&canvas.pixels);
                let [x, y] = canvas.origin;
                self.shelf_art = Some(([x, y, image.size[0], image.size[1]], image));
            }
        }
        if let Some((rect, image)) = &self.shelf_art {
            image.draw(b, *rect, 1.);
        }
    }

    pub(in super::super) fn append(
        &mut self,
        b: &mut Builder<'_>,
        clients: &JwmWaylandState,
        size: (i32, i32),
    ) {
        self.tick(Instant::now());
        let ui = ui_theme::palette();
        let config = CONFIG.load();
        let accent = ui.panel_accent(UiPalette::configured_accent(&config));
        if self.field.is_none()
            && let Some(search) = &self.search
        {
            let font = config.system_ui_font();
            let px = compositor_font::ui_font_pixel_size(font);
            let [w, h] = self.screen;
            if let Some(bar) = SearchBar::new([0., 0., w, h], px) {
                self.field =
                    Image::from_rgba(bar.raster(search, font)).map(|image| (bar.rect, image));
            }
        }
        if let Some((rect, field)) = &self.field {
            field.draw(b, *rect, 1.);
        }
        // Smithay draws front to back. Reverse the shared painter's order so
        // the drag proxy stays above the source, miniatures and shelf.
        let order: Vec<_> =
            expose::paint_order(&self.entries, self.cue, self.shelf.as_deref(), self.screen)
                .collect();
        for (index, miniature) in order.into_iter().rev() {
            let entry = &self.entries[index];
            let rect = miniature.unwrap_or([
                entry.current_x,
                entry.current_y,
                entry.current_w,
                entry.current_h,
            ]);
            let [x, y, w, h] = rect;
            let source = miniature.is_none() && self.cue.is_some_and(|cue| cue.source == index);
            let alpha = if source { 0.42 } else { 1. };
            if miniature.is_none()
                && let Some(Some(title)) = self.titles.get(index)
                && let Some(label) = entry.caption(rect, title.size)
            {
                title.draw(b, label, alpha * self.opacity);
            }
            let tile = workspace_preview::Tile::overview(entry.id, rect);
            workspace_preview::append(b, clients, &[tile], [0., 0.], alpha);
            if miniature.is_none() {
                let selected = entry.is_hovered && !source;
                let pad = if selected { 4. } else { 1. };
                let edge = if selected {
                    accent
                } else {
                    UiPalette::ink(ui.hint_ink, 0.32)
                };
                solid(
                    b,
                    Id::new(),
                    [x - pad, y - pad, w + 2. * pad, h + 2. * pad],
                    UiPalette::faded(edge, self.opacity),
                );
            }
        }
        self.shelf(
            b,
            &panel::ControlStyle {
                ui,
                accent,
                opacity: 1.,
            },
        );
        let mut shade = ui.lock_backdrop;
        shade[3] = 0.78;
        if self.shade.as_ref().is_none_or(|(_, old)| *old != shade) {
            self.shade = Some((Id::new(), shade));
        }
        if let Some((id, color)) = &self.shade {
            solid(
                b,
                id.clone(),
                [0., 0., size.0 as f32, size.1 as f32],
                *color,
            );
        }
    }
}

fn solid(b: &mut Builder<'_>, id: Id, [x, y, w, h]: Rect, [r, g, blue, a]: Rect) {
    let rect = Rectangle::<i32, Physical>::new(
        (x.round() as i32, y.round() as i32).into(),
        (w.round() as i32, h.round() as i32).into(),
    );
    if !rect.is_empty() {
        b.frame
            .elements
            .push(NestedElement::Solid(SolidColorRenderElement::new(
                id,
                rect,
                0usize,
                Color32F::new(r * a, g * a, blue * a, a),
                Kind::Unspecified,
            )));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_pointer_and_drag_share_the_displayed_cells() {
        let mut grid = Overview::default();
        let windows = (1..=5)
            .map(|id| {
                (
                    WindowId::from_raw(id),
                    0,
                    0,
                    420,
                    250,
                    format!("Window {id}"),
                )
            })
            .collect();
        grid.set(true, windows, [1280., 800.]);
        let start = Instant::now();
        for i in 1..=20 {
            grid.tick(start + std::time::Duration::from_millis(i * 90));
        }
        assert!(!grid.animating());
        let second = &grid.entries[1];
        let (x, y) = (
            second.current_x + second.current_w / 2.,
            second.current_y + second.current_h / 2.,
        );
        assert!(grid.hover(x, y));
        assert_eq!(grid.selected(), Some(WindowId::from_raw(2)));
        assert!(grid.step(ExposeNavDirection::Down));
        assert_eq!(grid.selected(), Some(WindowId::from_raw(5)));
        assert!(grid.transfer(Some(TransferCue {
            source: 4,
            target: None,
            pointer: Some([x, y])
        })));
        assert!(!grid.hover(x, y));
        assert_eq!(grid.selected(), Some(WindowId::from_raw(5)));
        assert!(grid.transfer(None));
        assert!(grid.hover(x, y));
        assert_eq!(grid.selected(), Some(WindowId::from_raw(2)));
    }

    #[test]
    fn an_empty_filter_is_modal_but_has_no_window_targets() {
        let mut grid = Overview::default();
        grid.set_search(Some(ExposeSearch {
            query: "absent".into(),
            editing: true,
            matches: 0,
            total: 3,
        }));
        grid.set(true, Vec::new(), [800., 600.]);
        assert!(grid.active());
        assert!(!grid.animating());
        assert_eq!(grid.hit(400., 300.), None);
        assert!(!grid.step(ExposeNavDirection::Right));
        assert!(grid.search.is_some());
        grid.set(false, Vec::new(), [800., 600.]);
        assert!(!grid.active());
        assert!(grid.search.is_none());
    }
}
