//! Divider controls share their geometry with the WM and their palette with
//! the desktop compositors. No client pixels or pointer targets are retained.
use super::{Builder, Canvas, Image, Rect};
use crate::backend::{api::PairDivider, compositor_common::pair_divider as shared};

#[derive(Default)]
pub(crate) struct Divider {
    state: shared::Overlay<Image>,
    controls: Vec<(Rect, Image)>,
    painted: Option<(PairDivider, [f32; 4], [f32; 4], [u8; 4])>,
}
impl Divider {
    pub(crate) fn state(&self) -> Option<PairDivider> {
        self.state.state()
    }
    pub(crate) fn set_palette(
        &mut self,
        palette: Option<crate::backend::api::PairPalette>,
    ) -> bool {
        self.state.set_palette(palette)
    }
    pub(crate) fn set(&mut self, state: Option<PairDivider>) -> bool {
        let changed = self.state.set(state);
        if changed {
            self.painted = None;
        }
        changed
    }
    pub(in super::super) fn append(&mut self, b: &mut Builder<'_>) {
        let Some(state) = self.state.state() else {
            self.state.release(drop);
            self.controls.clear();
            self.painted = None;
            return;
        };
        let ui = crate::backend::compositor_common::ui_theme::palette();
        let color = crate::config::CONFIG.load().behavior().snap_preview_color;
        let key = (state, color, ui.panel, ui.item_ink);
        if self.painted != Some(key) {
            self.controls.clear();
            let labels = Default::default();
            for control in shared::controls(&state) {
                let [x, y, w, h] = control.rect;
                let bounds = [x - 2., y - 2., w + 4., h + 4.];
                if let Some(mut canvas) = Canvas::new(bounds, 1., &labels) {
                    canvas.control(control);
                    let image = Image::new(&canvas.pixels);
                    let rect = [
                        canvas.origin[0],
                        canvas.origin[1],
                        canvas.pixels.width() as f32,
                        canvas.pixels.height() as f32,
                    ];
                    self.controls.push((rect, image));
                }
            }
            self.painted = Some(key);
        }
        self.state
            .refresh(|data, w, h| Image::from_rgba((data.to_vec(), w, h)), drop);
        if let Some((image, rect)) = self.state.badge() {
            image.draw(b, rect, 1.);
        }
        for (rect, image) in self.controls.iter().rev() {
            image.draw(b, *rect, 1.);
        }
    }
}
