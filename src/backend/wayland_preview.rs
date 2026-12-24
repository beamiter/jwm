//! Windowed Wayland Dock previews use retained real client surface trees and
//! the same inward placement as the hardware compositor.
use crate::backend::wayland::shape::{
    Mask,
    nested::{WindowElement, WindowTree},
};
use crate::backend::{
    api::CompositorRect, common_define::WindowId, wayland::state::JwmWaylandState,
};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::{
    backend::renderer::{
        element::{
            AsRenderElements,
            utils::{Relocate, RelocateRenderElement, RescaleRenderElement},
        },
        gles::GlesRenderer,
    },
    utils::{Logical, Physical, Point},
};

pub(crate) type PreviewElement = RelocateRenderElement<RescaleRenderElement<WindowElement>>;
#[derive(Clone, Copy)]
pub(crate) struct Preview {
    pub window: WindowId,
    pub anchor: CompositorRect,
    pub deadline: std::time::Instant,
}

pub(crate) fn render(
    renderer: &mut GlesRenderer,
    state: &JwmWaylandState,
    preview: Preview,
    width: i32,
    height: i32,
    edge: xbar_core::BarEdge,
) -> Option<(Vec<PreviewElement>, WlSurface)> {
    let surface = state.surface_for_window(preview.window)?;
    let bounds = smithay::desktop::utils::bbox_from_surface_tree(
        &surface,
        Point::<i32, Logical>::from((0, 0)),
    );
    let target = crate::backend::compositor_common::genie::preview_rect_at_edge(
        preview.anchor,
        bounds.size.w as f32,
        bounds.size.h as f32,
        CompositorRect {
            x: 0.0,
            y: 0.0,
            width: width as f32,
            height: height as f32,
        },
        1.0,
        edge,
    )?;
    render_surface(
        renderer,
        surface,
        bounds,
        target,
        state.bounding_shape(preview.window),
    )
}

/// Reuse retained surface elements for each read-only group cell.
pub(crate) fn render_at(
    renderer: &mut GlesRenderer,
    state: &JwmWaylandState,
    window: WindowId,
    target: CompositorRect,
) -> Option<(Vec<PreviewElement>, WlSurface)> {
    let surface = state.surface_for_window(window)?;
    let bounds = smithay::desktop::utils::bbox_from_surface_tree(
        &surface,
        Point::<i32, Logical>::from((0, 0)),
    );
    render_surface(
        renderer,
        surface,
        bounds,
        target,
        state.bounding_shape(window),
    )
}

fn render_surface(
    renderer: &mut GlesRenderer,
    surface: WlSurface,
    bounds: smithay::utils::Rectangle<i32, Logical>,
    target: CompositorRect,
    mask: Option<&Mask>,
) -> Option<(Vec<PreviewElement>, WlSurface)> {
    if bounds.size.w <= 0 || bounds.size.h <= 0 {
        return None;
    }
    let [x, y, w, h] = crate::backend::compositor_common::system_ui_panel::letterbox(
        [target.x, target.y, target.width, target.height],
        bounds.size.w as f32,
        bounds.size.h as f32,
    )?;
    let target = CompositorRect::new(x, y, w, h);
    let fit = f64::from(target.width) / f64::from(bounds.size.w.max(1));
    let offset = Point::<i32, Physical>::from((
        (f64::from(target.x) - f64::from(bounds.loc.x) * fit).round() as i32,
        (f64::from(target.y) - f64::from(bounds.loc.y) * fit).round() as i32,
    ));
    let tree = WindowTree {
        root: &surface,
        mask,
    };
    let elements: Vec<WindowElement> = AsRenderElements::<GlesRenderer>::render_elements(
        &tree,
        renderer,
        (0, 0).into(),
        1.0.into(),
        1.0,
    );
    Some((
        elements
            .into_iter()
            .map(|element| {
                RelocateRenderElement::from_element(
                    RescaleRenderElement::from_element(element, (0, 0).into(), fit),
                    offset,
                    Relocate::Relative,
                )
            })
            .collect(),
        surface,
    ))
}

/// Cached titles follow the same configured font and palette as shell panels.
#[derive(Default)]
pub(crate) struct GroupTitles {
    font: String,
    ink: [u8; 4],
    entries: Vec<Title>,
}
struct Title {
    text: String,
    width: u32,
    buffer: Option<(
        smithay::backend::renderer::element::memory::MemoryRenderBuffer,
        u32,
        u32,
    )>,
}

