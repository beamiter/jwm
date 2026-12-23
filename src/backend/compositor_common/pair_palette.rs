//! A single themed control surface for a confirmed floating window pair.
use super::{
    system_ui_panel::{Control, ControlStyle, Rect},
    ui_theme,
};
use crate::backend::{
    api::{PairAction, PairPalette},
    compositor_font,
};
use xbar_core::components::Interaction;

#[derive(Clone, Debug)]
pub(crate) struct Geometry {
    pub panel: Rect,
    pub actions: Vec<(PairAction, Rect)>,
    disabled: Vec<(PairAction, Rect)>,
    titles: [Rect; 2],
    diagram: Rect,
    footer: Rect,
    memory: Rect,
}
impl Geometry {
    /// Follow the painted rows. Vertical movement chooses the nearest
    /// column in the next row, which may contain fewer enabled buttons.
    pub(crate) fn neighbor(
        &self,
        current: PairAction,
        direction: crate::backend::api::ExposeNavDirection,
    ) -> Option<PairAction> {
        use crate::backend::api::ExposeNavDirection::{Down, Left, Right, Up};
        let center = |[x, y, w, h]: Rect| (x + w * 0.5, y + h * 0.5);
        let (x, y) = center(self.actions.iter().find(|(a, _)| *a == current)?.1);
        self.actions
            .iter()
            .filter_map(|&(action, rect)| {
                let (a, b) = center(rect);
                let (forward, side) = match direction {
                    Left if b == y => (x - a, 0.),
                    Right if b == y => (a - x, 0.),
                    Up => (y - b, (x - a).abs()),
                    Down => (b - y, (x - a).abs()),
                    _ => return None,
                };
                (forward > 0.).then_some((action, forward, side))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1).then(a.2.total_cmp(&b.2)))
            .map(|v| v.0)
    }

    pub(crate) fn hit(&self, x: f32, y: f32) -> Option<PairAction> {
        self.actions
            .iter()
            .find_map(|&(action, [left, top, w, h])| {
                (x >= left && x < left + w && y >= top && y < top + h).then_some(action)
            })
    }
}

pub(crate) fn geometry(state: &PairPalette) -> Option<Geometry> {
    let work = state.divider.work_area.normalized()?;
    if work.width < 240. || work.height < 280. {
        return None;
    }
    let cfg = crate::config::CONFIG.load();
    let font = compositor_font::ui_font_pixel_size(cfg.system_ui_font()).clamp(14., 32.);
    let width = (work.width - 24.).min(436.);
    let pad = (work.height * 0.043).min(16.);
    let gap = 6.;
    let head = (font * 2.2 + 28.).min(work.height * 0.20);
    let foot = (font + 16.).min(work.height * 0.085);
    let memory = (font * 1.4 + 8.).min(work.height * 0.085);
    let row = (font * 2. + 10.)
        .max(42.)
        .min((work.height - 16. - pad * 2. - head - gap * 4. - foot - memory) / 4.);
    let height = pad * 2. + head + row * 4. + gap * 4. + foot + memory;
    let x =
        (state.divider.split_x - width * 0.5).clamp(work.x + 8., work.x + work.width - width - 8.);
    let y = (work.y + (work.height - height) * 0.5).max(work.y + 8.);
    let inner = width - pad * 2.;
    let third = (inner - gap * 2.) / 3.;
    let half = (inner - gap) / 2.;
    let top = y + pad + head;
    let mut actions = Vec::with_capacity(9);
    let mut disabled = Vec::with_capacity(3);
    for i in 0..3 {
        actions.push((
            PairAction::Ratio(i),
            [x + pad + i as f32 * (third + gap), top, third, row],
        ));
    }
    for (i, action) in [PairAction::Swap, PairAction::Minimize]
        .into_iter()
        .enumerate()
    {
        actions.push((
            action,
            [
                x + pad + i as f32 * (half + gap),
                top + row + gap,
                half,
                row,
            ],
        ));
    }
    if state.can_undo {
        actions.push((
            PairAction::Undo,
            [x + pad, top + 2. * (row + gap), half, row],
        ));
    } else {
        disabled.push((
            PairAction::Undo,
            [x + pad, top + 2. * (row + gap), half, row],
        ));
    }
    actions.push((
        PairAction::Detach,
        [x + pad + half + gap, top + 2. * (row + gap), half, row],
    ));
    let memory_y = top + 3. * (row + gap);
    for (i, action, enabled) in [
        (0, PairAction::Save, state.can_save),
        (1, PairAction::Recall, state.can_recall),
    ] {
        let rect = [
            x + pad + i as f32 * (half + gap),
            memory_y + memory,
            half,
            row,
        ];
        if enabled {
            actions.push((action, rect));
        } else {
            disabled.push((action, rect));
        }
    }
    let diagram_h = 24f32.min(head * 0.4);
    let title_y = y + pad + diagram_h + 6.;
    Some(Geometry {
        panel: [x, y, width, height],
        actions,
        disabled,
        diagram: [x + pad, y + pad, inner, diagram_h],
        titles: [
            [
                x + pad,
                title_y,
                half,
                (head - diagram_h - 6.).min(font * 1.4),
            ],
            [
                x + pad + half + gap,
                title_y,
                half,
                (head - diagram_h - 6.).min(font * 1.4),
            ],
        ],
        memory: [x + pad, memory_y, inner, memory],
        footer: [x + pad, y + height - foot - pad, inner, foot],
    })
}

