//! Read-only picker detail. Only these four small textures change on a
//! selection move. Images reuse the selected row's asynchronous upload
//! or the window source already managed by the compositor.

use super::{Bitmap, SystemUiOverlay, font, panel, row_icons, ui_theme};
use crate::backend::api::SystemUiPicker;
use panel::{Control, ControlStyle, Rect, Size};
use ui_theme::UiPalette;

const PAD: f32 = 16.;
const DOT_SLOT: f32 = 16.;
const HEADER_GAP: f32 = 20.;
const TEXT_GAP: f32 = 6.;
const MEDIA_GAP: f32 = 12.;
pub(super) const SLOTS: usize = 4;

/// Keep original paragraph breaks and indentation. The last line must
/// signal that the excerpt continues, even when clipped at a line break.
pub(super) fn excerpt(text: &str, font: &str, px: f32, width: u32, limit: usize) -> String {
    if limit == 0 {
        return String::new();
    }
    let mut lines = Vec::new();
    for line in text.split('\n') {
        if line.is_empty() {
            lines.push(String::new());
        } else {
            lines.extend(font::wrap_paragraph(line, font, px, width, true));
        }
        if lines.len() > limit {
            lines.truncate(limit);
            lines[limit - 1].push('…');
            break;
        }
    }
    font::fit_ui_text_lines(&lines.join("\n"), font, px, width)
}

/// The answer fills the single selectable row. The other pane remains
/// read-only, so neither individual steps nor alternatives can be copied
/// in place of the actual result.
pub(super) fn answer(
    value: &str,
    panes: panel::PickerPanes,
    desc: &str,
    size: f32,
    scale: f32,
    ui: &UiPalette,
) -> Option<Bitmap> {
    let w = panes.list_width(0) as f32;
    let h = panes.min_height;
    let mut surface = super::surface::Surface::new(w, h, desc, scale)?;
    let width = w - 2. * PAD;
    let large = (size * 2.35).round();
    let measured = font::measure_ui_text_width(value, desc, large) as f32;
    let px = if measured > width - 1. {
        (large * (width - 2.) / measured).floor().max(size)
    } else {
        large
    };
    let label = surface.label("Result", size, width, ui.hint_ink);
    let number = surface.label(value, px, width, ui.panel_title_ink);
    surface.centered(label, w * 0.5, h * 0.34);
    surface.centered(number, w * 0.5, h * 0.58);
    Some(surface.image)
}

pub(super) fn rasterize(overlay: &SystemUiOverlay, viewport: Rect, scale: f32) -> [Bitmap; SLOTS] {
    if let Some(board) = overlay.notices() {
        let config = crate::config::CONFIG.load();
        return super::notices::detail(board, config.system_ui_font(), board.metrics.font, scale);
    }
    let panes = panel::PickerPanes::new(overlay, viewport);
    let (Some(detail), Some(width)) = (&overlay.picker_detail, panes.detail_width()) else {
        return Default::default();
    };
    let config = crate::config::CONFIG.load();
    let desc = config.system_ui_font();
    let size = font::ui_font_pixel_size(desc);
    let ui = ui_theme::palette();
    let inner = (width - 2. * PAD - 2.) as u32;
    let small = (size * 0.85).round().max(14.);
    let heading = (size * 1.24).round();
    let render = |text: &str, px, budget, ink| {
        let text = font::fit_ui_text(text, desc, px, budget);
        font::render_ui_rows(&text, desc, px, scale, ink, 0.)
    };
    let category = render(detail.category, small, inner / 2, ui.item_ink);
    let remaining =
        inner.saturating_sub((category.1 as f32 / scale + DOT_SLOT + 12.).ceil() as u32);
    let caption = render(&detail.caption, small, remaining, ui.hint_ink);
    if overlay.picker == Some(SystemUiPicker::Calculator) {
        // Keep one operation per line, including when numbers are long.
        let body = font::fit_ui_text_lines(&detail.body, desc, size, inner);
        let pitch = (size * 1.8).round().max(font::ui_line_height(desc, size));
        let body = font::render_ui_rows(&body, desc, size, scale, ui.item_ink, pitch);
        return [category, caption, Bitmap::default(), body];
    }
    let title = render(&detail.title, heading, inner, ui.panel_title_ink);

    // Reconstruct the logical list height, excluding the fractional guard.
    let rows = overlay
        .list_viewport
        .map_or(overlay.items.len(), |view| view.visible_rows);
    let row_height =
        super::row_pitch(overlay, viewport[3], size, ui).max(font::ui_line_height(desc, size));
    let height = panes
        .min_height
        .max(row_height * rows as f32 + 2. * panel::TEXT_PAD);
    let fixed = (category.2.max(caption.2) + title.2) as f32 / scale
        + 2. * PAD
        + HEADER_GAP
        + TEXT_GAP
        + 2. * panel::TEXT_PAD
        + 2.;
    let pitch = (size * 1.32).round().max(font::ui_line_height(desc, size));
    let limit = ((height - fixed) / pitch).floor().clamp(0., 16.) as usize;
    let body = excerpt(&detail.body, desc, size, inner, limit);
    let body = font::render_ui_rows(&body, desc, size, scale, ui.item_ink, pitch);
    [category, caption, title, body]
}