pub(crate) fn group_label_height() -> f32 {
    let config = crate::config::CONFIG.load();
    let font = config.system_ui_font();
    let px = crate::backend::compositor_font::ui_font_pixel_size(font).clamp(14., 32.);
    crate::backend::compositor_font::ui_line_height(font, px).ceil() + 8.
}

impl GroupTitles {
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }
    pub(crate) fn render(
        &mut self,
        renderer: &mut GlesRenderer,
        group: &crate::backend::api::DockGroupPreview,
        cards: &[[f32; 4]],
    ) -> Vec<
        smithay::backend::renderer::element::memory::MemoryRenderBufferRenderElement<GlesRenderer>,
    > {
        use smithay::backend::renderer::element::{
            Kind,
            memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
        };
        let config = crate::config::CONFIG.load();
        let font = config.system_ui_font();
        let px = crate::backend::compositor_font::ui_font_pixel_size(font).clamp(14., 32.);
        let ink = crate::backend::compositor_common::ui_theme::palette().panel_title_ink;
        let changed = self.font != font || self.ink != ink;
        if changed {
            self.font = font.into();
            self.ink = ink;
            self.entries.clear();
        }
        self.entries.truncate(group.windows.len());
        for (i, (item, card)) in group.windows.iter().zip(cards).enumerate() {
            let width = (card[2] - 12.).max(0.).floor() as u32;
            let stale = self
                .entries
                .get(i)
                .is_none_or(|old| old.text != item.title || old.width != width);
            if stale {
                let text =
                    crate::backend::compositor_font::fit_ui_text(&item.title, font, px, width);
                let (mut pixels, w, h) =
                    crate::backend::compositor_font::render_ui_rows(&text, font, px, 1., ink, 0.);
                let buffer = if w == 0 || h == 0 || w > width {
                    None
                } else {
                    crate::backend::compositor_common::dock_group::premultiply(&mut pixels);
                    Some((
                        MemoryRenderBuffer::from_slice(
                            &pixels,
                            smithay::backend::allocator::Fourcc::Abgr8888,
                            (w as i32, h as i32),
                            1,
                            smithay::utils::Transform::Normal,
                            None,
                        ),
                        w,
                        h,
                    ))
                };
                let entry = Title {
                    text: item.title.clone(),
                    width,
                    buffer,
                };
                if i == self.entries.len() {
                    self.entries.push(entry);
                } else {
                    self.entries[i] = entry;
                }
            }
        }
        let label = group_label_height();
        self.entries
            .iter()
            .zip(cards)
            .filter_map(|(entry, card)| {
                let (buffer, _, h) = entry.buffer.as_ref()?;
                if *h as f32 > label || card[3] < label + 16. {
                    return None;
                }
                MemoryRenderBufferRenderElement::from_buffer(
                    renderer,
                    Point::<f64, Physical>::from((
                        f64::from(card[0] + 6.),
                        f64::from(card[1] + card[3] - label),
                    )),
                    buffer,
                    Some(1.),
                    None,
                    None,
                    Kind::Unspecified,
                )
                .ok()
            })
            .collect()
    }
}

/// Local nested hosts cannot present a group belonging to another output.
pub(crate) fn group_fits_output(output: CompositorRect, size: (i32, i32)) -> bool {
    [output.x, output.y, output.width, output.height]
        .iter()
        .all(|v| v.is_finite())
        && output.x >= 0.
        && output.y >= 0.
        && output.width > 0.
        && output.height > 0.
        && output.x + output.width <= size.0 as f32
        && output.y + output.height <= size.1 as f32
}
#[cfg(test)]
mod group_tests {
    use super::*;
    #[test]
    fn foreign_and_partial_viewports_do_not_reach_the_scene() {
        assert!(group_fits_output(
            CompositorRect::new(0., 0., 1280., 800.),
            (1280, 800)
        ));
        assert!(group_fits_output(
            CompositorRect::new(20., 30., 800., 600.),
            (1280, 800)
        ));
        for rect in [
            CompositorRect::new(-100., 0., 800., 600.),
            CompositorRect::new(1000., 0., 800., 600.),
            CompositorRect::new(0., 700., 800., 600.),
            CompositorRect::new(f32::NAN, 0., 800., 600.),
            CompositorRect::new(0., 0., 0., 600.),
        ] {
            assert!(!group_fits_output(rect, (1280, 800)));
        }
    }
}
