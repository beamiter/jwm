//! Activity rows use exactly one shared pitch for paint and input.
use super::hub::icons as symbols;
use super::{Bitmap, panel, surface::Surface, ui_theme};
use crate::backend::api::SystemUiOverlay;

pub(super) fn metrics(
    overlay: &SystemUiOverlay,
    viewport: panel::Rect,
    size: f32,
) -> Option<(f32, f32)> {
    if overlay.locked
        || overlay.activity_rows.is_empty()
        || overlay.activity_rows.len() != overlay.items.len()
    {
        return None;
    }
    let width = (panel::max_content_width(viewport[2]) as f32).min(560.);
    let pitch = (size * 3.4).ceil().max(62.);
    let available = panel::ListBands {
        title: !overlay.title.is_empty(),
        query: overlay.query.is_some(),
        preview_actions: false,
        hint: !overlay.hint.is_empty(),
    }
    .available_height(viewport[3], size, ui_theme::palette());
    (width >= 420. && available >= pitch * overlay.items.len() as f32).then_some((width, pitch))
}

pub(super) fn raster(
    overlay: &SystemUiOverlay,
    viewport: panel::Rect,
    desc: &str,
    size: f32,
    scale: f32,
) -> Option<Bitmap> {
    let (width, pitch) = metrics(overlay, viewport, size)?;
    let mut surface = Surface::new(
        width,
        pitch * overlay.items.len() as f32 + 2. * panel::TEXT_PAD,
        desc,
        scale,
    )?;
    let ui = ui_theme::palette();
    for (i, row) in overlay.activity_rows.iter().enumerate() {
        let cy = panel::TEXT_PAD + (i as f32 + 0.5) * pitch;
        let small = (size * 0.82).max(13.);
        let action = surface.label(row.action, small, 120., ui.hint_ink);
        let aw = action.1 as f32 / scale;
        let right = width - 14.;
        pill(
            &mut surface,
            [
                right - aw - 10.,
                cy - (small + 14.) * 0.5,
                aw + 20.,
                small + 14.,
            ],
            ui.hint_ink,
        );
        surface.over(action, right - aw, cy);
        let budget = (right - aw - 42. - 62.).max(1.);
        let title = surface.label(&row.title, size, budget, ui.item_ink);
        let detail = surface.label(&row.detail, small, budget, ui.hint_ink);
        surface.put(title, 62., cy - small * 0.65);
        surface.put(detail, 62., cy + size * 0.75);
        icon(&mut surface, row.kind, row.tone, cy, ui.item_ink);
    }
    Some(surface.image)
}

fn icon(
    surface: &mut Surface<'_>,
    kind: xbar_core::LiveActivityKind,
    tone: xbar_core::LiveActivityTone,
    cy: f32,
    ink: [u8; 4],
) {
    use xbar_core::{LiveActivityKind as K, LiveActivityTone as T};
    let color = match tone {
        T::Urgent => [235, 75, 88, 255],
        T::Accent => [123, 110, 235, 255],
        T::Active => [40, 157, 205, 255],
        T::Muted if kind == K::KeepAwake => [247, 166, 50, 255],
        T::Muted => [117, 137, 157, 255],
    };
    let scale = surface.scale;
    let w = surface.image.1;
    let h = surface.image.2;
    for y in 0..(36. * scale).ceil() as u32 {
        for x in 0..(36. * scale).ceil() as u32 {
            let dx = (x as f32 + 0.5) / scale - 18.;
            let dy = (y as f32 + 0.5) / scale - 18.;
            let mark = match kind {
                K::Recording => dx.hypot(dy) < 6.,
                K::RemoteControl => false,
                K::AgentWaiting | K::AgentRunning => {
                    ((dx.abs() - 7.).abs() < 1. && dy.abs() < 5.)
                        || ((dy.abs() - 5.).abs() < 1. && dx.abs() < 7.)
                        || ((dx.abs() - 3.).abs() < 1. && dy.abs() < 1.)
                        || (dx.abs() < 1. && dy < -5. && dy > -9.)
                }
                K::MediaPlaying | K::EvaVoice => false,
                K::FocusMode => dx.hypot(dy) < 8. && (dx - 4.).hypot(dy - 3.) > 7.,
                K::KeepAwake => {
                    let r = dx.hypot(dy);
                    r < 4.8
                        || ((7.0..=10.).contains(&r)
                            && (dx.abs().min(dy.abs()) < 1. || (dx.abs() - dy.abs()).abs() < 1.3))
                }
            };
            let px = (14. * scale) as u32 + x;
            let py = ((cy - 18.) * scale).round() as u32 + y;
            if px >= w || py >= h || dx.hypot(dy) > 18.5 {
                continue;
            }
            let at = ((py * w + px) * 4) as usize;
            let mut c = if mark { ink } else { color };
            if !mark {
                c[3] = (40. * (18.5 - dx.hypot(dy)).clamp(0., 1.)) as u8;
            }
            surface.image.0[at..at + 4].copy_from_slice(&c);
        }
    }
    let shortcut = match kind {
        K::RemoteControl => Some('R'),
        K::MediaPlaying => Some('U'),
        K::EvaVoice => Some('M'),
        _ => None,
    };
    if let Some(key) = shortcut {
        let symbol = symbols::raster(key, ink, scale);
        surface.over(symbol, 22., cy);
    }
}