fn paint(pixels: &mut [u8], size: [u32; 2], origin: [f32; 2], control: Control) {
    let [width, height] = size;
    let [x, y, w, h] = control.rect;
    let left = (x - origin[0]).round() as i32;
    let top = (y - origin[1]).round() as i32;
    let w = w.ceil().max(0.) as i32;
    let h = h.ceil().max(0.) as i32;
    let radius = control
        .radius
        .min(w as f32 * 0.5)
        .min(h as f32 * 0.5)
        .max(0.);
    for yy in 0..h {
        for xx in 0..w {
            let dx = (radius - (xx.min(w - xx - 1) as f32 + 0.5)).max(0.);
            let dy = (radius - (yy.min(h - yy - 1) as f32 + 0.5)).max(0.);
            let edge = radius - dx.hypot(dy);
            let coverage = (edge + 0.5).clamp(0., 1.);
            let (px, py) = (left + xx, top + yy);
            if coverage <= 0. || px < 0 || py < 0 || px >= width as i32 || py >= height as i32 {
                continue;
            }
            let mut fill = control.fill;
            if let Some(stroke) = control.stroke
                && edge < 1.
            {
                fill = stroke;
            }
            let at = ((py as u32 * width + px as u32) * 4) as usize;
            let alpha = fill[3].clamp(0., 1.) * coverage;
            let old = pixels[at + 3] as f32 / 255.;
            let a = alpha + old * (1. - alpha);
            if a <= 0. {
                continue;
            }
            for c in 0..3 {
                pixels[at + c] = ((fill[c].clamp(0., 1.) * alpha
                    + pixels[at + c] as f32 / 255. * old * (1. - alpha))
                    / a
                    * 255.)
                    .round() as u8;
            }
            pixels[at + 3] = (a * 255.).round() as u8;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn text(
    pixels: &mut [u8],
    size: [u32; 2],
    origin: [f32; 2],
    rect: Rect,
    text: &str,
    font: &str,
    px: f32,
    ink: [u8; 4],
    center: bool,
) {
    let [x, y, w, h] = rect;
    let px = px.min((h - 2.).max(1.));
    let fitted = compositor_font::fit_ui_text(text, font, px, w.max(0.) as u32);
    let (data, tw, th) = compositor_font::render_ui_text_to_rgba(&fitted, font, px, ink);
    let left = (x - origin[0] + if center { (w - tw as f32) * 0.5 } else { 0. }).round() as i32;
    let top = (y - origin[1] + (h - th as f32) * 0.5).round() as i32;
    for row in 0..th {
        for col in 0..tw {
            let (x, y) = (left + col as i32, top + row as i32);
            if x < 0 || y < 0 || x >= size[0] as i32 || y >= size[1] as i32 {
                continue;
            }
            let src = ((row * tw + col) * 4) as usize;
            let dst = ((y as u32 * size[0] + x as u32) * 4) as usize;
            let a = data[src + 3] as f32 / 255.;
            for c in 0..3 {
                pixels[dst + c] =
                    (data[src + c] as f32 * a + pixels[dst + c] as f32 * (1. - a)).round() as u8;
            }
        }
    }
}

fn action_label(action: PairAction) -> (&'static str, &'static str) {
    match action {
        PairAction::Ratio(0) => ("1", "1:2"),
        PairAction::Ratio(1) => ("2", "1:1"),
        PairAction::Ratio(_) => ("3", "2:1"),
        PairAction::Swap => ("S", "Swap"),
        PairAction::Minimize => ("M", "Minimize"),
        PairAction::Undo => ("U", "Previous"),
        PairAction::Detach => ("D", "Unlink"),
        PairAction::Save => ("K", "Save"),
        PairAction::Recall => ("R", "Recall"),
    }
}

#[allow(clippy::too_many_arguments)]
fn action_text(
    pixels: &mut [u8],
    size: [u32; 2],
    origin: [f32; 2],
    rect: Rect,
    key: &str,
    label: &str,
    font: &str,
    px: f32,
    ink: [u8; 4],
    field: Rect,
    rim: [u8; 4],
) {
    let [x, y, w, h] = rect;
    if w < 120. {
        text(
            pixels,
            size,
            origin,
            [x + 5., y, (w - 10.).max(0.), h],
            &format!("{key} {label}"),
            font,
            px * 0.72,
            ink,
            true,
        );
        return;
    }
    let side = (px * 1.2).clamp(20., 30.).min(h - 8.);
    let cap = [x + 9., y + (h - side) * 0.5, side, side];
    paint(
        pixels,
        size,
        origin,
        Control {
            rect: cap,
            radius: 5.,
            fill: field,
            stroke: Some(ui_theme::UiPalette::ink(rim, 0.25)),
        },
    );
    text(pixels, size, origin, cap, key, font, px * 0.67, ink, true);
    let left = cap[0] + side + 8.;
    text(
        pixels,
        size,
        origin,
        [left, y, (x + w - left - 9.).max(0.), h],
        label,
        font,
        px * 0.80,
        ink,
        true,
    );
}

pub(crate) fn raster(state: &PairPalette) -> (Vec<u8>, u32, u32) {
    let Some(g) = geometry(state) else {
        return Default::default();
    };
    let cfg = crate::config::CONFIG.load();
    let font = cfg.system_ui_font();
    let px = compositor_font::ui_font_pixel_size(font).clamp(14., 32.);
    let ui = ui_theme::palette();
    let accent = ui.panel_accent(cfg.behavior().snap_preview_color);
    let style = ControlStyle {
        ui,
        accent,
        opacity: 1.,
    };
    let [x, y, w, h] = g.panel;
    let size = [w.ceil() as u32, h.ceil() as u32];
    let origin = [x, y];
    let mut pixels = vec![0; (size[0] * size[1] * 4) as usize];
    paint(
        &mut pixels,
        size,
        origin,
        Control {
            rect: g.panel,
            radius: 18.,
            fill: [ui.panel[0], ui.panel[1], ui.panel[2], 1.],
            stroke: Some(ui_theme::UiPalette::ink(ui.hint_ink, 0.35)),
        },
    );
    let work = state.divider.work_area;
    let share = ((state.divider.proposed_x.unwrap_or(state.divider.split_x) - work.x) / work.width)
        .clamp(0.25, 0.75);
    let [dx, dy, dw, dh] = g.diagram;
    for (rect, color) in [
        ([dx, dy, dw * share - 2., dh], accent),
        (
            [dx + dw * share + 2., dy, dw * (1. - share) - 2., dh],
            ui.field,
        ),
    ] {
        paint(
            &mut pixels,
            size,
            origin,
            Control {
                rect,
                radius: 5.,
                fill: color,
                stroke: Some(ui_theme::UiPalette::ink(ui.hint_ink, 0.4)),
            },
        );
    }
    let left = (share * 100.).round() as u32;
    text(
        &mut pixels,
        size,
        origin,
        [dx, dy, dw * share - 2., dh],
        &format!("{left}%"),
        font,
        px * 0.75,
        ui.item_ink,
        true,
    );
    text(
        &mut pixels,
        size,
        origin,
        [dx + dw * share + 2., dy, dw * (1. - share) - 2., dh],
        &format!("{}%", 100 - left),
        font,
        px * 0.75,
        ui.item_ink,
        true,
    );
    let swapped = state.hovered.unwrap_or(state.selected) == PairAction::Swap;
    let titles = if swapped {
        [&state.right_title, &state.left_title]
    } else {
        [&state.left_title, &state.right_title]
    };
    text(
        &mut pixels,
        size,
        origin,
        g.titles[0],
        titles[0],
        font,
        px * 0.8,
        ui.item_ink,
        false,
    );
    text(
        &mut pixels,
        size,
        origin,
        g.titles[1],
        titles[1],
        font,
        px * 0.8,
        ui.item_ink,
        false,
    );
    for &(action, rect) in &g.actions {
        let interaction = if state.pressed == Some(action) && state.hovered == Some(action) {
            Interaction::Press
        } else if state.hovered == Some(action) {
            Interaction::Hover
        } else {
            Interaction::Rest
        };
        let mut control = style.choice_button(rect, action == state.selected, interaction);
        control.radius = 9.;
        paint(&mut pixels, size, origin, control);
        let (key, mut label) = action_label(action);
        if action == PairAction::Save && state.memory.is_some() {
            label = "Update";
        }
        action_text(
            &mut pixels,
            size,
            origin,
            rect,
            key,
            label,
            font,
            px,
            ui.item_ink,
            ui.field,
            ui.hint_ink,
        );
    }
    for &(action, rect) in &g.disabled {
        let mut inactive = style.choice_button(rect, false, Interaction::Rest);
        inactive.radius = 9.;
        inactive.fill[3] *= 0.35;
        inactive.stroke = inactive.stroke.map(|mut c| {
            c[3] *= 0.45;
            c
        });
        paint(&mut pixels, size, origin, inactive);
        let mut muted = ui.hint_ink;
        for (channel, background) in muted[..3].iter_mut().zip(ui.panel) {
            *channel = (*channel as f32 * 0.48 + background * 255. * 0.52).round() as u8;
        }
        let (key, mut label) = action_label(action);
        if action == PairAction::Save && state.memory.is_some() {
            label = "Update";
        }
        action_text(
            &mut pixels,
            size,
            origin,
            rect,
            key,
            label,
            font,
            px,
            muted,
            [0.; 4],
            muted,
        );
    }
    let [mx, my, mw, mh] = g.memory;
    if let Some(memory) = &state.memory {
        let percent = memory.left_percent.clamp(1, 99);
        for (i, label) in [
            format!(
                "Saved {percent}% · {}",
                memory
                    .left_app
                    .rsplit('.')
                    .next()
                    .unwrap_or(&memory.left_app)
            ),
            format!(
                "{}% · {}",
                100 - percent,
                memory
                    .right_app
                    .rsplit('.')
                    .next()
                    .unwrap_or(&memory.right_app)
            ),
        ]
        .iter()
        .enumerate()
        {
            let half = (mw - 6.) * 0.5;
            text(
                &mut pixels,
                size,
                origin,
                [mx + i as f32 * (half + 6.), my, half, mh],
                label,
                font,
                px * 0.72,
                ui.hint_ink,
                false,
            );
        }
    } else {
        text(
            &mut pixels,
            size,
            origin,
            g.memory,
            if state.can_save {
                "Save this split to reuse its layout"
            } else {
                "Save needs distinct app identities"
            },
            font,
            px * 0.72,
            ui.hint_ink,
            false,
        );
    }
    let hint = [
        "Arrows choose · Enter applies · Esc closes",
        "Enter applies · Esc closes",
        "Enter · Esc",
    ]
    .into_iter()
    .find(|hint| {
        compositor_font::fit_ui_text(hint, font, px * 0.72, g.footer[2].max(0.) as u32) == *hint
    })
    .unwrap_or("Enter · Esc");
    text(
        &mut pixels,
        size,
        origin,
        g.footer,
        hint,
        font,
        px * 0.72,
        ui.hint_ink,
        false,
    );
    (pixels, size[0], size[1])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::api::{CompositorRect, PairDivider};

    fn fixture(work: Rect) -> PairPalette {
        let [x, y, w, h] = work;
        PairPalette {
            divider: PairDivider {
                work_area: CompositorRect::new(x, y, w, h),
                split_x: x + w * 0.4,
                proposed_x: None,
                hovered: false,
                dragging: false,
            },
            left_title: "Project Notes".into(),
            right_title: "Build Monitor".into(),
            selected: PairAction::Swap,
            hovered: None,
            pressed: None,
            can_undo: false,
            can_save: true,
            can_recall: false,
            memory: None,
        }
    }

    #[test]
    fn menu_hits_stay_inside_compact_and_negative_origin_outputs() {
        for work in [
            [-1280., 30., 1280., 770.],
            [0., 52., 380., 598.],
            [0., 0., 240., 280.],
        ] {
            let mut state = fixture(work);
            for can_undo in [false, true] {
                state.can_undo = can_undo;
                let geometry = geometry(&state).unwrap();
                let [x, y, w, h] = geometry.panel;
                assert!(
                    x >= work[0]
                        && y >= work[1]
                        && x + w <= work[0] + work[2]
                        && y + h <= work[1] + work[3]
                );
                for &(action, [left, top, width, height]) in &geometry.actions {
                    assert!(
                        left >= x && top >= y && left + width <= x + w && top + height <= y + h
                    );
                    assert_eq!(
                        geometry.hit(left + width * 0.5, top + height * 0.5),
                        Some(action)
                    );
                }
                if can_undo {
                    assert!(geometry.actions.iter().any(|&(a, _)| a == PairAction::Undo));
                } else {
                    assert!(geometry.actions.iter().all(|&(a, _)| a != PairAction::Undo));
                }
                assert_eq!(geometry.hit(x - 1., y), None);
            }
        }
    }

    #[test]
    fn arrows_follow_rows_and_skip_inactive_history() {
        use crate::backend::api::ExposeNavDirection::{Down, Left, Right, Up};
        use PairAction::{Detach, Minimize, Ratio, Swap, Undo};
        let mut palette = fixture([-741., 37., 741., 613.]);
        palette.can_undo = false;
        let g = geometry(&palette).unwrap();
        assert_eq!(g.neighbor(Ratio(0), Right), Some(Ratio(1)));
        assert_eq!(g.neighbor(Ratio(2), Right), None);
        assert_eq!(g.neighbor(Ratio(0), Down), Some(Swap));
        assert_eq!(g.neighbor(Ratio(2), Down), Some(Minimize));
        assert_eq!(g.neighbor(Swap, Down), Some(Detach));
        assert_eq!(g.neighbor(Detach, Left), None);
        palette.can_undo = true;
        let g = geometry(&palette).unwrap();
        assert_eq!(g.neighbor(Detach, Left), Some(Undo));
        assert_eq!(g.neighbor(Undo, Up), Some(Swap));
    }

    #[test]
    fn memory_actions_share_hit_geometry_and_skip_disabled_slots() {
        use crate::backend::api::ExposeNavDirection::{Down, Left, Right, Up};
        for work in [[0., 0., 240., 280.], [-741., 37., 741., 613.]] {
            for (can_save, can_recall) in
                [(false, false), (true, false), (true, true), (false, true)]
            {
                let mut state = fixture(work);
                state.can_save = can_save;
                state.can_recall = can_recall;
                let g = geometry(&state).unwrap();
                let [x, y, w, h] = g.panel;
                for &(action, [ax, ay, aw, ah]) in g.actions.iter().chain(&g.disabled) {
                    assert!(aw > 0. && ah > 0.);
                    assert!(ax >= x && ay >= y && ax + aw <= x + w && ay + ah <= y + h);
                    let hit = g.hit(ax + aw * 0.5, ay + ah * 0.5);
                    assert_eq!(
                        hit,
                        g.actions
                            .iter()
                            .any(|&(a, _)| a == action)
                            .then_some(action)
                    );
                }
                assert_eq!(
                    g.actions.iter().any(|&(a, _)| a == PairAction::Save),
                    can_save
                );
                assert_eq!(
                    g.actions.iter().any(|&(a, _)| a == PairAction::Recall),
                    can_recall
                );
                if can_recall {
                    assert_eq!(g.neighbor(PairAction::Recall, Up), Some(PairAction::Detach));
                    assert_eq!(
                        g.neighbor(PairAction::Detach, Down),
                        Some(PairAction::Recall)
                    );
                    assert_eq!(
                        g.neighbor(PairAction::Recall, Left),
                        can_save.then_some(PairAction::Save)
                    );
                }
                if can_save {
                    assert_eq!(
                        g.neighbor(PairAction::Save, Right),
                        can_recall.then_some(PairAction::Recall)
                    );
                }
                for &(_, rect) in g.actions.iter().chain(&g.disabled) {
                    assert!(
                        rect[1] + rect[3] <= g.memory[1] || rect[1] >= g.memory[1] + g.memory[3]
                    );
                }
            }
        }
    }
}
