//! Picker detail. Only these small textures change on a
//! selection move. Images reuse the selected row's asynchronous upload
//! or the window source already managed by the compositor.

use super::{Bitmap, SystemUiOverlay, font, panel, row_icons, ui_theme};
#[cfg(test)]
use crate::backend::api::ColorFormat;
use crate::backend::api::{
    ClipboardAction, ClipboardPreview, ClipboardSeparator, MoveDirection, SystemUiButton,
    SystemUiButtonState, SystemUiPicker,
};
use panel::{Control, ControlStyle, Rect, Size};
use ui_theme::UiPalette;

const PAD: f32 = 16.;
const DOT_SLOT: f32 = 16.;
const HEADER_GAP: f32 = 20.;
const TEXT_GAP: f32 = 6.;
const MEDIA_GAP: f32 = 12.;
// Three clipboard actions may occupy all standard slots below the header.
// Keep an independent, non-interactive excerpt only when all three are used.
const EXTRA_EXCERPT: usize = 4;
pub(super) const SLOTS: usize = EXTRA_EXCERPT + 1;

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

/// Prefer a query boundary to a mid-field break on long addresses. Only
/// insert a break into the display copy if the whole address still fits.
fn link_excerpt(text: &str, desc: &str, size: f32, width: u32, limit: usize) -> String {
    if limit > 1 {
        let rows = font::wrap_paragraph(text, desc, size, width, false);
        if rows.len() > 1
            && let Some(at) = rows[0].rfind(['?', '&', '#'])
            && at > 0
        {
            let (head, tail) = text.split_at(at);
            let rest = font::wrap_paragraph(tail, desc, size, width, false);
            if rest.len() < limit {
                return font::fit_ui_text_lines(
                    &format!("{head}\n{}", rest.join("\n")),
                    desc,
                    size,
                    width,
                );
            }
        }
    }
    excerpt(text, desc, size, width, limit)
}

// A 64-bit binary literal can exceed a whole row at the user's font
// size. Keep the copy target intact and split only the drawn digits.
fn binary_rows<'a>(value: &'a str, desc: &str, size: f32, width: u32) -> Option<[&'a str; 2]> {
    let digits = value
        .strip_prefix('-')
        .unwrap_or(value)
        .strip_prefix("0b")?;
    if digits.len() <= 8
        || !digits.bytes().all(|b| matches!(b, b'0' | b'1'))
        || (digits.len() <= 32 && font::measure_ui_text_width(value, desc, size) <= width)
    {
        return None;
    }
    let (hi, lo) = value.split_at(value.len() - digits.len().div_ceil(8) * 4);
    Some([hi, lo])
}

// At large font settings the split panel can still be too narrow for
// 32 digits. Scale the glyph advances, keeping the outer padding fixed.
fn binary_size<'a>(
    lines: impl IntoIterator<Item = &'a str>,
    desc: &str,
    size: f32,
    width: f32,
) -> f32 {
    let measured = lines
        .into_iter()
        .map(|line| font::measure_ui_text_width(line, desc, size))
        .max()
        .unwrap_or_default() as f32;
    let padding = 2. * panel::TEXT_PAD;
    if measured <= width || measured <= padding {
        return size;
    }
    let fitted = size * (width - padding).max(0.) / (measured - padding);
    fitted.floor().max(size.min(12.))
}

// Both halves share one row texture and therefore a single hit target.
pub(super) fn compact_binary(
    value: &str,
    desc: &str,
    size: f32,
    scale: f32,
    width: u32,
    pitch: f32,
) -> Option<Bitmap> {
    // The compact one-line fallback also draws the calculator's "=  ".
    let unprefixed = value.strip_prefix('-').unwrap_or(value);
    let available = if unprefixed.starts_with("0b") && unprefixed.len() <= 34 {
        width.saturating_sub(font::measure_ui_text_width("=  ", desc, size))
    } else {
        width
    };
    let rows = binary_rows(value, desc, size, available)?;
    // Rows share one pair of outer text pads. Round down before rasterizing
    // so an odd logical pitch cannot expand the single hit target.
    let half = (pitch * 0.5).floor();
    let natural = font::ui_line_height(desc, size);
    let max_px = (size * (half / natural.max(1.)).min(1.)).floor();
    let px = binary_size(rows, desc, max_px, width as f32);
    let text = font::render_ui_rows(
        &rows.join("\n"),
        desc,
        px,
        scale,
        ui_theme::palette().item_ink,
        half,
    );
    let height = ((pitch + 2. * panel::TEXT_PAD) * scale).ceil();
    (text.1 != 0 && text.1 as f32 <= (width as f32 * scale).ceil() && text.2 as f32 <= height)
        .then_some(text)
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
    let label = surface.label("Result", size, width, ui.hint_ink);
    let available = (width - 1.).max(0.) as u32;
    if let Some(rows) = binary_rows(value, desc, size, available) {
        let px = binary_size(rows, desc, large, available as f32);
        surface.centered(label, w * 0.5, h * 0.27);
        for (line, center) in rows.into_iter().zip([0.49, 0.69]) {
            let number = surface.label(line, px, width, ui.panel_title_ink);
            surface.centered(number, w * 0.5, h * center);
        }
    } else {
        let measured = font::measure_ui_text_width(value, desc, large) as f32;
        let px = if measured > width - 1. {
            (large * (width - 2.) / measured).floor().max(size)
        } else {
            large
        };
        let number = surface.label(value, px, width, ui.panel_title_ink);
        surface.centered(label, w * 0.5, h * 0.34);
        surface.centered(number, w * 0.5, h * 0.58);
    }
    Some(surface.image)
}