#[derive(Default)]
pub(crate) struct Detail {
    pub(crate) positions: [Option<(f32, f32)>; SLOTS],
    pub(crate) controls: [Option<Control>; 4],
    pub(crate) image: Option<Rect>,
    pub(crate) window: Option<Rect>,
}

impl Detail {
    pub(crate) fn sizes(dims: &impl Fn(usize) -> Size) -> [Size; SLOTS] {
        std::array::from_fn(|i| dims(super::DETAIL_START + i))
    }

    pub(crate) fn layout(
        layout: &panel::PanelContents,
        overlay: &SystemUiOverlay,
        style: &ControlStyle<'_>,
        [category, caption, title, body]: [Size; SLOTS],
        has_image: bool,
        has_window: bool,
    ) -> Self {
        let mut out = Self::default();
        if let (Some(board), Some(frame)) = (overlay.notices(), layout.detail_frame) {
            out.positions[0] = Some((
                frame[0] + frame[2] - board.metrics.toolbar[0],
                layout.title[1] - 1.,
            ));
            out.positions[1] = Some((frame[0], frame[1]));
            return out;
        }
        let (Some(frame), Some(detail)) = (layout.detail_frame, overlay.picker_detail.as_ref())
        else {
            return out;
        };
        let [x, y, w, h] = frame;
        let left = (x + PAD).round();
        let top = (y + PAD).round();
        let width = w - 2. * PAD;
        let header_h = category.1.max(caption.1);
        let rule_y = top + header_h + HEADER_GAP * 0.5;
        let ink = |alpha| UiPalette::ink(style.ui.hint_ink, alpha * style.opacity);
        out.controls[0] = Some(Control {
            rect: frame,
            radius: panel::QUERY_RADIUS,
            fill: UiPalette::faded(style.ui.field, style.opacity * 0.76),
            stroke: Some(ink(0.14)),
        });
        out.controls[1] = Some(Control {
            rect: [left + 2., (top + header_h * 0.5 - 4.).round(), 8., 8.],
            radius: 4.,
            fill: UiPalette::faded(style.accent, style.opacity),
            stroke: None,
        });
        out.controls[2] = Some(Control {
            rect: [left, rule_y.round(), width, 1.],
            radius: 0.,
            fill: ink(0.2),
            stroke: None,
        });
        out.positions[0] = Some((left + DOT_SLOT, top));
        out.positions[1] = Some(((x + w - PAD - caption.0).round(), top));

        let mut cursor = top + header_h + HEADER_GAP;
        let bottom = y + h - PAD;
        let text_h = title.1
            + body.1
            + if title.1 > 0. && body.1 > 0. {
                TEXT_GAP
            } else {
                0.
            };
        let room = bottom - cursor - text_h;
        let is_launcher = overlay.picker == Some(SystemUiPicker::Launcher);
        let media_h = (room - MEDIA_GAP).min(if has_window {
            300.
        } else if is_launcher {
            row_icons::ROW_ICON_DECODE_EDGE as f32
        } else {
            240.
        });
        let media = (has_window || has_image || detail.color.is_some()) && media_h >= 24.;
        if is_launcher || overlay.picker == Some(SystemUiPicker::Calculator) {
            cursor += (room - if media { media_h + MEDIA_GAP } else { 0. }).max(0.) * 0.5;
        }
        if media {
            let rect = [left, cursor.round(), width, media_h.floor()];
            if has_window {
                out.window = Some(rect);
            } else if let Some(color) = detail.color {
                out.controls[3] = Some(Control {
                    rect,
                    radius: panel::SELECTION_RADIUS,
                    fill: UiPalette::faded(color, style.opacity),
                    stroke: Some(ink(0.28)),
                });
            } else {
                out.image = Some(rect);
            }
            cursor += media_h + MEDIA_GAP;
        }
        for (slot, (tw, th)) in [(2, title), (3, body)] {
            if th > 0. && tw <= width && cursor + th <= bottom + 1. {
                let tx = if is_launcher && (has_window || slot == 2 || !detail.body.contains('\n'))
                {
                    left + (width - tw) * 0.5
                } else {
                    left
                };
                out.positions[slot] = Some((tx.round(), cursor.round()));
                cursor += th + TEXT_GAP;
            }
        }
        out
    }
}

