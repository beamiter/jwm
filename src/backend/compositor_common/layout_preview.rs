//! Decoration for the existing snap rectangle. The compositor owns the
//! texture. Slot choice and the final window order belong to the WM.
use super::{
    expose::label,
    system_ui_panel::{Control, Rect},
    ui_theme,
};
use crate::backend::api::{LayoutPreview, LayoutPreviewKind};
use std::time::{Duration, Instant};

struct Badge<T> {
    kind: LayoutPreviewKind,
    budget: u32,
    font: String,
    ink: [u8; 4],
    panel: [f32; 4],
    texture: T,
    size: [f32; 2],
}

pub(crate) struct Overlay<T> {
    cue: Option<LayoutPreview>,
    flash: Option<(Instant, Duration)>,
    badge: Option<Badge<T>>,
}

impl<T> Default for Overlay<T> {
    fn default() -> Self {
        Self {
            cue: None,
            flash: None,
            badge: None,
        }
    }
}

fn caption(kind: LayoutPreviewKind) -> String {
    match kind {
        LayoutPreviewKind::Insert {
            slot,
            total,
            display: Some(output),
        } => format!("Display {output}   ·   Insert {slot} of {total}"),
        LayoutPreviewKind::Insert {
            slot,
            total,
            display: None,
        } => format!("Insert {slot} of {total}"),
        LayoutPreviewKind::Swap => "Windows swapped".into(),
        LayoutPreviewKind::Promote => "Moved to master".into(),
    }
}

impl<T: Copy> Overlay<T> {
    /// A new output has its own local transition. Never slide a landing
    /// cue across the empty or locked desktop between disjoint outputs.
    pub(crate) fn reset_before(&self, next: &LayoutPreview) -> bool {
        match (self.cue.as_ref().map(|p| p.kind), next.kind) {
            (
                Some(LayoutPreviewKind::Insert { display: old, .. }),
                LayoutPreviewKind::Insert { display: new, .. },
            ) => old != new,
            _ => true,
        }
    }

    pub(crate) fn set(&mut self, preview: LayoutPreview, now: Instant) {
        if preview.target.normalized().is_none() {
            self.clear();
            return;
        }
        self.flash = (!matches!(preview.kind, LayoutPreviewKind::Insert { .. })).then(|| {
            let duration = crate::config::CONFIG.load().animation_duration();
            (
                now,
                (duration + Duration::from_millis(150))
                    .clamp(Duration::from_millis(250), Duration::from_millis(750)),
            )
        });
        self.cue = Some(preview);
    }
    pub(crate) fn clear(&mut self) {
        self.cue = None;
        self.flash = None;
    }
    pub(crate) fn active(&self) -> bool {
        self.cue.is_some()
    }
    pub(crate) fn flashing(&self) -> bool {
        self.flash.is_some()
    }

    /// A keyboard swap has no pointer release. Keep its outline through
    /// the travel and ease it out once both windows reach their slots.
    pub(crate) fn flash_opacity(&self, now: Instant) -> Option<f32> {
        let (start, duration) = self.flash?;
        let progress = now.saturating_duration_since(start).as_secs_f32() / duration.as_secs_f32();
        let t = ((progress - 0.56) / 0.44).clamp(0., 1.);
        Some(1. - t * t * (3. - 2. * t))
    }

    pub(crate) fn release_badge(&mut self, mut delete: impl FnMut(T)) {
        if let Some(badge) = self.badge.take() {
            delete(badge.texture);
        }
    }

    pub(crate) fn refresh_badge(
        &mut self,
        mut upload: impl FnMut(&[u8], u32, u32) -> Option<T>,
        delete: impl FnMut(T),
    ) {
        let Some(cue) = self.cue.as_ref() else {
            self.release_badge(delete);
            return;
        };
        let kind = cue.kind;
        let budget = (cue.target.width - 24.).clamp(0., 400.) as u32;
        let theme = ui_theme::palette();
        let ink = theme.item_ink;
        let panel = theme.panel;
        let cfg = crate::config::CONFIG.load();
        let font = cfg.system_ui_font();
        if self.badge.as_ref().is_some_and(|b| {
            b.kind == kind
                && b.font == font
                && b.budget == budget
                && b.ink == ink
                && b.panel == panel
        }) {
            return;
        }
        self.release_badge(delete);
        if budget < 76 {
            return;
        }
        let size = crate::backend::compositor_font::ui_font_pixel_size(font).clamp(13., 32.);
        let mut text = caption(kind);
        if let LayoutPreviewKind::Insert { slot, total, .. } = kind
            && crate::backend::compositor_font::measure_ui_text_width(&text, font, size) + 18
                > budget
        {
            text = format!("{slot} / {total}");
        }
        let (pixels, w, h) = label::raster(&text, font, size, ink, panel, budget);
        if w > 0
            && h > 0
            && let Some(texture) = upload(&pixels, w, h)
        {
            self.badge = Some(Badge {
                kind,
                budget,
                font: font.to_owned(),
                ink,
                panel,
                texture,
                size: [w as f32, h as f32],
            });
        }
    }