/// Share the same gaps and label centres between the texture and hit map.
fn action_cell([left, top, width, height]: Rect, count: usize, i: usize) -> Rect {
    let step = (width + 6.) / count as f32;
    let x = (step * i as f32).round();
    let end = (step * (i + 1) as f32).round();
    [left + x, top, end - x - 6., height]
}

fn action_strip<const N: usize>(strip: Rect) -> [Rect; N] {
    std::array::from_fn(|i| action_cell(strip, N, i))
}

// When a JSON copy also offers Unique lines, keep F3 beside F4/F5.
// Both painting and hit testing skip unavailable actions in the same order.
fn json_strip(
    preview: &ClipboardPreview,
    strip: Rect,
) -> impl Iterator<Item = (usize, ClipboardAction, Rect)> {
    let slots = [2, 3, 4].map(|i| preview.action(i).map(|action| (i, action)));
    let count = slots.iter().flatten().count();
    slots
        .into_iter()
        .flatten()
        .enumerate()
        .map(move |(i, (slot, action))| (slot, action, action_cell(strip, count, i)))
}

// A partial set of F-key labels looks like the other keys are reserved.
// Keep all available hints together or leave them to the panel footer.
fn separator_labels(
    shortcuts: [bool; ClipboardSeparator::ALL.len()],
    fits: impl Fn(usize, &str) -> bool,
) -> [String; ClipboardSeparator::ALL.len()] {
    let mut labels = std::array::from_fn(|i| {
        let name = ClipboardSeparator::ALL[i].label();
        if shortcuts[i] {
            format!("F{} {name}", i + 1)
        } else {
            name.to_owned()
        }
    });
    if labels.iter().enumerate().any(|(i, text)| !fits(i, text)) {
        for (i, option) in ClipboardSeparator::ALL.into_iter().enumerate() {
            let name = option.label();
            labels[i].clear();
            labels[i].push_str(if option == ClipboardSeparator::Comma && !fits(i, name) {
                ","
            } else {
                name
            });
        }
    }
    labels
}

