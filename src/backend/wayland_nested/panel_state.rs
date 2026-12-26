//! Presentation state shared by the two windowed Wayland compositors. Input
//! uses only the geometry accepted after a successful host submission.
use crate::backend::api::{SystemUiButtonState, SystemUiHitTarget, SystemUiOverlay};
use crate::backend::compositor_common::{
    panel_scale::PanelSpace,
    system_ui_panel::{Hit, HitGeometry},
};

use std::sync::Arc;

#[derive(Default)]
pub(crate) struct PanelState {
    pub(crate) overlay: Option<Arc<SystemUiOverlay>>,
    pub(crate) hovered: Option<usize>,
    pub(crate) buttons: SystemUiButtonState,
    pub(crate) revision: u64,
    presented: Option<Presented>,
}

struct Presented {
    geometry: HitGeometry,
    space: Option<PanelSpace>,
    overlay: Arc<SystemUiOverlay>,
}

impl PanelState {
    pub(crate) fn set_overlay(&mut self, overlay: Option<SystemUiOverlay>) -> bool {
        if self.overlay.as_deref() == overlay.as_ref() {
            return false;
        }
        // Keyboard focus and selection can repaint without moving a control.
        // A new result set or scroll slice must wait for its own host submit.
        let same_layout =
            self.overlay
                .as_deref()
                .zip(overlay.as_ref())
                .is_some_and(|(old, next)| {
                    if old.locked
                        || next.locked
                        || old.items != next.items
                        || old.query != next.query
                        || old.selected.is_some() != next.selected.is_some()
                    {
                        return false;
                    }
                    let mut next = next.clone();
                    next.selected = old.selected;
                    next.preview_focus = old.preview_focus;
                    next.query_selected = old.query_selected;
                    old == &next
                });
        if !same_layout {
            self.presented = None;
            self.hovered = None;
            self.buttons = SystemUiButtonState::default();
        }
        self.overlay = overlay.map(Arc::new);
        self.revision = self.revision.wrapping_add(1);
        true
    }

    pub(crate) fn set_hover(&mut self, hovered: Option<usize>) -> bool {
        if self.hovered == hovered {
            return false;
        }
        self.hovered = hovered;
        self.revision = self.revision.wrapping_add(1);
        true
    }

    pub(crate) fn set_buttons(&mut self, buttons: SystemUiButtonState) -> bool {
        if self.buttons == buttons {
            return false;
        }
        self.buttons = buttons;
        self.revision = self.revision.wrapping_add(1);
        true
    }

    pub(crate) fn presented(&mut self, hit: Option<(u64, HitGeometry, Option<PanelSpace>)>) {
        let Some((revision, geometry, space)) = hit else {
            self.presented = None;
            return;
        };
        if revision != self.revision {
            return;
        }
        self.presented = self.overlay.clone().map(|overlay| Presented {
            geometry,
            space,
            overlay,
        });
    }

    pub(crate) fn has_preview_buttons(&self) -> bool {
        self.presented
            .as_ref()
            .is_some_and(|p| p.geometry.has_preview_buttons())
    }

    pub(crate) fn hit_test(&self, x: f64, y: f64) -> SystemUiHitTarget {
        let Some(frame) = &self.presented else {
            return SystemUiHitTarget::Unavailable;
        };
        let (x, y) = match frame.space {
            Some(space) => match space.hit_to_logical([x, y]) {
                Some([x, y]) => (x, y),
                None => return SystemUiHitTarget::Outside,
            },
            None => (x, y),
        };
        match frame.geometry.panel_hit(x, y, Some(&frame.overlay)) {
            Hit::Outside => SystemUiHitTarget::Outside,
            Hit::Panel => SystemUiHitTarget::Panel,
            Hit::Preview => SystemUiHitTarget::Preview,
            Hit::Item(row, x) => SystemUiHitTarget::Item(row, x),
            Hit::Query => SystemUiHitTarget::Query,
            Hit::SwitcherApp => SystemUiHitTarget::SwitcherApp,
            Hit::SwitcherGroup => SystemUiHitTarget::SwitcherGroup,
            Hit::SnapRatio(ratio) => SystemUiHitTarget::SnapRatio(ratio),
            Hit::Meeting(action) => SystemUiHitTarget::Meeting(action),
            Hit::MovePin(action) => SystemUiHitTarget::MovePin(action),
            Hit::QueryClear => SystemUiHitTarget::QueryClear,
            Hit::Prompt(action) => SystemUiHitTarget::Prompt(action),
            Hit::Calendar(action) => SystemUiHitTarget::Calendar(action),
            Hit::Timeline(id, action) => SystemUiHitTarget::Timeline(id, action),
            Hit::SearchScope(scope) => SystemUiHitTarget::SearchScope(scope),
            Hit::PreviewAction(action) => SystemUiHitTarget::PreviewAction(action),
            Hit::CopyClipboard(id, format) => SystemUiHitTarget::CopyClipboard(id, format),
            Hit::Notice(button) => SystemUiHitTarget::Notice(button),
            Hit::Scrollbar(t) => SystemUiHitTarget::Scrollbar(t),
        }
    }

    pub(crate) fn scroll_t(&self, y: f64) -> Option<f32> {
        let frame = self.presented.as_ref()?;
        frame
            .geometry
            .scroll_t_at(frame.space.map_or(y, |space| space.local_y(y)))
    }

