//! Live contents for workspace, window switcher and Exposé previews.
//! Only geometry and IDs survive between frames. Each frame resolves them against the desktop already drawn below
//! the panel. This also leaves frame callbacks and input with the real client.
use super::{Builder, JwmWaylandState, NestedElement, exiting};
use crate::backend::{
    api::TagsGrid,
    common_define::WindowId,
    compositor_common::{
        layout_strip::{self, Rect},
        tags_grid,
    },
};
use smithay::{
    backend::renderer::{
        element::utils::{
            ConstrainAlign, ConstrainScaleBehavior, CropRenderElement, constrain_as_render_elements,
        },
        gles::GlesRenderer,
    },
    desktop::utils::bbox_from_surface_tree,
    reexports::wayland_server::Resource,
    utils::{Physical, Rectangle},
};

pub(super) type Thumbnail = CropRenderElement<crate::backend::wayland::preview::PreviewElement>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Workspace,
    Window,
    Minimized,
}

impl Source {
    fn accepts(self, mapped: bool, visible: bool) -> bool {
        // Only a validated minimized card can use a retained surface tree.
        // A parked or replaced workspace client never enters this branch.
        match self {
            // Minimizing can park a still-mapped toplevel outside the output.
            // It may also unmap a client whose last buffer is still available.
            Self::Minimized => !visible,
            Self::Workspace | Self::Window => mapped && visible,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Tile {
    window: WindowId,
    rect: Rect,
    alpha: f32,
    source: Source,
}

impl Tile {
    pub(super) fn overview(window: WindowId, rect: Rect) -> Self {
        Self {
            window,
            rect,
            alpha: 1.,
            source: Source::Window,
        }
    }

    pub(super) fn switcher(window: WindowId, rect: Rect, scale: f32, minimized: bool) -> Self {
        Self {
            window,
            rect: rect.map(|v| v * scale),
            alpha: 1.,
            source: if minimized {
                Source::Minimized
            } else {
                Source::Window
            },
        }
    }
}

/// Smithay consumes elements front to back. The WM stores each workspace's
/// windows in painter's order, so the final outline is the first thumbnail.
pub(super) fn tiles(grid: &TagsGrid, geo: &tags_grid::TagsGridGeometry) -> Vec<Tile> {
    let mut out = Vec::new();
    if let Some((_, Some(rect))) = tags_grid::drag_frames(grid, geo)
        && let Some(window) = tags_grid::drag_preview(grid)
    {
        out.push(Tile {
            window,
            rect,
            alpha: 0.76,
            source: Source::Workspace,
        });
    }
    for (index, cell) in geo.cells.iter().enumerate().rev() {
        let Some(content) = grid.cells.get(index).filter(|c| c.active) else {
            continue;
        };
        let Some(live) = grid.live_for_cell(index) else {
            continue;
        };
        let (_, frame) = tags_grid::presented_cell(cell, grid.highlights(index));
        for (outline, (window, norm)) in content.windows.iter().zip(&live.windows).rev() {
            if outline != norm
                || !norm.iter().all(|v| v.is_finite())
                || norm[2] <= 0.
                || norm[3] <= 0.
            {
                continue;
            }
            out.push(Tile {
                window: *window,
                rect: layout_strip::window_rect(frame, *norm),
                alpha: 1.,
                source: Source::Workspace,
            });
        }
    }
    out
}

fn target([x, y, w, h]: Rect, [ox, oy]: [f32; 2]) -> Option<Rectangle<i32, Physical>> {
    let [x0, y0, x1, y1] = [x + ox, y + oy, x + ox + w, y + oy + h].map(|v| v.round() as i32);
    let width = x1.saturating_sub(x0);
    let height = y1.saturating_sub(y0);
    (width > 0 && height > 0).then(|| Rectangle::new((x0, y0).into(), (width, height).into()))
}

pub(super) fn append(
    builder: &mut Builder<'_>,
    clients: &JwmWaylandState,
    tiles: &[Tile],
    origin: [f32; 2],
    alpha: f32,
) {
    if clients.session_locked {
        return;
    }
    for tile in tiles {
        let window = tile.window;
        if clients.layer_surfaces.contains_key(&window) || exiting(clients, window) {
            continue;
        }
        let Some(surface) = clients.surface_for_window(window) else {
            continue;
        };
        // Parked surfaces may still have buffers. They are never eligible
        // just because the last policy snapshot listed a live window.
        if !tile.source.accepts(
            clients.mapped_windows.contains(&window),
            builder.frame.visible.contains(&surface.downgrade()),
        ) {
            continue;
        }
        let Some(rect) = target(tile.rect, origin) else {
            continue;
        };
        let bounds = clients
            .surface_window_geometry_rect(&surface)
            .unwrap_or_else(|| bbox_from_surface_tree(&surface, (0, 0)))
            .to_physical_precise_round(builder.scale);
        if bounds.is_empty() {
            continue;
        }
        let tree = crate::backend::wayland::shape::nested::WindowTree {
            root: &surface,
            mask: clients.bounding_shape(window),
        };
        let previews = constrain_as_render_elements::<GlesRenderer, _, Thumbnail, _, _>(
            &tree,
            builder.renderer,
            rect.loc - bounds.loc,
            alpha * tile.alpha,
            rect,
            bounds,
            if tile.source != Source::Workspace {
                ConstrainScaleBehavior::Fit
            } else {
                ConstrainScaleBehavior::Stretch
            },
            ConstrainAlign::CENTER,
            builder.scale,
        );
        builder
            .frame
            .elements
            .extend(previews.map(NestedElement::Workspace));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::api::{LiveTagsCell, TagsGridCell, TagsGridDrag};

    #[test]
    fn minimized_cards_are_the_only_consumers_of_unmapped_surfaces() {
        assert!(Source::Minimized.accepts(false, false));
        assert!(Source::Minimized.accepts(true, false));
        assert!(!Source::Minimized.accepts(true, true));
        for kind in [Source::Workspace, Source::Window] {
            assert!(!kind.accepts(false, false));
            assert!(!kind.accepts(true, false));
            assert!(kind.accepts(true, true));
        }
    }

    fn example() -> TagsGrid {
        let a = [0., 0., 0.6, 1.];
        let b = [0.3, 0.1, 0.6, 0.8];
        TagsGrid {
            cells: vec![
                TagsGridCell {
                    active: true,
                    windows: vec![a, b],
                    ..Default::default()
                },
                TagsGridCell {
                    tag_index: 1,
                    ..Default::default()
                },
            ],
            cols: 2,
            selected: 1,
            live: Some(LiveTagsCell {
                cell: 0,
                windows: vec![(WindowId::from_raw(1), a), (WindowId::from_raw(2), b)],
            }),
            drag: Some(TagsGridDrag {
                source: 0,
                outline: 0,
                target: Some(1),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn transfer_preview_is_first_and_live_order_agrees_with_hit_testing() {
        let grid = example();
        let geometry = tags_grid::grid_geometry([0., 0., 1280., 800.], 2, 2);
        let tiles = tiles(&grid, &geometry);
        assert_eq!(
            tiles
                .iter()
                .map(|tile| tile.window.raw())
                .collect::<Vec<_>>(),
            [1, 2, 1]
        );
        let (source, destination) = tags_grid::drag_frames(&grid, &geometry).unwrap();
        assert_eq!(tiles[0].rect, destination.unwrap());
        assert_eq!(tiles[2].rect, source);
        assert!(tiles[0].alpha < 1. && tiles[2].alpha == 1.);
        let (_, frame) = tags_grid::presented_cell(&geometry.cells[0], false);
        let [x, y, w, h] = frame;
        assert_eq!(
            tags_grid::frame_window_at(frame, &grid.cells[0].windows, x + w * 0.5, y + h * 0.5),
            Some(1)
        );
    }

    #[test]
    fn missing_stale_and_parked_sources_cannot_supply_pixels() {
        let mut grid = example();
        let geometry = tags_grid::grid_geometry([0., 0., 720., 480.], 2, 2);
        grid.cells[0].active = false;
        assert!(tiles(&grid, &geometry).is_empty());
        grid.cells[0].active = true;
        grid.cells[0].windows[0][2] = 0.45;
        let plan = tiles(&grid, &geometry);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].window.raw(), 2);
        grid.live = None;
        assert!(tiles(&grid, &geometry).is_empty());
    }

    #[test]
    fn fractional_boundaries_match_without_crossing_cell_edges() {
        let a = target([0., 2., 31.5, 30.], [-100., 0.]).unwrap();
        let b = target([31.5, 2., 22., 30.], [-100., 0.]).unwrap();
        assert_eq!(a.loc.x + a.size.w, b.loc.x);
        assert!(target([1., 1., 0., 1.], [0., 0.]).is_none());
    }
}