fn pill(surface: &mut Surface<'_>, [x, y, w, h]: [f32; 4], ink: [u8; 4]) {
    let scale = surface.scale;
    for py in (y * scale).floor().max(0.) as u32..((y + h) * scale).ceil() as u32 {
        for px in (x * scale).floor().max(0.) as u32..((x + w) * scale).ceil() as u32 {
            if px >= surface.image.1 || py >= surface.image.2 {
                continue;
            }
            let dx = ((px as f32 + 0.5) / scale - x - w * 0.5).abs() - (w * 0.5 - 9.);
            let dy = ((py as f32 + 0.5) / scale - y - h * 0.5).abs() - (h * 0.5 - 9.);
            let dist = dx.max(0.).hypot(dy.max(0.)) + dx.max(dy).min(0.) - 9.;
            if dist > 0.5 {
                continue;
            }
            let at = ((py * surface.image.1 + px) * 4) as usize;
            surface.image.0[at..at + 3].copy_from_slice(&ink[..3]);
            surface.image.0[at + 3] = if dist > -1. { 35 } else { 9 };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::api::ActivityRow;
    #[test]
    fn rich_rows_fit_scales_and_fall_back_on_small_viewports() {
        let mut overlay = SystemUiOverlay {
            title: "Activities".into(),
            items: vec!["Media".into()],
            activity_rows: vec![ActivityRow {
                kind: xbar_core::LiveActivityKind::MediaPlaying,
                tone: xbar_core::LiveActivityTone::Active,
                title: "Cloud Sea".into(),
                detail: "JWM Studio".into(),
                action: "Play / pause",
            }],
            ..Default::default()
        };
        let viewport = [0., 0., 1024., 700.];
        for scale in [1., 1.25, 1.5, 2.] {
            let (pixels, w, h) = raster(&overlay, viewport, "DejaVu Sans 11", 18., scale).unwrap();
            assert_eq!(pixels.len(), (w * h * 4) as usize);
            assert!(pixels.iter().any(|v| *v != 0));
        }
        for (font, size) in [("DejaVu Sans 14", 23.), ("DejaVu Sans 18", 30.)] {
            overlay.activity_rows = vec![overlay.activity_rows[0].clone(); 3];
            overlay.items = vec!["Media".into(); 3];
            let (_, pitch) = metrics(&overlay, viewport, size).unwrap();
            let (_, _, height) = raster(&overlay, viewport, font, size, 1.5).unwrap();
            assert_eq!(
                height,
                ((pitch * 3. + 2. * panel::TEXT_PAD) * 1.5).ceil() as u32
            );
        }
        assert!(metrics(&overlay, [0., 0., 300., 700.], 18.).is_none());
        assert!(metrics(&overlay, [0., 0., 1024., 120.], 18.).is_none());
    }
}