    pub(crate) fn row_height(&self) -> Option<f64> {
        let frame = self.presented.as_ref()?;
        frame
            .geometry
            .row_height()
            .map(|height| height * frame.space.map_or(1., |s| f64::from(s.scale())))
    }
}

/// Match only this nested output. Host transforms affect framebuffer storage,
/// while panel content and pointer coordinates retain the same top-left space.
pub(crate) fn content_scale(
    viewport: crate::backend::api::SystemUiViewport,
    size: Option<(i32, i32)>,
    scale: f64,
) -> Option<f32> {
    let (width, height) = size?;
    (viewport.x == 0
        && viewport.y == 0
        && viewport.width == width
        && viewport.height == height
        && width > 0
        && height > 0
        && scale.is_finite()
        && scale > 1.
        && scale <= 4.)
        .then_some(scale as f32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::compositor_common::system_ui_panel::PanelContents;

    fn geometry() -> HitGeometry {
        HitGeometry::new(
            [10., 10., 300., 200.],
            &PanelContents {
                items: Some([30., 40.]),
                row_height: 20.,
                scroll_track: Some([280., 40., 12., 100.]),
                ..Default::default()
            },
            3,
        )
    }

    fn overlay() -> SystemUiOverlay {
        SystemUiOverlay {
            title: "Launcher".into(),
            items: vec!["One".into(), "Two".into(), "Three".into()],
            selected: Some(0),
            ..Default::default()
        }
    }

    #[test]
    fn nested_panel_hit_map_waits_for_successful_current_submission() {
        let mut panel = PanelState::default();
        panel.set_overlay(Some(overlay()));
        let revision = panel.revision;
        assert_eq!(panel.hit_test(50., 50.), SystemUiHitTarget::Unavailable);
        panel.presented(Some((revision, geometry(), None)));
        assert!(matches!(
            panel.hit_test(50., 50.),
            SystemUiHitTarget::Item(0, _)
        ));
        let mut next = overlay();
        next.items[0] = "Replacement".into();
        panel.set_overlay(Some(next));
        assert_eq!(panel.hit_test(50., 50.), SystemUiHitTarget::Unavailable);
        panel.presented(Some((revision, geometry(), None)));
        assert_eq!(panel.hit_test(50., 50.), SystemUiHitTarget::Unavailable);
        panel.presented(Some((panel.revision, geometry(), None)));
        assert!(matches!(
            panel.hit_test(50., 50.),
            SystemUiHitTarget::Item(0, _)
        ));
        panel.set_overlay(None);
        assert_eq!(panel.hit_test(50., 50.), SystemUiHitTarget::Unavailable);
    }

    #[test]
    fn nested_panel_repainting_focus_preserves_hit_geometry_but_lock_retires_it() {
        let mut panel = PanelState::default();
        panel.set_overlay(Some(overlay()));
        panel.presented(Some((panel.revision, geometry(), None)));
        panel.set_hover(Some(1));
        panel.set_buttons(SystemUiButtonState {
            hovered: Some(crate::backend::api::SystemUiButton::QueryClear),
            pressed: None,
        });
        let mut next = overlay();
        next.selected = Some(2);
        panel.set_overlay(Some(next.clone()));
        assert!(matches!(
            panel.hit_test(50., 50.),
            SystemUiHitTarget::Item(0, _)
        ));
        next.locked = true;
        panel.set_overlay(Some(next));
        assert_eq!(panel.hit_test(50., 50.), SystemUiHitTarget::Unavailable);
        assert_eq!(panel.hovered, None);
        assert_eq!(panel.buttons, SystemUiButtonState::default());
    }

    #[test]
    fn nested_panel_scaled_pointer_scroll_and_rows_use_the_submitted_space() {
        let mut panel = PanelState::default();
        panel.set_overlay(Some(overlay()));
        let space = PanelSpace::new([-800., 100., 800., 600.], 2.).unwrap();
        panel.presented(Some((panel.revision, geometry(), Some(space))));
        assert!(matches!(
            panel.hit_test(-700., 200.),
            SystemUiHitTarget::Item(0, _)
        ));
        assert_eq!(panel.hit_test(0., 200.), SystemUiHitTarget::Outside);
        assert_eq!(panel.scroll_t(180.), Some(0.));
        assert_eq!(panel.scroll_t(380.), Some(1.));
        assert_eq!(panel.row_height(), Some(40.));
        panel.presented(None);
        assert_eq!(panel.scroll_t(180.), None);
    }

    #[test]
    fn nested_panel_scale_rejects_other_outputs_and_invalid_scales() {
        let viewport = crate::backend::api::SystemUiViewport {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        };
        assert_eq!(content_scale(viewport, Some((800, 600)), 1.25), Some(1.25));
        for scale in [0., 1., 5., f64::NAN] {
            assert_eq!(content_scale(viewport, Some((800, 600)), scale), None);
        }
        assert_eq!(content_scale(viewport, Some((801, 600)), 2.), None);
        assert_eq!(
            content_scale(
                crate::backend::api::SystemUiViewport {
                    x: -800,
                    ..viewport
                },
                Some((800, 600)),
                2.
            ),
            None
        );
    }
}