    pub(crate) fn badge(&self, [x, y, w, h]: Rect) -> Option<(T, Rect)> {
        let badge = self.badge.as_ref()?;
        let [bw, bh] = badge.size;
        if !self.active() || bw + 12. > w || bh + 12. > h {
            return None;
        }
        // Leave the middle of a drop zone clear for the pointer. A fixed
        // offset avoids chasing the cursor as it crosses the caption.
        let lift = (bh + 20.).min((h - bh - 12.) * 0.25);
        Some((
            badge.texture,
            [
                (x + (w - bw) * 0.5).round(),
                (y + (h - bh) * 0.5 - lift).round(),
                bw,
                bh,
            ],
        ))
    }

    /// Neighbours get a quiet outline only. A second inset edge keeps the
    /// actual landing slot distinct on both bright and dark content.
    pub(crate) fn controls(
        &self,
        primary: Rect,
        color: [f32; 4],
        opacity: f32,
        radius: f32,
    ) -> impl Iterator<Item = Control> {
        let [r, g, b, a] = color.map(|v| v.clamp(0., 1.));
        let alpha = a * opacity.clamp(0., 1.);
        let edge = [
            (r * 1.5).min(1.),
            (g * 1.5).min(1.),
            (b * 1.5).min(1.),
            (alpha * 3.).min(1.),
        ];
        let radius = radius.max(0.);
        let flashing = self.flashing();
        let others = self
            .cue
            .iter()
            .flat_map(|cue| cue.peers.iter())
            .take(12)
            .filter_map(move |p| {
                let p = p.normalized()?;
                Some(Control {
                    rect: [p.x, p.y, p.width, p.height],
                    radius,
                    fill: [r, g, b, alpha * 0.1],
                    stroke: Some([edge[0], edge[1], edge[2], (alpha * 2.).min(1.)]),
                })
            });
        let [x, y, w, h] = primary;
        let main = Control {
            rect: primary,
            radius,
            fill: [r, g, b, if flashing { alpha * 0.2 } else { alpha }],
            stroke: Some(edge),
        };
        let inset = (w > 6. && h > 6.).then(|| Control {
            rect: [x + 1., y + 1., w - 2., h - 2.],
            radius: (radius - 1.).max(0.),
            fill: [0.; 4],
            stroke: Some(edge),
        });
        others.chain([main]).chain(inset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::api::CompositorRect;
    fn cue(kind: LayoutPreviewKind) -> LayoutPreview {
        LayoutPreview {
            kind,
            target: CompositorRect::new(-960., 5., 936., 612.),
            peers: vec![CompositorRect::new(-1600., 5., 600., 612.)],
        }
    }
    #[test]
    fn insertion_cache_survives_motion_then_retires_on_clear() {
        let mut overlay = Overlay::default();
        let mut plan = cue(LayoutPreviewKind::Insert {
            slot: 2,
            total: 3,
            display: Some(2),
        });
        let now = Instant::now();
        assert!(overlay.reset_before(&plan));
        overlay.set(plan.clone(), now);
        assert!(!overlay.reset_before(&plan));
        let next = cue(LayoutPreviewKind::Insert {
            slot: 2,
            total: 3,
            display: Some(1),
        });
        assert!(overlay.reset_before(&next));
        overlay.refresh_badge(|_, _, _| Some(42u32), |_| panic!());
        let (_, rect) = overlay.badge([-960., 5., 936., 612.]).unwrap();
        assert!(rect[0] >= -960. && rect[0] + rect[2] <= -24.);
        assert!(rect[1] >= 5. && rect[1] + rect[3] < 5. + 612. / 2. - 16.);
        assert!(overlay.badge([10., 4., 20., 20.]).is_none());
        plan.target.x += 10.;
        overlay.set(plan, now);
        overlay.refresh_badge(|_, _, _| panic!("unneeded upload"), |_| panic!());
        assert_eq!(overlay.flash_opacity(now + Duration::from_secs(30)), None);
        assert_eq!(
            overlay.controls(rect, [1., 0.7, 0.3, 0.3], 1., 9.).count(),
            3
        );
        overlay.clear();
        let mut removed = None;
        overlay.refresh_badge(|_, _, _| panic!(), |t| removed = Some(t));
        assert_eq!(removed, Some(42));
    }
    #[test]
    fn swap_feedback_expires_without_a_release_event() {
        let mut overlay = Overlay::<u32>::default();
        let now = Instant::now();
        overlay.set(cue(LayoutPreviewKind::Swap), now);
        assert_eq!(overlay.flash_opacity(now), Some(1.));
        assert_eq!(
            overlay.flash_opacity(now + Duration::from_secs(1)),
            Some(0.)
        );
        overlay.clear();
        assert!(!overlay.active() && !overlay.flashing());
    }
}
