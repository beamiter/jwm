//! Only a glyph's actual raster inputs can invalidate its texture. A crop
//! move, a hover wash or a disabled button changes how it is drawn. Resizing
//! a crop normally changes just the dimension readout.

use super::{ButtonFace, ScreenshotToolbar, ToolbarIcon, icon_extent, icon_rgba, label_font_size};
use crate::backend::compositor_common::ui_theme;
use crate::backend::compositor_font;

struct Key {
    face: ButtonFace,
    ink: [u8; 4],
    size: f32,
}

#[derive(Default)]
pub(crate) struct Glyphs {
    keys: Vec<Key>,
    font: String,
}

impl Glyphs {
    /// Texture handles stay in their owning GL context. This object remembers
    /// only the inputs for each slot, never a bitmap or a graphics resource.
    pub(crate) fn refresh<T>(
        &mut self,
        bar: &ScreenshotToolbar,
        slots: &mut Vec<Option<(T, u32, u32)>>,
        mut upload: impl FnMut(&[u8], u32, u32) -> Option<(T, u32, u32)>,
        mut retire: impl FnMut(T),
    ) {
        let ui = ui_theme::palette();
        let config = crate::config::CONFIG.load();
        let font = config.system_ui_font();
        let new_font = font != self.font;
        if new_font {
            font.clone_into(&mut self.font);
        }
        let count = bar.buttons.len();
        self.keys.truncate(count);
        if slots.len() > count {
            for (texture, _, _) in slots.drain(count..).flatten() {
                retire(texture);
            }
        }
        slots.resize_with(count, || None);
        for (index, (button, slot)) in bar.buttons.iter().zip(slots).enumerate() {
            let ink = if button.active {
                ui.title_ink
            } else {
                ui.label_ink
            };
            let ink = if button.face == ButtonFace::Icon(ToolbarIcon::Color) {
                button.tint.unwrap_or(ink)
            } else {
                ink
            };
            let size = bar.button_size;
            if slot.is_some()
                && self.keys.get(index).is_some_and(|key| {
                    key.face == button.face
                        && key.ink == ink
                        && key.size == size
                        && !(new_font && matches!(button.face, ButtonFace::Label(_)))
                })
            {
                continue;
            }

            let (pixels, w, h) = match &button.face {
                ButtonFace::Icon(icon) => icon_rgba(*icon, icon_extent(size), ink),
                ButtonFace::Label(text) => {
                    compositor_font::render_ui_text_to_rgba(text, font, label_font_size(size), ink)
                }
            };
            if let Some((texture, _, _)) = slot.take() {
                retire(texture);
            }
            if w > 0 && h > 0 {
                *slot = upload(&pixels, w, h);
            }
            let key = Key {
                face: button.face.clone(),
                ink,
                size,
            };
            if let Some(existing) = self.keys.get_mut(index) {
                *existing = key;
            } else {
                self.keys.push(key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::ToolbarButton;
    use super::*;

    #[test]
    fn only_a_changed_glyph_gets_a_new_texture_and_truncated_slots_retire_once() {
        let mut glyphs = Glyphs::default();
        let mut slots = Vec::new();
        let mut bar = ScreenshotToolbar {
            bar: [12., 22., 320., 46.],
            crop: None,
            button_size: 36.,
            buttons: vec![
                ToolbarButton::icon(ToolbarIcon::Color),
                ToolbarButton::icon(ToolbarIcon::Undo),
                ToolbarButton::label("80×98").available(true),
            ],
            hover_ease: Default::default(),
        };
        let mut next = 0;
        let mut update = |bar: &ScreenshotToolbar, fail: bool| {
            let mut retired = Vec::new();
            glyphs.refresh(
                bar,
                &mut slots,
                |_, w, h| {
                    next += 1;
                    (!fail).then_some((next, w, h))
                },
                |id| retired.push(id),
            );
            (
                slots
                    .iter()
                    .map(|slot| slot.map(|s| s.0))
                    .collect::<Vec<_>>(),
                retired,
            )
        };
        let initial = vec![Some(1), Some(2), Some(3)];
        assert_eq!(update(&bar, false), (initial.clone(), vec![]));
        bar.bar[0] += 18.;
        bar.buttons[0].hovered = true;
        bar.buttons[1].enabled = false;
        assert_eq!(update(&bar, false), (initial, vec![]));
        bar.buttons[2].face = ButtonFace::Label("81×98".to_owned());
        assert_eq!(
            update(&bar, false),
            (vec![Some(1), Some(2), Some(4)], vec![3])
        );
        bar.buttons[0].tint = Some([70, 20, 45, 255]);
        assert_eq!(update(&bar, true), (vec![None, Some(2), Some(4)], vec![1]));
        assert_eq!(
            update(&bar, false),
            (vec![Some(6), Some(2), Some(4)], vec![])
        );
        bar.buttons.truncate(1);
        assert_eq!(update(&bar, false), (vec![Some(6)], vec![2, 4]));
        bar.button_size += 1.;
        assert_eq!(update(&bar, false), (vec![Some(7)], vec![6]));
    }
}