pub(super) fn rasterize(overlay: &SystemUiOverlay, viewport: Rect, scale: f32) -> [Bitmap; SLOTS] {
    if let Some(board) = overlay.notices() {
        let config = crate::config::CONFIG.load();
        let [a, b, c, d] =
            super::notices::detail(board, config.system_ui_font(), board.metrics.font, scale);
        return [a, b, c, d, Bitmap::default()];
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
    // Reconstruct the logical list height, excluding the fractional guard.
    let rows = overlay
        .list_viewport
        .map_or(overlay.items.len(), |view| view.visible_rows);
    let row_height =
        super::row_pitch(overlay, viewport[3], size, ui).max(font::ui_line_height(desc, size));
    let pane_height = panes
        .min_height
        .max(row_height * rows as f32 + 2. * panel::TEXT_PAD);
    let heading_text = if detail
        .clipboard
        .as_ref()
        .is_some_and(|preview| preview.swatch.is_some())
    {
        "Copy color as"
    } else {
        detail.category
    };
    let category = render(heading_text, small, inner / 2, ui.item_ink);
    let remaining =
        inner.saturating_sub((category.1 as f32 / scale + DOT_SLOT + 12.).ceil() as u32);
    // A suggested color puts its final ratio at the end of the caption.
    // Drop the comparison before losing that ratio on narrow split panes.
    let caption = if let Some(crate::backend::api::CalculatorVisual::Contrast(answer)) =
        &overlay.calculator_visual
        && answer.suggested_from.is_some()
        && font::measure_ui_text_width(&detail.caption, desc, small) > remaining
    {
        render(&answer.result(), small, remaining, ui.hint_ink)
    } else {
        render(&detail.caption, small, remaining, ui.hint_ink)
    };
    if let Some(preview) = &detail.clipboard {
        // Each label has its own slot. A hover only repaints the underlying
        // choice control, leaving the transparent text textures intact.
        let mut slots: [Bitmap; SLOTS] = Default::default();
        let width = inner as f32;
        let height = (category.2.max(caption.2) as f32 / scale).ceil() + 2.;
        let Some(mut header) = super::surface::Surface::new(width, height, desc, scale) else {
            return slots;
        };
        header.put(category, DOT_SLOT, height * 0.5);
        let right = width - caption.1 as f32 / scale;
        header.put(caption, right, height * 0.5);
        slots[0] = header.image;
        let row_h = (small * 2.15).round().max(height + 6.);
        let json = preview.json.contains(&true);
        let rows = if json {
            &preview.actions[..2]
        } else {
            &preview.actions[..]
        };
        for (i, slot) in rows.iter().enumerate() {
            let Some((action, text)) = slot else { continue };
            let Some(mut row) = super::surface::Surface::new(width, row_h, desc, scale) else {
                return Default::default();
            };
            if let Some(order) = preview.order {
                // Reuse the final action row. The preview keeps its full
                // height and Copy stays at the same edge after each move.
                for (j, [x, _, w, _]) in action_strip::<3>([0., 0., width, row_h])
                    .into_iter()
                    .enumerate()
                {
                    let (label, ink) = if let Some(&direction) = MoveDirection::ALL.get(j) {
                        if order.action(direction).is_some() {
                            let arrow = if direction == MoveDirection::Up {
                                "↑"
                            } else {
                                "↓"
                            };
                            let long = format!("{arrow} Move #{}", order.index + 1);
                            let label = if font::measure_ui_text_width(&long, desc, small) as f32
                                <= w - 9.
                            {
                                long
                            } else {
                                format!("{arrow} #{}", order.index + 1)
                            };
                            (label, ui.item_ink)
                        } else {
                            (
                                if j == 0 { "First" } else { "Last" }.to_string(),
                                ui.hint_ink,
                            )
                        }
                    } else {
                        (format!("Copy {}", order.count), ui.panel_title_ink)
                    };
                    let text = row.label(&label, small, w - 8., ink);
                    row.centered(text, x + w * 0.5, row_h * 0.5);
                }
                slots[i + 1] = row.image;
                continue;
            }
            let mut left = 10.;
            if preview.separator().is_none() && preview.shortcuts[i] {
                let glyph = row.label(&format!("F{}", i + 1), small, width * 0.2, ui.item_ink);
                let w = (glyph.1 as f32 / scale).ceil() + 10.;
                let h = (small + 8.).min(row_h - 4.);
                row.rounded_label(
                    [left, (row_h - h) * 0.5, w, h],
                    super::picker::keycap_radius(h),
                    ui.hint_ink,
                    super::picker::KEYCAP_ALPHA,
                );
                row.over(glyph, left + 5., row_h * 0.5);
                left += w + 8.;
            }
            let label = row.label(action.name(), small, width * 0.4, ui.item_ink);
            let budget = width - left - label.1 as f32 / scale - 20.;
            let value = row.label(text, small, budget, ui.panel_title_ink);
            let right = width - 10. - value.1 as f32 / scale;
            row.put(label, left, row_h * 0.5);
            row.put(value, right, row_h * 0.5);
            slots[i + 1] = row.image;
        }
        if json {
            let Some(mut strip) = super::surface::Surface::new(width, row_h, desc, scale) else {
                return Default::default();
            };
            for (i, action, [x, _, w, _]) in json_strip(preview, [0., 0., width, row_h]) {
                let key = if preview.shortcuts[i] {
                    format!("F{} ", i + 1)
                } else {
                    String::new()
                };
                let mut name = format!("{key}{}", action.name());
                if font::measure_ui_text_width(&name, desc, small) as f32 > w - 8. {
                    let short = match action {
                        ClipboardAction::UniqueLines => "Unique",
                        ClipboardAction::FormatJson => "Format",
                        ClipboardAction::CompactJson => "Compact",
                        _ => action.name(),
                    };
                    name = format!("{key}{short}");
                }
                let text = strip.label(&name, small, w - 8., ui.item_ink);
                strip.centered(text, x + w * 0.5, row_h * 0.5);
            }
            slots[3] = strip.image;
        }
        let multiline = json || matches!(preview.actions[0], Some((ClipboardAction::JoinLines, _)));
        if preview.actions[2].is_none() || multiline {
            let separator = preview.separator();
            let count = rows.iter().flatten().count()
                + usize::from(json)
                + usize::from(separator.is_some());
            let room = (pane_height - height - 40. - count as f32 * (row_h + 6.)).floor();
            let pitch = (size * 1.3).round().max(font::ui_line_height(desc, size));
            if let Some(separator) = separator {
                let Some(mut choices) = super::surface::Surface::new(width, row_h, desc, scale)
                else {
                    return Default::default();
                };
                let cells =
                    action_strip::<{ ClipboardSeparator::ALL.len() }>([0., 0., width, row_h]);
                let padding = 4.;
                let labels = separator_labels(preview.shortcuts, |i, text| {
                    font::measure_ui_text_width(text, desc, small) as f32
                        <= cells[i][2] - padding - 1.
                });
                for ([x, _, w, _], label) in cells.into_iter().zip(labels) {
                    let text = choices.label(&label, small, w - padding, ui.item_ink);
                    choices.centered(text, x + w * 0.5, row_h * 0.5);
                }
                slots[2] = choices.image;
                if separator != ClipboardSeparator::Lines {
                    // Only the bounded, sanitised excerpts reach the renderer.
                    let limit = ((room - 4.) / pitch).floor().clamp(0., 10.) as usize;
                    let text = excerpt(&detail.body, desc, size, inner, limit);
                    slots[3] =
                        font::render_ui_rows(&text, desc, size, scale, ui.panel_title_ink, pitch);
                    return slots;
                }
                let stride = (size * 1.95).ceil().max(pitch + 6.);
                let lines = detail.body.lines().count();
                let count = lines.min((room / stride) as usize);
                if count > 0
                    && let Some(mut list) =
                        super::surface::Surface::new(width, count as f32 * stride, desc, scale)
                {
                    let badge = (stride - 8.).min(small + 12.);
                    for (i, line) in detail.body.lines().take(count).enumerate() {
                        let y = stride * (i as f32 + 0.5);
                        // When only one row fits, keep the first excerpt.
                        // The header already reports the full selection count.
                        let more = count > 1 && i + 1 == count && count < lines;
                        let number = if more {
                            "…".into()
                        } else {
                            (i + 1).to_string()
                        };
                        let marker = list.label(&number, small, badge - 2., ui.item_ink);
                        let x = 1. + (badge - marker.1 as f32 / scale) * 0.5;
                        list.rounded_label(
                            [1., y - badge * 0.5, badge, badge],
                            badge * 0.5,
                            ui.hint_ink,
                            if !more && preview.order.is_some_and(|order| order.index == i) {
                                super::picker::KEYCAP_ALPHA.map(|value| value * 2)
                            } else {
                                super::picker::KEYCAP_ALPHA
                            },
                        );
                        list.over(marker, x, y);
                        let text = if more { "More selected items" } else { line };
                        let label =
                            list.label(text, size * 0.92, width - badge - 16., ui.panel_title_ink);
                        list.put(label, badge + 12., y);
                    }
                    slots[3] = list.image;
                }
                return slots;
            }
            if multiline {
                // The header identifies the original. Spending a second
                // line on a title can hide the entire snippet on short lists.
                let limit = ((room - 4.) / pitch).floor().clamp(0., 10.) as usize;
                let text = excerpt(&detail.body, desc, size, inner, limit);
                let slot = if json || preview.actions[2].is_some() {
                    EXTRA_EXCERPT
                } else {
                    3
                };
                slots[slot] = font::render_ui_rows(&text, desc, size, scale, ui.item_ink, pitch);
                return slots;
            }
            let title = render(&detail.title, heading, inner, ui.panel_title_ink);
            let title_h = title.2 as f32 / scale;
            let limit = ((room - title_h - TEXT_GAP - 4.) / pitch)
                .floor()
                .clamp(0., 10.) as usize;
            let text = link_excerpt(&detail.body, desc, size, inner, limit);
            let body = font::render_ui_rows(&text, desc, size, scale, ui.hint_ink, pitch);
            let body_h = body.2 as f32 / scale;
            let original_h = (title_h + TEXT_GAP + body_h).ceil();
            let mut content_h = original_h;
            let result = preview.cleaned_link.as_deref().and_then(|clean| {
                let label = render("After cleaning", small, inner, ui.hint_ink);
                let label_h = label.2 as f32 / scale;
                let offset = original_h + HEADER_GAP + label_h + TEXT_GAP;
                let lines = ((room - offset - 4.) / pitch).floor().clamp(0., 4.) as usize;
                if lines == 0 {
                    return None;
                }
                let text = link_excerpt(clean, desc, size, inner, lines);
                let value =
                    font::render_ui_rows(&text, desc, size, scale, ui.panel_title_ink, pitch);
                let value_h = value.2 as f32 / scale;
                if value_h <= 0. || offset + value_h > room - 2. {
                    return None;
                }
                content_h = (offset + value_h).ceil();
                Some((
                    label,
                    original_h + HEADER_GAP + label_h * 0.5,
                    value,
                    offset + value_h * 0.5,
                ))
            });
            if let Some(mut content) = super::surface::Surface::new(width, content_h, desc, scale) {
                content.put(title, 0., title_h * 0.5);
                content.put(body, 0., title_h + TEXT_GAP + body_h * 0.5);
                if let Some((label, label_y, value, value_y)) = result {
                    content.put(label, 0., label_y);
                    content.put(value, 0., value_y);
                }
                slots[3] = content.image;
            }
        }
        return slots;
    }
    if overlay.picker == Some(SystemUiPicker::Calculator) {
        if let Some(crate::backend::api::CalculatorVisual::Contrast(answer)) =
            &overlay.calculator_visual
            && let Some(body) =
                super::contrast::checks(*answer, inner as f32, desc, size, scale, ui)
        {
            return [
                category,
                caption,
                Bitmap::default(),
                body,
                Bitmap::default(),
            ];
        }
        // Keep one operation per line, including when numbers are long.
        let px = if detail
            .body
            .lines()
            .any(|line| line.strip_prefix('-').unwrap_or(line).starts_with("0b"))
        {
            binary_size(detail.body.lines(), desc, size, inner as f32)
        } else {
            size
        };
        let body = font::fit_ui_text_lines(&detail.body, desc, px, inner);
        let pitch = (size * 1.8).round().max(font::ui_line_height(desc, size));
        let body = font::render_ui_rows(&body, desc, px, scale, ui.item_ink, pitch);
        return [
            category,
            caption,
            Bitmap::default(),
            body,
            Bitmap::default(),
        ];
    }
    let title = render(&detail.title, heading, inner, ui.panel_title_ink);

    let fixed = (category.2.max(caption.2) + title.2) as f32 / scale
        + 2. * PAD
        + HEADER_GAP
        + TEXT_GAP
        + 2. * panel::TEXT_PAD
        + 2.;
    let pitch = (size * 1.32).round().max(font::ui_line_height(desc, size));
    let limit = ((pane_height - fixed) / pitch).floor().clamp(0., 16.) as usize;
    let body = excerpt(&detail.body, desc, size, inner, limit);
    let body = font::render_ui_rows(&body, desc, size, scale, ui.item_ink, pitch);
    [category, caption, title, body, Bitmap::default()]
}

#[derive(Default)]
pub(crate) struct Detail {
    pub(crate) positions: [Option<(f32, f32)>; SLOTS],
    pub(crate) controls: [Option<Control>; 4 + panel::CLIPBOARD_TARGETS],
    pub(crate) clipboard_buttons: Option<panel::ClipboardButtons>,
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
        [category, caption, title, body, extra]: [Size; SLOTS],
        has_image: bool,
        has_window: bool,
        buttons: SystemUiButtonState,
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
        if let Some(preview) = &detail.clipboard {
            // The button map comes from the submitted textures and carries
            // the selected ID. Never expose a hit for a clipped/missing row.
            let json = preview.json.contains(&true);
            let sizes = [caption, title, body];
            let mut count = 0;
            let mut row_h = 0.0_f32;
            let separator = preview.separator();
            for (i, slot) in preview.actions.iter().enumerate() {
                if slot.is_none() && !(i == 1 && separator.is_some()) && !(i == 2 && json) {
                    continue;
                }
                let (w, h) = sizes[i];
                if w <= 0. || w > width || h <= 0. {
                    return out;
                }
                row_h = row_h.max(h.ceil());
                count += 1;
            }
            let stride = row_h + 6.;
            let first = (y + h - 12. + 6. - count as f32 * stride).floor();
            let top = (y + 12.).round();
            if count == 0
                || category.0 <= 0.
                || category.0 > width
                || category.1 <= 0.
                || first < top + category.1 + 6.
            {
                return out;
            }
            out.positions[0] = Some((left, top));
            out.controls[1] = Some(Control {
                rect: [left + 2., (top + category.1 * 0.5 - 4.).round(), 8., 8.],
                radius: 4.,
                fill: UiPalette::faded(style.accent, style.opacity),
                stroke: None,
            });
            let content_y = top + category.1 + 8.;
            let room = first - content_y - 8.;
            if let Some(rgba) = preview.swatch
                && room > 4.
            {
                out.controls[3] = Some(Control {
                    rect: [left, content_y, width, room],
                    radius: panel::SELECTION_RADIUS,
                    fill: UiPalette::faded(rgba, style.opacity),
                    stroke: Some(ink(0.28)),
                });
            } else {
                let (slot, excerpt) = if json || preview.actions[2].is_some() {
                    (EXTRA_EXCERPT, extra)
                } else {
                    (3, body)
                };
                if excerpt.1 > 0. && excerpt.1 <= room && excerpt.0 <= width {
                    out.positions[slot] =
                        Some((left, (content_y + (room - excerpt.1) * 0.5).round()));
                }
            }
            let mut next = first;
            let mut targets = [None; panel::CLIPBOARD_TARGETS];
            let mut add = |i: usize, rect, action, selected| {
                let key = SystemUiButton::CopyClipboard(preview.id, action);
                out.controls[4 + i] =
                    Some(style.choice_button(rect, selected, buttons.interaction(key)));
                targets[i] = Some((rect, action));
            };
            if let Some(current) = separator {
                let strip = [left, first, title.0.floor(), row_h];
                out.positions[2] = Some((left, first));
                for (i, rect) in action_strip::<{ ClipboardSeparator::ALL.len() }>(strip)
                    .into_iter()
                    .enumerate()
                {
                    let option = ClipboardSeparator::ALL[i];
                    add(
                        i + 1,
                        rect,
                        ClipboardAction::SetSeparator(option),
                        current == option,
                    );
                }
                next += stride;
            }
            for (i, slot) in preview.actions.iter().enumerate() {
                if i == 2 && json {
                    out.positions[3] = Some((left, next));
                    for (slot, action, rect) in
                        json_strip(preview, [left, next, body.0.floor(), row_h])
                    {
                        add(slot, rect, action, false);
                    }
                    break;
                }
                let Some((action, _)) = slot else { continue };
                let rect = [left, next, width, row_h];
                next += stride;
                if let Some(order) = preview.order {
                    let strip = action_strip::<3>([left, rect[1], caption.0.floor(), row_h]);
                    for (j, direction) in MoveDirection::ALL.into_iter().enumerate() {
                        if let Some(movement) = order.action(direction) {
                            add(
                                1 + ClipboardSeparator::ALL.len() + j,
                                strip[j],
                                movement,
                                false,
                            );
                        }
                    }
                    add(i, strip[2], *action, true);
                } else {
                    add(i, rect, *action, separator.is_some());
                }
                out.positions[1 + i] = Some((left, rect[1]));
            }
            out.clipboard_buttons = Some(panel::ClipboardButtons {
                id: preview.id,
                targets,
            });
            return out;
        }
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
        let media = (has_window || has_image) && media_h >= 24.;
        if is_launcher || overlay.picker == Some(SystemUiPicker::Calculator) {
            cursor += (room - if media { media_h + MEDIA_GAP } else { 0. }).max(0.) * 0.5;
        }
        if media {
            let rect = [left, cursor.round(), width, media_h.floor()];
            if has_window {
                out.window = Some(rect);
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
pub(crate) fn selected_image<T: Clone>(
    overlay: &SystemUiOverlay,
    layout: &panel::PanelContents,
    icons: Option<&[Option<String>]>,
    cache: &row_icons::RowIconCache<T>,
) -> Option<T> {
    layout.detail_frame?;
    let key = icons?.get(overlay.selected?)?.as_deref()?;
    cache.get(key).cloned()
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
                clipboard: Some(Box::new(crate::backend::api::ClipboardPreview::color(
                    42,
                    [0.07, 0.20, 0.34, 1.],
                    [
                        "#123456".into(),
                        "rgb(18, 52, 86)".into(),
                        "hsl(210, 65%, 20%)".into(),
                    ],
                ))),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn long_binary_rows_show_every_digit_and_keep_the_sign_with_the_prefix() {
        for bits in 33..=64 {
            let literal = format!("-0b{}", "1".repeat(bits));
            let [hi, lo] = binary_rows(&literal, "Sans 12", 16., 420).unwrap();
            assert!(hi.starts_with("-0b") && hi.len() <= 35);
            assert!(lo.len() <= 32 && lo.len().is_multiple_of(4));
            assert_eq!(format!("{hi}{lo}"), literal);
        }
        assert!(binary_rows("0b1010", "Sans 12", 16., 420).is_none());
        assert!(
            binary_rows(
                "0b111111111111111111111111111111111111x",
                "Sans 12",
                16.,
                420
            )
            .is_none()
        );
    }

    #[test]
    fn binary_result_fits_the_actual_width_on_either_side_of_the_pane_breakpoint() {
        let desc = "DejaVu Sans 18";
        if !font::ui_glyphs_available_for_test(desc, "0b-1") {
            return;
        }
        for bits in [32, 33, 64] {
            let value = format!("-0b{}", "1".repeat(bits));
            let width = 296;
            let rows = binary_rows(&value, desc, 28., width).unwrap();
            let px = binary_size(rows, desc, 66., width as f32);
            for row in rows {
                assert_eq!(font::fit_ui_text(row, desc, px, width), row);
            }
            for scale in [1., 1.25, 1.5, 2.] {
                let (_, w, _) = compact_binary(&value, desc, 28., scale, width, 48.).unwrap();
                assert!(w as f32 <= (width as f32 * scale).ceil());
            }
        }
    }

    #[test]
    fn compact_binary_fits_one_padded_row_at_fractional_scale() {
        let literal = format!("-0b{}", "10".repeat(32));
        for scale in [1., 1.25, 1.5, 2.] {
            for pitch in [30., 33.] {
                let render = |width| compact_binary(&literal, "Sans 12", 16., scale, width, pitch);
                assert!(render(48).is_none());
                let (pixels, w, h) = render(420).expect("both halves fit");
                assert!(h as f32 <= ((pitch + 2. * panel::TEXT_PAD) * scale).ceil());
                let (hi, lo) = pixels.split_at((4 * w * (h / 2)) as usize);
                for half in [hi, lo] {
                    assert!(half.chunks_exact(4).any(|px| px[3] > 0));
                }
            }
        }
    }

    #[test]
    fn clipboard_format_keys_fit_together_or_defer_to_the_footer() {
        let available = [true, true, true, true, true, false];
        assert_eq!(
            separator_labels(available, |_, _| true),
            [
                "F1 Lines", "F2 Space", "F3 Comma", "F4 Tab", "F5 CSV", "JSON"
            ]
        );
        assert_eq!(
            separator_labels([true; 6], |_, text| text != "F6 JSON"),
            ["Lines", "Space", "Comma", "Tab", "CSV", "JSON"]
        );
        assert_eq!(
            separator_labels(available, |_, text| !text.contains("Comma")),
            ["Lines", "Space", ",", "Tab", "CSV", "JSON"]
        );
    }

    #[test]
    fn clipboard_move_buttons_follow_preview_and_omit_boundary_hits_at_every_scale() {
        use crate::backend::api::ClipboardOrder;
        let mut overlay = fixture();
        let viewport = [0., 0., 1024., 700.];
        let panes = panel::PickerPanes::new(&overlay, viewport);
        let sizes = panel::SectionSizes {
            title: (150., 30.),
            query: (230., 20.),
            items: (200., 120.),
            hint: (200., 20.),
            row_icons: 0.,
        };
        let visible = panel::visible_section_sizes(sizes, 3, overlay.list_viewport);
        let (w, h) = panes.target_size(&visible, viewport[2], 0.);
        let card = [-1030., 30., w, h];
        let layout = panes.layout(card, &sizes, &overlay, overlay.selected);
        let style = ControlStyle {
            ui: ui_theme::palette(),
            accent: [1.; 4],
            opacity: 1.,
        };
        for scale in [1., 1.25, 1.5, 2.] {
            for index in 0..3 {
                let order = ClipboardOrder {
                    id: 123,
                    index,
                    count: 3,
                };
                let detail = overlay.picker_detail.as_mut().unwrap();
                detail.body = "North\nWest\nSouth".into();
                let preview = detail.clipboard.as_mut().unwrap();
                preview.swatch = None;
                preview.order = Some(order);
                let copy = ClipboardAction::CopyMarked(ClipboardSeparator::Lines);
                preview.actions = [Some((copy, "New lines".into())), None, None];
                let sizes = rasterize(&overlay, viewport, scale)
                    .map(|(_, w, h)| (w as f32 / scale, h as f32 / scale));
                let view = Detail::layout(
                    &layout,
                    &overlay,
                    &style,
                    sizes,
                    false,
                    false,
                    Default::default(),
                );
                let hit = panel::HitGeometry::new(card, &layout, 3)
                    .with_clipboard_buttons(view.clipboard_buttons);
                let (x, y) = view.positions[1].unwrap();
                let rects = action_strip::<3>([x, y, sizes[1].0.floor(), sizes[1].1]);
                let expected = [
                    order.action(MoveDirection::Up),
                    order.action(MoveDirection::Down),
                    Some(copy),
                ];
                for ([x, y, w, h], action) in rects.into_iter().zip(expected) {
                    assert_eq!(
                        hit.hit_test((x + w * 0.5) as f64, (y + h * 0.5) as f64),
                        action.map_or(panel::Hit::Panel, |action| panel::Hit::CopyClipboard(
                            42, action
                        ))
                    );
                }
            }
        }
    }

    #[test]
    fn split_preserves_scrolling_hit_targets_and_clearance_at_every_scale() {
        let overlay = fixture();
        let viewport = [0., 0., 1024., 700.];
        let panes = panel::PickerPanes::new(&overlay, viewport);
        for scale in [1., 1.25, 1.5, 2.] {
            let textures: Vec<_> = panel_text::updates(
                &overlay,
                viewport,
                scale,
                None,
                |_| false,
                (true, true),
                &mut Default::default(),
            )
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
                Default::default(),
            );
            assert!(
                detail.positions[..EXTRA_EXCERPT]
                    .iter()
                    .all(Option::is_some)
            );
            assert!(detail.positions[EXTRA_EXCERPT].is_none());
            let swatch = detail.controls[3].as_ref().unwrap().rect;
            assert!(swatch[1] + swatch[3] < detail.positions[1].unwrap().1);
            let hit = hit.with_clipboard_buttons(detail.clipboard_buttons);
            for (i, format) in ColorFormat::ALL.into_iter().enumerate() {
                let [x, y, w, h] = detail.controls[4 + i].as_ref().unwrap().rect;
                assert_eq!(
                    hit.hit_test((x + w * 0.5) as f64, (y + h * 0.5) as f64),
                    panel::Hit::CopyClipboard(
                        42,
                        crate::backend::api::ClipboardAction::Color(format)
                    )
                );
                assert_eq!(
                    hit.hit_test((x + w * 0.5) as f64, (y - 2.) as f64),
                    panel::Hit::Panel
                );
                assert!(y + h <= frame[1] + frame[3]);
            }
            for separator in ClipboardSeparator::ALL {
                let mut marks = overlay.clone();
                let detail = marks.picker_detail.as_mut().unwrap();
                detail.body = ["North", "South"].join(separator.text());
                let preview = detail.clipboard.as_mut().unwrap();
                preview.swatch = None;
                preview.actions = [
                    Some((ClipboardAction::CopyMarked(separator), "2 items".into())),
                    None,
                    None,
                ];
                preview.shortcuts = [true, false, true, false, true, true];
                let mut sizes = rasterize(&marks, viewport, scale)
                    .map(|(_, w, h)| (w as f32 / scale, h as f32 / scale));
                let view = Detail::layout(
                    &layout,
                    &marks,
                    &style,
                    sizes,
                    false,
                    false,
                    Default::default(),
                );
                let hit = panel::HitGeometry::new(card, &layout, 3)
                    .with_clipboard_buttons(view.clipboard_buttons);
                assert!(view.positions[..EXTRA_EXCERPT].iter().all(Option::is_some));
                assert!(view.positions[EXTRA_EXCERPT].is_none());
                let button = view.controls[4].as_ref().unwrap().rect;
                for (i, option) in ClipboardSeparator::ALL.into_iter().enumerate() {
                    let [x, y, w, h] = view.controls[i + 5].as_ref().unwrap().rect;
                    assert!(y + h < button[1]);
                    assert_eq!(
                        hit.hit_test((x + w * 0.5) as f64, (y + h * 0.5) as f64),
                        panel::Hit::CopyClipboard(42, ClipboardAction::SetSeparator(option))
                    );
                    assert_eq!(
                        hit.hit_test((x + w + 2.) as f64, (y + h * 0.5) as f64),
                        panel::Hit::Panel
                    );
                }
                assert_eq!(
                    hit.hit_test(
                        (button[0] + button[2] * 0.5) as f64,
                        (button[1] + button[3] * 0.5) as f64
                    ),
                    panel::Hit::CopyClipboard(42, ClipboardAction::CopyMarked(separator))
                );
                sizes[2] = (0., 0.);
                let missing = Detail::layout(
                    &layout,
                    &marks,
                    &style,
                    sizes,
                    false,
                    false,
                    Default::default(),
                );
                assert!(missing.clipboard_buttons.is_none());
            }
            // A link uses slot three for text. Suppressing clean must not
            // hide the host action, move its shortcut or leave ghost hits.
            for clean in [false, true] {
                use crate::backend::api::{ClipboardAction, ClipboardPreview};
                let mut link = overlay.clone();
                link.picker_detail = Some(PickerDetail {
                    category: "HTTPS link",
                    title: "example.org".into(),
                    body: "https://example.org/?utm_source=mail".into(),
                    caption: "36 B".into(),
                    clipboard: Some(Box::new(ClipboardPreview {
                        id: 7,
                        swatch: None,
                        order: None,
                        cleaned_link: clean.then(|| "https://example.org/".into()),
                        json: [false; 2],
                        actions: [
                            clean.then(|| (ClipboardAction::CleanLink, "Remove 1 tracker".into())),
                            Some((ClipboardAction::Host, "example.org".into())),
                            None,
                        ],
                        shortcuts: ClipboardPreview::SINGLE_SHORTCUTS,
                    })),
                });
                let sizes = rasterize(&link, viewport, scale)
                    .map(|(_, w, h)| (w as f32 / scale, h as f32 / scale));
                let view = Detail::layout(
                    &layout,
                    &link,
                    &style,
                    sizes,
                    false,
                    false,
                    Default::default(),
                );
                assert!(view.positions[3].is_some());
                assert!(view.controls[3].is_none());
                assert_eq!(view.controls[4].is_some(), clean);
                assert!(view.controls[6].is_none());
                let hit = panel::HitGeometry::new(card, &layout, 3)
                    .with_clipboard_buttons(view.clipboard_buttons);
                let [x, y, w, h] = view.controls[5].as_ref().unwrap().rect;
                assert_eq!(
                    hit.hit_test((x + w * 0.5) as f64, (y + h * 0.5) as f64),
                    panel::Hit::CopyClipboard(7, ClipboardAction::Host)
                );
                assert_eq!(
                    hit.hit_test((x + w * 0.5) as f64, (y - 6. - h * 0.5) as f64),
                    if clean {
                        panel::Hit::CopyClipboard(7, ClipboardAction::CleanLink)
                    } else {
                        panel::Hit::Panel
                    }
                );
            }
            // A short list still needs room to preview the source, even
            // when all actions are present. Missing actions stay inert.
            for (indented, repeated, json) in [
                (false, false, [false; 2]),
                (true, false, [false; 2]),
                (false, true, [false; 2]),
                (true, true, [false; 2]),
                (true, true, [true; 2]),
                (false, false, [true; 2]),
                (false, true, [false, true]),
                (false, false, [true, false]),
            ] {
                use crate::backend::api::{
                    ClipboardAction::{CompactJson, Dedent, FormatJson, JoinLines, UniqueLines},
                    ClipboardPreview,
                };
                let mut text = overlay.clone();
                text.picker_detail = Some(PickerDetail {
                    category: "Original text",
                    title: String::new(),
                    body: "  First\n    Second\n  Third".into(),
                    caption: "25B".into(),
                    clipboard: Some(Box::new(ClipboardPreview {
                        id: 9,
                        swatch: None,
                        order: None,
                        cleaned_link: None,
                        json,
                        actions: [
                            Some((JoinLines, "3 lines → 1".into())),
                            indented.then(|| (Dedent, "2 spaces".into())),
                            repeated.then(|| (UniqueLines, "3 → 2".into())),
                        ],
                        shortcuts: [true; 6],
                    })),
                });
                let sizes = rasterize(&text, viewport, scale)
                    .map(|(_, w, h)| (w as f32 / scale, h as f32 / scale));
                let view = Detail::layout(
                    &layout,
                    &text,
                    &style,
                    sizes,
                    false,
                    false,
                    Default::default(),
                );
                let last_row = repeated || json.contains(&true);
                let slot = if last_row { EXTRA_EXCERPT } else { 3 };
                assert!(view.positions[slot].is_some());
                let desc = crate::config::CONFIG.load();
                let size = font::ui_font_pixel_size(desc.system_ui_font());
                let lines = if last_row && indented { 2. } else { 3. };
                assert!(
                    sizes[slot].1 >= lines * size,
                    "missing snippet at scale {scale}"
                );
                let hit = panel::HitGeometry::new(card, &layout, 3)
                    .with_clipboard_buttons(view.clipboard_buttons);
                for (index, action) in [
                    (4, Some(JoinLines)),
                    (5, indented.then_some(Dedent)),
                    (6, repeated.then_some(UniqueLines)),
                    (7, json[0].then_some(FormatJson)),
                    (8, json[1].then_some(CompactJson)),
                ] {
                    assert_eq!(view.controls[index].is_some(), action.is_some());
                    if let Some(action) = action {
                        let [x, y, w, h] = view.controls[index].as_ref().unwrap().rect;
                        assert_eq!(
                            hit.hit_test((x + w * 0.5) as f64, (y + h * 0.5) as f64),
                            panel::Hit::CopyClipboard(9, action)
                        );
                    }
                }
            }
            let blank = Detail::layout(
                &layout,
                &overlay,
                &style,
                [(0., 0.); SLOTS],
                false,
                false,
                Default::default(),
            );
            assert!(blank.clipboard_buttons.is_none());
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
                (false, true),
                &mut Default::default(),
            )
            .map(|(i, b)| (i, b.1))
            .collect::<Vec<_>>()
        };
        let slots = partial(&overlay, viewport);
        assert_eq!(slots.len(), SLOTS);
        assert!(
            slots[..EXTRA_EXCERPT]
                .iter()
                .all(|(i, w)| *i >= panel_text::DETAIL_START && *w > 0)
        );
        assert_eq!(slots[EXTRA_EXCERPT].1, 0);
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
            let textures = panel_text::updates(
                &overlay,
                viewport,
                scale,
                None,
                |_| false,
                (true, true),
                &mut Default::default(),
            )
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
            let detail = Detail::layout(
                &layout,
                &overlay,
                &style,
                sizes,
                false,
                false,
                Default::default(),
            );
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
