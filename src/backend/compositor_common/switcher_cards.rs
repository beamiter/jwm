//! One layout for the keyboard switcher's card strip and its pointer targets.
//! Policy supplies a bounded visible slice in MRU order. Selection changes
//! its materials, so the visible card rectangles remain stable while cycling.
use super::{
    layout_strip::Rect,
    system_ui_panel::{Control, ControlStyle},
    ui_theme::{self, UiPalette},
};
use crate::backend::{api::SystemUiOverlay, compositor_font};

pub(crate) const MAX_CARDS: usize = 5;

pub(crate) fn status_rect(card: &Card, font: f32) -> Rect {
    let [x, y, w, h] = card.status;
    [x, y, w.min(font * 6.0), h]
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Card {
    /// Index in the visible slice, also used by numbered shortcuts.
    pub(crate) index: usize,
    pub(crate) rect: Rect,
    pub(crate) preview: Rect,
    pub(crate) title: Rect,
    pub(crate) subtitle: Rect,
    pub(crate) icon: Rect,
    pub(crate) keycap: Rect,
    pub(crate) ordinal: Rect,
    pub(crate) status: Rect,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Assist {
    pub(crate) ratios: [Rect; 3],
    pub(crate) selected: u8,
    pub(crate) anchor_on_right: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Geometry {
    pub(crate) panel: Rect,
    pub(crate) cards: Vec<Card>,
    pub(crate) title: [f32; 2],
    pub(crate) hint: [f32; 2],
    pub(crate) header: Rect,
    pub(crate) footer: Rect,
    pub(crate) counter: Rect,
    pub(crate) assist: Option<Assist>,
    pub(crate) app_filter: Option<Rect>,
    pub(crate) group_filter: Option<Rect>,
}

#[derive(Clone, Copy)]
struct Metrics {
    pad: f32,
    gap: f32,
    inset: f32,
    minimum: f32,
    maximum: f32,
    font: f32,
}

impl Metrics {
    fn current() -> Self {
        let config = crate::config::CONFIG.load();
        let ui = ui_theme::palette();
        Self::new(
            config.ui_density(),
            compositor_font::ui_font_pixel_size(config.system_ui_font()),
            ui.effective_pad(),
            ui.effective_gap(),
        )
    }

    fn new(density: f32, font: f32, pad: f32, gap: f32) -> Self {
        let density = if density.is_finite() {
            density.clamp(0.8, 1.25)
        } else {
            1.
        };
        let font = if font.is_finite() {
            font.clamp(14., 32.)
        } else {
            18.
        };
        // Wider fonts need more space before adding another preview column.
        let text_scale = (font / 18.).clamp(1., 1.35);
        Self {
            pad: pad.clamp(8., 32.),
            gap: gap.clamp(8., 20.),
            inset: 10. * density,
            minimum: 200. * density * text_scale,
            maximum: 320. * density * text_scale,
            font,
        }
    }

    fn capacity(self, width: f32) -> usize {
        if !width.is_finite() || width <= 0. {
            return 1;
        }
        let usable = width * 0.94 - 2. * self.pad;
        (((usable + self.gap) / (self.minimum + self.gap)).floor() as usize).clamp(1, MAX_CARDS)
    }
}

/// The WM uses the same width budget when slicing rows and assigning digits.
pub(crate) fn capacity(viewport_width: f32) -> usize {
    Metrics::current().capacity(viewport_width)
}

/// Reject an oversized slice instead of hiding rows whose shortcuts policy
/// still advertises. A caller can retain its ordinary list presentation.
pub(crate) fn geometry(viewport: Rect, count: usize) -> Option<Geometry> {
    layout(viewport, count, Metrics::current())
}

/// The card page uses the remaining space when that space can show the
/// configured font. A narrow third falls back to the full output.
pub(crate) fn assist_capacity(viewport_width: f32, companion_width: f32) -> usize {
    capacity(if companion_width >= 340. {
        companion_width
    } else {
        viewport_width
    })
}

pub(crate) fn assist_geometry(
    viewport: Rect,
    count: usize,
    assist: &crate::backend::api::SnapAssist,
    physical: Rect,
) -> Option<Geometry> {
    assist.work_area.normalized()?;
    let companion = assist.companion.normalized()?;
    assist.anchor.normalized()?;
    let scale = if physical[2] > 0. && viewport[2] > 0. {
        physical[2] / viewport[2]
    } else {
        1.
    };
    let companion = [
        viewport[0] + (companion.x - physical[0]) / scale,
        viewport[1] + (companion.y - physical[1]) / scale,
        companion.width / scale,
        companion.height / scale,
    ];
    let area = if companion[2] >= 340. && companion[3] >= 300. {
        super::system_ui_panel::clip_rect(companion, viewport)?
    } else {
        viewport
    };
    let metrics = Metrics::current();
    let reserve = (metrics.font * 2.5 + 24.).min(area[3] * 0.25).floor();
    let mut geo = layout(
        [area[0], area[1] + reserve, area[2], area[3] - reserve],
        count,
        metrics,
    )?;
    geo.panel[1] -= reserve;
    geo.panel[3] += reserve;
    geo.header[1] -= reserve;
    geo.counter[1] -= reserve;
    geo.title[1] -= reserve;
    let gap = metrics.gap.min(12.);
    let x = geo.header[0];
    let width = geo.panel[2] - 2. * (x - geo.panel[0]);
    let y = geo.header[1] + geo.header[3] + 6.;
    let h = (reserve - gap).max(1.);
    let w = (width - 2. * gap) / 3.;
    geo.assist = Some(Assist {
        ratios: std::array::from_fn(|i| [x + i as f32 * (w + gap), y, w, h]),
        selected: assist.ratio.min(2),
        anchor_on_right: assist.anchor.x + assist.anchor.width * 0.5
            > assist.companion.x + assist.companion.width * 0.5,
    });
    Some(geo)
}

fn layout(viewport: Rect, count: usize, m: Metrics) -> Option<Geometry> {
    if count == 0 {
        return None;
    }
    layout_page(viewport, count, m)
}

/// A failed search keeps the centered header and footer of a single
/// result. The message in between has no pointer or preview target.
pub(crate) fn empty_search(viewport: Rect) -> Option<Geometry> {
    layout_page(viewport, 0, Metrics::current())
}

fn layout_page(viewport: Rect, count: usize, m: Metrics) -> Option<Geometry> {
    let [vx, vy, width, height] = viewport;
    if count > m.capacity(width)
        || !viewport.iter().all(|v| v.is_finite())
        || width < 180.
        || height < 160.
        || !(vx + width).is_finite()
        || !(vy + height).is_finite()
    {
        return None;
    }
    let pad = m.pad.min(width * 0.04).min(height * 0.06).max(0.);
    let gap = m.gap.min(width * 0.025);
    let columns = count.max(1);
    let inset = m
        .inset
        .min(width / columns as f32 * 0.08)
        .min(height * 0.03);
    let max_panel = (width * 0.94).min(1_760.);
    let usable = (max_panel - 2. * pad - gap * (columns - 1) as f32).max(1.);
    let card_width = (usable / columns as f32).min(m.maximum).max(1.);
    let preview_width = (card_width - 2. * inset).max(0.);
    let line = (m.font * 1.25).ceil();
    let secondary = (m.font * 1.1).ceil() + 4.;
    let header_height = (line * 1.2).min(height * 0.13);
    let footer_height = secondary.min(height * 0.10);
    let text_gap = (m.font * 0.22).max(3.).min(height * 0.018);
    let title_height = line.min(height * 0.10);
    let subtitle_height = secondary.min(height * 0.08);
    let bands = 2. * pad + header_height + footer_height + 2. * gap;
    let preview_height = (preview_width * 0.625).min(
        (height * 0.86 - bands - title_height - subtitle_height - 3. * inset - text_gap).max(0.),
    );
    let card_height = if count == 0 {
        (line * 2.).min(height * 0.25)
    } else {
        preview_height + title_height + subtitle_height + 3. * inset + text_gap
    };
    // The text sheet allocates whole pixels. Match its bounds so the GPU
    // won't resample every glyph to fit a fractional panel at native scale.
    let panel_width = (columns as f32 * card_width + gap * (columns - 1) as f32 + 2. * pad).ceil();
    let panel_height = (bands + card_height).ceil().min(height.floor());
    let x = vx + ((width - panel_width) * 0.5).round().max(0.);
    let y = vy + ((height - panel_height) * 0.42).round().max(0.);
    let top = y + pad + header_height + gap;
    let mut cards = Vec::with_capacity(count);
    for index in 0..count {
        let left = x + pad + index as f32 * (card_width + gap);
        let image = [left + inset, top + inset, preview_width, preview_height];
        let title_y = top + 2. * inset + preview_height;
        let subtitle_y = title_y + title_height + text_gap;
        let icon_size = subtitle_height.min(22.);
        let ordinal_width = (secondary * 2.8).min(preview_width * 0.38);
        let ordinal_left = image[0] + preview_width - ordinal_width;
        let subtitle_left = image[0] + icon_size + text_gap;
        let key_width = (secondary * 1.2).min(preview_width * 0.18);
        // A short preview can still carry a readable digit. Move a status
        // badge beside it if stacking the two would hide the shortcut.
        let key_top = (preview_height * 0.1).min(5.);
        let key_height = secondary
            .min((preview_height * 0.25).max(22.))
            .min(preview_height - 2. * key_top);
        let edge = (preview_height * 0.1).min(6.);
        let status_height = secondary.min(preview_height - 2. * edge);
        let status_top = preview_height - status_height - edge;
        let status_left = if status_top < key_top + key_height + 4. {
            5. + key_width + 6.
        } else {
            6.
        };
        cards.push(Card {
            index,
            rect: [left, top, card_width, card_height],
            preview: image,
            title: [image[0], title_y, preview_width, title_height],
            subtitle: [
                subtitle_left,
                subtitle_y,
                (ordinal_left - subtitle_left - text_gap).max(0.),
                subtitle_height,
            ],
            icon: [image[0], subtitle_y, icon_size, icon_size],
            keycap: [image[0] + 5., image[1] + key_top, key_width, key_height],
            ordinal: [ordinal_left, subtitle_y, ordinal_width, subtitle_height],
            status: [
                image[0] + status_left,
                image[1] + status_top,
                (preview_width - status_left - 6.).max(0.),
                status_height,
            ],
        });
    }
    let counter_width = (secondary * 5.).min((panel_width - 2. * pad) * 0.32);
    let hint = [x + pad, top + card_height + gap];
    Some(Geometry {
        panel: [x, y, panel_width, panel_height],
        assist: None,
        app_filter: None,
        group_filter: None,
        title: [x + pad, y + pad],
        hint,
        header: [
            x + pad,
            y + pad,
            (panel_width - 2. * pad - counter_width - gap).max(0.),
            header_height,
        ],
        footer: [
            hint[0],
            hint[1],
            (panel_width - 2. * pad).max(0.),
            footer_height,
        ],
        counter: [
            x + panel_width - pad - counter_width,
            y + pad,
            counter_width,
            header_height,
        ],
        cards,
    })
}

/// The schematic and its label form one centred group in each ratio button.
pub(crate) fn ratio_parts([x, y, w, h]: Rect, font: f32) -> (Rect, Rect) {
    let label = (font * 0.98).min(h * 0.40);
    let diagram = (h - label - 12.).clamp(1., 25.);
    let gap = 6.;
    let top = y + (h - label - diagram - gap) * 0.5;
    let width = (w - 24.).clamp(1., 74.);
    (
        [x + (w - width) * 0.5, top, width, diagram],
        [x + 8., top + diagram + gap, (w - 16.).max(0.), label],
    )
}

impl Geometry {
    pub(crate) fn with_app_buttons(self, strip: &crate::backend::api::SwitcherCards) -> Self {
        let mut layout = self.with_app_filter(strip.app_filter);
        if layout.assist.is_some()
            || strip.workspace.is_some()
            || strip.application_only
            || strip.isolated_app.is_some()
        {
            return layout;
        }
        // One-card pages keep the search title and app-only button intact.
        // Let their grouping action share the footer with the release hint.
        let band = if layout.header[2] >= 225. {
            &mut layout.header
        } else {
            &mut layout.footer
        };
        let [x, y, w, h] = *band;
        if w >= 192. && h >= 18. {
            let button = (w * 0.4).clamp(78., h * 5.4);
            band[2] -= button + 8.;
            layout.group_filter = Some([x + w - button, y, button, h]);
        }
        layout
    }

    /// Reserve a header button beside the page count. The hit map, control
    /// material and text all use this same rect in logical output coordinates.
    pub(crate) fn with_app_filter(mut self, enabled: bool) -> Self {
        let [x, y, w, h] = self.header;
        if enabled && self.assist.is_none() && w >= 145. && h >= 20. {
            let button = (w * 0.5).clamp(76., h * 5.8);
            self.header[2] -= button + 8.;
            self.app_filter = Some([x + w - button, y, button, h]);
        }
        self
    }

    pub(crate) fn indicator(&self, index: usize) -> Option<Rect> {
        let card = self.cards.get(index)?;
        let [x, y, w, h] = card.rect;
        let width = 40_f32.min(w * 0.25);
        Some([x + (w - width) * 0.5, y + h - 4., width, 3.])
    }

    /// The card's target never changes when the selected or hovered state
    /// changes. Material feedback stays independent of the live window image.
    pub(crate) fn controls(
        &self,
        overlay: &SystemUiOverlay,
        style: &ControlStyle<'_>,
        hovered: Option<usize>,
        buttons: crate::backend::api::SystemUiButtonState,
    ) -> Vec<Control> {
        let mut controls = Vec::with_capacity(self.cards.len() * 5);
        let ui = style.ui;
        if let Some(rect) = self.app_filter {
            let active = overlay
                .switcher
                .as_ref()
                .is_some_and(|p| p.isolated_app.is_some());
            let button = crate::backend::api::SystemUiButton::SwitcherApp;
            controls.push(style.choice_button(rect, active, buttons.interaction(button)));
        }
        if let Some(rect) = self.group_filter {
            let active = overlay.switcher.as_ref().is_some_and(|p| p.grouped);
            let button = crate::backend::api::SystemUiButton::SwitcherGroup;
            controls.push(style.choice_button(rect, active, buttons.interaction(button)));
        }
        if let Some(assist) = &self.assist {
            for (index, &rect) in assist.ratios.iter().enumerate() {
                let selected = index == usize::from(assist.selected);
                let button = crate::backend::api::SystemUiButton::SnapRatio(index as u8);
                controls.push(style.choice_button(rect, selected, buttons.interaction(button)));
                let frame = ratio_parts(rect, Metrics::current().font).0;
                let left = frame[2] * [1. / 3., 0.5, 2. / 3.][index];
                controls.push(Control {
                    rect: frame,
                    radius: 3.,
                    fill: UiPalette::faded(ui.track, style.opacity),
                    stroke: Some(UiPalette::ink(ui.hint_ink, style.opacity * 0.5)),
                });
                controls.push(Control {
                    rect: [
                        frame[0] + 1.,
                        frame[1] + 1.,
                        (left - 2.).max(0.),
                        (frame[3] - 2.).max(0.),
                    ],
                    radius: 2.,
                    fill: if assist.anchor_on_right {
                        UiPalette::ink(ui.hint_ink, style.opacity * 0.35)
                    } else {
                        UiPalette::faded(
                            style.accent,
                            style.opacity * if selected { 0.95 } else { 0.45 },
                        )
                    },
                    stroke: None,
                });
                controls.push(Control {
                    rect: [
                        frame[0] + left + 1.,
                        frame[1] + 1.,
                        (frame[2] - left - 2.).max(0.),
                        (frame[3] - 2.).max(0.),
                    ],
                    radius: 2.,
                    fill: if assist.anchor_on_right {
                        UiPalette::faded(
                            style.accent,
                            style.opacity * if selected { 0.95 } else { 0.45 },
                        )
                    } else {
                        UiPalette::ink(ui.hint_ink, style.opacity * 0.35)
                    },
                    stroke: None,
                });
            }
        }
        let group = overlay
            .switcher
            .as_ref()
            .and_then(|page| page.cards.get(overlay.selected?)?.cycle_group);
        for card in &self.cards {
            let selected = overlay.selected == Some(card.index);
            let hover = hovered == Some(card.index);
            let radius = ui.card_radius.clamp(8., 18.).min(card.rect[2] * 0.12);
            let fill = if selected {
                // Use the same selection material as the rest of system UI.
                super::system_ui_panel::query_field_fill(
                    ui.field,
                    style.accent,
                    ui.selection_alpha,
                    true,
                )
            } else {
                ui.field
            };
            controls.push(Control {
                rect: card.rect,
                radius,
                fill: UiPalette::faded(
                    fill,
                    style.opacity
                        * if selected {
                            0.96
                        } else if hover {
                            0.88
                        } else {
                            0.56
                        },
                ),
                stroke: Some(if selected || hover {
                    UiPalette::faded(
                        style.accent,
                        style.opacity * if selected { 0.92 } else { 0.60 },
                    )
                } else {
                    UiPalette::ink(ui.hint_ink, style.opacity * 0.18)
                }),
            });
            controls.push(Control {
                rect: card.preview,
                radius: (radius - 3.).max(4.),
                fill: UiPalette::faded(ui.track, style.opacity * 0.66),
                stroke: Some(UiPalette::ink(ui.hint_ink, style.opacity * 0.14)),
            });
            controls.push(Control {
                rect: card.icon,
                radius: card.icon[3] * 0.24,
                fill: UiPalette::faded(style.accent, style.opacity * 0.13),
                stroke: None,
            });
            // Outline the existing position labels of the highlighted app.
            // No extra text layer or target moves when the group changes.
            if let Some(group) = group
                && overlay
                    .switcher
                    .as_ref()
                    .and_then(|page| page.cards.get(card.index))
                    .is_some_and(|data| data.cycle_group == Some(group))
            {
                controls.push(Control {
                    rect: card.ordinal,
                    radius: card.ordinal[3] * 0.5,
                    fill: UiPalette::faded(ui.field, style.opacity),
                    stroke: Some(UiPalette::faded(style.accent, style.opacity * 0.72)),
                });
            }
        }
        controls
    }

    /// Badges sit above client pixels so a bright preview cannot wash out
    /// a keyboard shortcut or minimized-state label.
    pub(crate) fn foreground(
        &self,
        overlay: &SystemUiOverlay,
        style: &ControlStyle<'_>,
    ) -> Vec<Control> {
        let ui = style.ui;
        let badge = [ui.panel[0], ui.panel[1], ui.panel[2], 0.97 * style.opacity];
        let mut controls = Vec::with_capacity(self.cards.len() * 2);
        let font = Metrics::current().font;
        for card in &self.cards {
            if overlay
                .switcher
                .as_ref()
                .and_then(|s| s.cards.get(card.index))
                .is_some_and(|c| c.minimized || c.window.is_none())
            {
                controls.push(Control {
                    rect: status_rect(card, font),
                    radius: 5.,
                    fill: badge,
                    stroke: Some(UiPalette::ink(ui.hint_ink, style.opacity * 0.22)),
                });
            }
            if overlay.reserved_digits & (1 << card.index) == 0 {
                controls.push(Control {
                    rect: card.keycap,
                    radius: 5.,
                    fill: badge,
                    stroke: Some(UiPalette::ink(ui.hint_ink, style.opacity * 0.24)),
                });
            }
        }
        controls
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics(density: f32, font: f32) -> Metrics {
        Metrics::new(density, font, 20. * density, 13. * density)
    }

    fn inside(outer: Rect, inner: Rect) -> bool {
        inner.iter().all(|v| v.is_finite())
            && inner[2] >= 0.
            && inner[3] >= 0.
            && inner[0] >= outer[0] - 0.02
            && inner[1] >= outer[1] - 0.02
            && inner[0] + inner[2] <= outer[0] + outer[2] + 0.02
            && inner[1] + inner[3] <= outer[1] + outer[3] + 0.02
    }

    #[test]
    fn assist_page_and_ratio_targets_share_the_scaled_remaining_space() {
        use crate::backend::api::{CompositorRect, SnapAssist};
        use crate::backend::compositor_common::system_ui_panel::{Hit, HitGeometry};
        for (physical, local, companion) in [
            (
                [0., 0., 1280., 800.],
                [0., 0., 1280., 800.],
                [640., 52., 640., 748.],
            ),
            (
                [-1280., 80., 1280., 800.],
                [0., 0., 640., 400.],
                [-640., 132., 640., 748.],
            ),
            (
                [0., 0., 380., 650.],
                [0., 0., 380., 650.],
                [253., 52., 127., 598.],
            ),
        ] {
            let rect = |[x, y, w, h]: [f32; 4]| CompositorRect::new(x, y, w, h);
            let assist = SnapAssist {
                work_area: rect(physical),
                anchor: rect(physical),
                companion: rect(companion),
                ratio: 1,
            };
            let scale = physical[2] / local[2];
            let count = assist_capacity(local[2], companion[2] / scale);
            let geometry = assist_geometry(local, count, &assist, physical).unwrap();
            assert!(inside(local, geometry.panel));
            let targets = geometry.assist.as_ref().unwrap();
            let hit = HitGeometry::for_switcher(&geometry);
            for (i, &[x, y, w, h]) in targets.ratios.iter().enumerate() {
                assert!(inside(geometry.panel, [x, y, w, h]));
                assert_eq!(
                    hit.hit_test(f64::from(x + w / 2.), f64::from(y + h / 2.)),
                    Hit::SnapRatio(i as u8)
                );
            }
            for card in &geometry.cards {
                assert!(inside(geometry.panel, card.rect));
                assert_eq!(
                    hit.hit_test(f64::from(card.rect[0] + 5.), f64::from(card.rect[1] + 5.)),
                    Hit::Item(card.index, 0.)
                );
                assert!(targets.ratios.iter().all(|r| r[1] + r[3] < card.rect[1]));
            }
        }
    }

    #[test]
    fn card_capacity_and_preview_fit_share_the_width_budget() {
        let m = metrics(1., 18.);
        assert_eq!(m.capacity(1280.), 5);
        assert_eq!(m.capacity(740.), 3);
        assert_eq!(m.capacity(320.), 1);
        for density in [0.8, 1., 1.25] {
            for font in [14., 18., 24., 32.] {
                let m = metrics(density, font);
                for (w, h) in [(320., 480.), (740., 650.), (1280., 800.), (3840., 2160.)] {
                    let capacity = m.capacity(w);
                    assert!((1..=MAX_CARDS).contains(&capacity));
                    for count in 1..=capacity {
                        let viewport = [-w, 135., w, h];
                        let layout = layout(viewport, count, m).unwrap();
                        assert!(inside(viewport, layout.panel));
                        assert_eq!(layout.panel[2].fract(), 0.);
                        assert_eq!(layout.panel[3].fract(), 0.);
                        for card in &layout.cards {
                            assert!(inside(layout.panel, card.rect));
                            for rect in [
                                card.preview,
                                card.title,
                                card.subtitle,
                                card.icon,
                                card.ordinal,
                                card.keycap,
                                card.status,
                            ] {
                                assert!(inside(card.rect, rect));
                            }
                        }
                    }
                    assert!(layout([0., 0., w, h], capacity + 1, m).is_none());
                }
            }
        }
    }

    #[test]
    fn status_and_digit_remain_separate_on_short_large_text_outputs() {
        for density in [0.8, 1., 1.25] {
            for font in [14., 18., 24., 32.] {
                let metrics = metrics(density, font);
                for width in [180., 320., 640., 800.] {
                    for height in [160., 200., 240., 360., 480.] {
                        let view = [10., -height, width, height];
                        let page = layout(view, metrics.capacity(width), metrics).unwrap();
                        for card in &page.cards {
                            let key = card.keycap;
                            let status = status_rect(card, font);
                            assert!(inside(card.preview, key));
                            assert!(inside(card.preview, status));
                            assert!(key[1] + key[3] <= status[1] || key[0] + key[2] <= status[0]);
                            if card.preview[3] >= 32. {
                                assert!(key[3] >= 19.);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn same_app_badges_follow_selection_across_themes_without_moving_targets() {
        use crate::backend::api::{SwitcherCard, SwitcherCards};
        use crate::backend::compositor_common::ui_theme::UiTheme;
        let mut overlay = SystemUiOverlay {
            switcher: Some(SwitcherCards {
                cards: [Some(1), None, Some(1)]
                    .map(|group| SwitcherCard {
                        cycle_group: group,
                        ..Default::default()
                    })
                    .to_vec(),
                ..Default::default()
            }),
            ..Default::default()
        };
        for theme in [UiTheme::Glass, UiTheme::GlassDark] {
            let style = ControlStyle {
                ui: theme.palette(),
                accent: [0.2, 0.6, 0.7, 1.],
                opacity: 0.8,
            };
            for (width, m) in [(620., metrics(0.8, 14.)), (1440., metrics(1.25, 28.))] {
                let geo = layout([0., 0., width, 600.], 3, m).unwrap();
                for selected in [0, 1, 2] {
                    overlay.selected = Some(selected);
                    let controls = geo.controls(&overlay, &style, Some(1), Default::default());
                    for card in &geo.cards {
                        let badge = controls.iter().find(|control| control.rect == card.ordinal);
                        assert_eq!(badge.is_some(), selected != 1 && card.index != 1);
                        if let Some(badge) = badge {
                            assert!(inside(card.rect, badge.rect));
                            assert_eq!(
                                badge.stroke,
                                Some(UiPalette::faded(style.accent, style.opacity * 0.72))
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn app_filter_keeps_the_counter_and_card_hit_map_separate() {
        use crate::backend::compositor_common::system_ui_panel::{Hit, HitGeometry};
        for (width, count) in [(400., 1), (1280., 4), (720., 0)] {
            let base = layout_page([-width, 40., width, 480.], count, metrics(1., 18.)).unwrap();
            let geometry = base.clone().with_app_filter(true);
            let [x, y, w, h] = geometry.app_filter.unwrap();
            assert!(inside(base.header, [x, y, w, h]));
            assert!(geometry.header[0] + geometry.header[2] < x);
            assert!(geometry.counter[0] > x + w);
            assert_eq!(geometry.cards, base.cards);
            let center = |g: &Geometry| {
                HitGeometry::for_switcher(g).hit_test(f64::from(x + w / 2.), f64::from(y + h / 2.))
            };
            assert_eq!(center(&geometry), Hit::SwitcherApp);
            assert_eq!(center(&base), Hit::Panel);
        }
    }

    #[test]
    fn switcher_groups_share_hit_geometry_without_displacing_the_app_filter() {
        use crate::backend::api::SwitcherCards;
        use crate::backend::compositor_common::system_ui_panel::{Hit, HitGeometry};
        let mut strip = SwitcherCards {
            app_filter: true,
            ..Default::default()
        };
        for (width, count) in [(400., 1), (1280., 4), (800., 0)] {
            let base = layout_page([-width, 40., width, 500.], count, metrics(1., 18.)).unwrap();
            let geometry = base.clone().with_app_buttons(&strip);
            let rect = geometry.group_filter.unwrap();
            assert!(inside(base.header, rect) || inside(base.footer, rect));
            assert_eq!(
                geometry.app_filter,
                base.clone().with_app_filter(true).app_filter
            );
            let hit = HitGeometry::for_switcher(&geometry);
            for ([x, y, w, h], expected) in [
                (rect, Hit::SwitcherGroup),
                (geometry.app_filter.unwrap(), Hit::SwitcherApp),
            ] {
                assert_eq!(
                    hit.hit_test((x + w * 0.5) as f64, (y + h * 0.5) as f64),
                    expected
                );
            }
            strip.application_only = true;
            assert!(base.with_app_buttons(&strip).group_filter.is_none());
            strip.application_only = false;
        }
    }

    #[test]
    fn card_centers_and_indicators_keep_the_original_visible_indices() {
        let m = metrics(1., 18.);
        let geometry = layout([-800., 60., 800., 600.], 3, m).unwrap();
        for (index, card) in geometry.cards.iter().enumerate() {
            assert_eq!(card.index, index);
            assert!(inside(card.rect, geometry.indicator(index).unwrap()));
            if let Some(next) = geometry.cards.get(index + 1) {
                assert!(card.rect[0] + card.rect[2] < next.rect[0]);
            }
        }
        assert_eq!(geometry.indicator(3), None);
    }

    #[test]
    fn invalid_viewports_and_empty_lists_decline_card_presentation() {
        let m = metrics(1., 18.);
        for viewport in [
            [0., 0., 0., 800.],
            [0., 0., 170., 800.],
            [0., 0., 800., 150.],
            [0., 0., 800., -1.],
            [f32::NAN, 0., 800., 600.],
            [0., f32::INFINITY, 800., 600.],
        ] {
            assert!(layout(viewport, 1, m).is_none());
        }
        assert!(layout([0., 0., 800., 600.], 0, m).is_none());
    }
}