/// The selected visible row is the only legal source for an enlarged
/// icon. A missing decode, a scrolled-off selection or a replaced band
/// immediately falls back to text.
pub(crate) fn selected_image<T: Copy>(
    overlay: &SystemUiOverlay,
    layout: &panel::PanelContents,
    icons: Option<&[Option<String>]>,
    cache: &row_icons::RowIconCache<(T, u32, u32)>,
) -> Option<(T, u32, u32)> {
    layout.detail_frame?;
    let key = icons?.get(overlay.selected?)?.as_deref()?;
    cache.get(key).copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::api::{PickerDetail, ScrollWindow, SystemUiListViewport};
    use crate::backend::compositor_common::panel_text::{self, PickerLabels};

    fn fixture() -> SystemUiOverlay {
        SystemUiOverlay {
            picker: Some(SystemUiPicker::Clipboard),
            title: "Clipboard".into(),
            query: Some(String::new()),
            query_prompt: Some("Search"),
            selected: Some(1),
            items: vec!["Sample".into(), "#123456".into(), "Guard".into()],
            row_details: vec!["2  ·  7 chars".into(); 3],
            hint: "Enter copy".into(),
            scroll: Some(ScrollWindow {
                first: 1,
                visible: 2,
                total: 8,
            }),
            list_viewport: Some(SystemUiListViewport {
                rows: 3,
                visible_rows: 2,
                fraction: 0.25,
            }),
            picker_detail: Some(PickerDetail {
                category: "Color",
                title: "#123456".into(),
                body: "rgb(18, 52, 86)".into(),
                caption: "100% opacity".into(),
                color: Some([0.07, 0.20, 0.34, 1.]),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn split_preserves_scrolling_hit_targets_and_clearance_at_every_scale() {
        let overlay = fixture();
        let viewport = [0., 0., 1024., 700.];
        let panes = panel::PickerPanes::new(&overlay, viewport);
        for scale in [1., 1.25, 1.5, 2.] {
            let textures: Vec<_> =
                panel_text::updates(&overlay, viewport, scale, None, |_| false, true)
                    .enumerate()
                    .map(|(i, (slot, bitmap))| {
                        assert_eq!(i, slot);
                        bitmap
                    })
                    .collect();
            assert_eq!(textures.len(), panel_text::SLOTS);
            let dims = |i: usize| (textures[i].1 as f32 / scale, textures[i].2 as f32 / scale);
            let picker = PickerLabels::new(&dims);
            let raw = panel::SectionSizes {
                title: dims(0),
                query: dims(1),
                items: (dims(2).0 + picker.reserved_width(), dims(2).1),
                hint: dims(3),
                row_icons: 0.,
            };
            let visible = panel::visible_section_sizes(raw, 3, overlay.list_viewport);
            let (w, h) = panes.target_size(&visible, viewport[2], 0.);
            let card = [-1060., 35., w, h];
            let layout = panes.layout(card, &raw, &overlay, overlay.selected);
            let frame = layout.detail_frame.unwrap();
            let hit = panel::HitGeometry::new(card, &layout, 3);
            let [x, y, sw, sh] = layout.selection.unwrap();
            let center = (y + sh * 0.5) as f64;
            assert!(matches!(
                hit.hit_test((x + sw - 1.) as f64, center),
                panel::Hit::Item(1, _)
            ));
            assert_eq!(
                hit.hit_test((frame[0] + 1.) as f64, center),
                panel::Hit::Panel
            );
            assert_eq!(
                hit.hit_test((x + 1.) as f64, (frame[1] + frame[3] - 1.) as f64),
                panel::Hit::Panel
            );
            let track = layout.scroll_track.unwrap();
            assert!(x + sw <= track[0] && track[0] + track[2] < frame[0]);
            assert!(matches!(
                hit.hit_test((track[0] + 1.) as f64, center),
                panel::Hit::Scrollbar(_)
            ));
            assert!(frame[1] + frame[3] < layout.divider.unwrap()[1]);
            let labels = picker.layout(&layout, card, &raw, &overlay);
            let chip = layout
                .theme_swatch_rect(card, 1, 80, picker.reserved_width())
                .unwrap();
            assert!(chip[0] + chip[2] < labels.positions[0].unwrap().0);
            let style = ControlStyle {
                ui: ui_theme::palette(),
                accent: [1.; 4],
                opacity: 1.,
            };
            let detail = Detail::layout(
                &layout,
                &overlay,
                &style,
                Detail::sizes(&dims),
                false,
                false,
            );
            assert!(detail.positions.iter().all(Option::is_some));
            let swatch = detail.controls[3].as_ref().unwrap().rect;
            assert!(swatch[1] + swatch[3] < detail.positions[2].unwrap().1);
            assert!(
                panes
                    .layout([0., 0., w * 0.7, h], &raw, &overlay, None)
                    .detail_frame
                    .is_none()
            );
        }
    }

    #[test]
    fn preview_updates_only_touch_detail_slots_and_clear_them_on_fallback() {
        let mut overlay = fixture();
        let viewport = [0., 0., 1024., 700.];
        let partial = |overlay: &SystemUiOverlay, viewport| {
            panel_text::updates(
                overlay,
                viewport,
                1.,
                None,
                |_| panic!("read list on selection"),
                false,
            )
            .map(|(i, b)| (i, b.1))
            .collect::<Vec<_>>()
        };
        let slots = partial(&overlay, viewport);
        assert_eq!(slots.len(), SLOTS);
        assert!(
            slots
                .iter()
                .all(|(i, w)| *i >= panel_text::DETAIL_START && *w > 0)
        );
        let empty = |overlay: &SystemUiOverlay, vp| {
            assert!(partial(overlay, vp).iter().all(|(_, w)| *w == 0))
        };
        empty(&overlay, [0., 0., 640., 700.]);
        empty(&overlay, [0., 0., 1024., 300.]);
        overlay.locked = true;
        empty(&overlay, viewport);
        overlay.locked = false;
        overlay.picker = Some(SystemUiPicker::Switcher);
        empty(&overlay, viewport);
        overlay.picker = Some(SystemUiPicker::Clipboard);
        overlay.query_prompt = None;
        empty(&overlay, viewport);
    }

    #[test]
    fn calculator_has_one_copy_target_and_a_read_only_explanation() {
        let mut overlay = SystemUiOverlay {
            picker: Some(SystemUiPicker::Calculator),
            title: "Calculator".into(),
            query: Some("1+2+3+4+5".into()),
            query_prompt: Some("Search"),
            items: vec!["=  15".into()],
            selected: Some(0),
            hint: "Enter copy".into(),
            picker_detail: Some(PickerDetail {
                category: "Arithmetic",
                title: "15".into(),
                caption: "4 steps".into(),
                body: "1 + 2 = 3\n3 + 3 = 6\n6 + 4 = 10\n10 + 5 = 15".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let viewport = [0., 0., 1024., 700.];
        let panes = panel::PickerPanes::new(&overlay, viewport);
        assert!(overlay.picker_metrics().is_none());
        for scale in [1., 1.25, 1.5, 2.] {
            let textures = panel_text::updates(&overlay, viewport, scale, None, |_| false, true)
                .map(|(_, (_, w, h))| (w as f32 / scale, h as f32 / scale))
                .collect::<Vec<_>>();
            let raw = panel::SectionSizes {
                title: textures[0],
                query: textures[1],
                items: textures[2],
                hint: textures[3],
                row_icons: 0.,
            };
            let (w, h) = panes.target_size(&raw, viewport[2], 0.);
            let card = [40., 20., w, h];
            let layout = panes.layout(card, &raw, &overlay, overlay.selected);
            let [x, y, sw, sh] = layout.selection.unwrap();
            let frame = layout.detail_frame.unwrap();
            assert!(sh >= panes.min_height && x + sw < frame[0]);
            let hit = panel::HitGeometry::new(card, &layout, 1);
            let middle = (y + sh * 0.5) as f64;
            assert!(matches!(
                hit.hit_test((x + sw * 0.5) as f64, middle),
                panel::Hit::Item(0, _)
            ));
            assert_eq!(
                hit.hit_test((frame[0] + frame[2] * 0.5) as f64, middle),
                panel::Hit::Panel
            );
            let style = ControlStyle {
                ui: ui_theme::palette(),
                accent: [1.; 4],
                opacity: 1.,
            };
            let sizes = Detail::sizes(&|slot| textures[slot]);
            let detail = Detail::layout(&layout, &overlay, &style, sizes, false, false);
            let (_, top) = detail.positions[3].expect("all four steps fit");
            assert!(top + sizes[3].1 <= frame[1] + frame[3] - PAD + 1.);
        }
        for small in [[0., 0., 620., 800.], [0., 0., 1024., 300.]] {
            assert!(
                panel::PickerPanes::new(&overlay, small)
                    .detail_width()
                    .is_none()
            );
        }
        overlay.selected = None;
        assert!(
            panel::PickerPanes::new(&overlay, viewport)
                .detail_width()
                .is_none()
        );
    }

    #[test]
    fn text_keeps_words_indentation_and_explicit_line_breaks() {
        let font = "DejaVu Sans 11";
        let width = font::measure_ui_text_width("one two thr", font, 18.);
        let text = excerpt("one two three\n  four\nfive\nsix", font, 18., width, 3);
        assert_eq!(text, "one two\nthree\n  four…");
        let url = excerpt(&"x".repeat(512), font, 18., width, 3);
        assert_eq!(url.lines().count(), 3);
        assert!(url.ends_with('…'));
    }
}
