//! The official desktop header has three deliberate zones. It reuses semantic
//! controls and hit targets, while the generic layouts remain untouched.
use super::*;

impl<M: TextMeasurer> LayoutPass<'_, M> {
    pub(super) fn build_desktop_header(
        &self,
        view: BarView<'_>,
        viewport: Size,
        interaction: &InteractionState,
    ) -> Scene {
        let projected = PresentationProjector::project(view, self.config);
        let viewport = viewport.normalized();
        let axis = BarAxis::new(self.config.edge, viewport, self.config.bar_height);
        let bar = axis.bounds;
        let mut palette = Palette::for_theme(projected.theme);
        let shell =
            crate::shell_palette::ShellPalette::for_dark(projected.theme == ThemeMode::Dark);
        let button = shell.button(false, crate::components::Interaction::Rest);
        palette.pill = Rgba::from_color(button.top);
        palette.hovered = Rgba::from_color(shell.hover);
        palette.background =
            Rgba::from_color([shell.panel[0], shell.panel[1], shell.panel[2], 1.0]);
        let mut scene = Scene {
            viewport,
            clip: Rect::from_size(viewport),
            nodes: Vec::new(),
            hits: Vec::new(),
        };
        if bar.is_empty() {
            return scene;
        }
        scene.nodes.push(SceneNode::Background {
            id: NodeId::Background,
            bounds: bar,
            fill: palette.background,
        });
        let padding = finite_non_negative(self.config.horizontal_padding)
            .min((bar.width - 32.0).max(0.0) * 0.5);
        let gap = finite_non_negative(self.config.item_gap).min(12.0);
        let cross_pad = finite_non_negative(self.config.vertical_padding)
            .min((bar.height - 18.0).max(0.0) * 0.5);
        let y = bar.y + cross_pad;
        let height = (bar.height - 2.0 * cross_pad).max(1.0);
        let start = bar.x + padding;
        let end = bar.right() - padding;
        let available = (end - start).max(0.0);
        if available < 32.0 {
            return scene;
        }

        // Reserve the strip before measuring changing status values. On small
        // outputs give up title / lower priority readings before hiding tags.
        let tag_count = projected.tags.len() as f32;
        let strip = tag_count * self.minimum_target_extent() + (tag_count - 1.0).max(0.0) * gap;
        let launcher_space = if available >= 480.0 {
            height.clamp(32.0, 40.0) + gap
        } else {
            0.0
        };
        let status_budget =
            (available * 0.49).min((available - launcher_space - strip - gap).max(0.0));
        let mut status_used = 0.0;
        let mut status_cells = Vec::new();
        for id in [
            NodeId::Clock,
            NodeId::Battery,
            NodeId::Audio,
            NodeId::Cpu,
            NodeId::Memory,
            NodeId::Network,
        ] {
            let Some(control) = projected
                .status
                .iter()
                .find(|control| control.id == id)
                .cloned()
            else {
                continue;
            };
            let compact = id == NodeId::Clock && available < 1400.0;
            let width = if id == NodeId::Network {
                190.0
            } else {
                self.control_extent(&control, compact)
            };
            let width = width.max(42.0);
            let consumed = width + if status_cells.is_empty() { 0.0 } else { gap };
            if status_used + consumed > status_budget {
                continue;
            }
            status_used += consumed;
            status_cells.push((control, width, compact));
        }
        let mut trailing = end;
        let mut flat_palette = palette;
        flat_palette.pill = Rgba::new(1.0, 1.0, 1.0, 0.0);
        status_cells.sort_by_key(|(control, _, _)| match control.id {
            NodeId::Clock => 0,
            NodeId::Battery => 1,
            NodeId::Audio => 2,
            NodeId::Network => 3,
            NodeId::Memory => 4,
            _ => 5,
        });
        for (control, width, compact) in status_cells {
            trailing -= width;
            let mut spec = self.pill_spec(control, compact);
            // The generic network layout reserves enormous worst-case units.
            // This fixed slot uses the full semantic rate text and ellipsis.
            if spec.id == NodeId::Network {
                spec.network = None;
            }
            self.push_pill(
                &mut scene,
                Rect::new(trailing, y, width, height),
                spec,
                interaction,
                flat_palette,
                Some(bar),
            );
            trailing -= gap;
        }

        let mut leading = start;
        if let Some(launcher) = projected
            .status
            .iter()
            .find(|control| matches!(control.id, NodeId::ShellHub(_)))
            .cloned()
            .filter(|_| available >= 480.0)
        {
            let width = height.clamp(32.0, 40.0);
            if width + gap <= available - status_used {
                let mut spec = self.pill_spec(launcher, true);
                spec.text = "▦".to_owned();
                spec.lines.clear();
                self.push_pill(
                    &mut scene,
                    Rect::new(leading, y, width, height),
                    spec,
                    interaction,
                    palette,
                    Some(bar),
                );
                leading += width + gap;
            }
        }
        let tag_palette = TagPalette::for_wallpaper(
            projected.theme,
            view.wallpaper_luminance,
            self.config.tag_contrast,
        )
        .for_header();
        let tag_budget = (available * 0.40)
            .max(strip)
            .min((trailing - leading).max(0.0));
        leading = self.push_workspace_group(
            &mut scene,
            projected.tags,
            tag_budget,
            leading,
            ControlGroupContext {
                axis,
                cross: y,
                cross_size: height,
                gap,
                interaction,
                palette,
                active_tag: view.active_tag,
            },
            tag_palette,
        );
        if trailing - leading >= 80.0 {
            let title_bounds = Rect::new(
                leading + gap,
                y,
                (trailing - leading - gap * 2.0).max(0.0),
                height,
            );
            let mut title_palette = palette;
            title_palette.muted_text = palette.text;
            self.push_client_title(
                &mut scene,
                title_bounds,
                projected
                    .client_name
                    .as_ref()
                    .map_or("JWM Desktop", |title| title.value.as_ref()),
                projected
                    .client_name
                    .as_ref()
                    .and(projected.client_icon.as_ref()),
                title_palette,
            );
        }
        scene
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Metrics;
    impl TextMeasurer for Metrics {
        fn measure(&self, text: &str, size: f32) -> Size {
            // Symbol glyphs can occupy a full em even when Latin text is narrow.
            Size::new(
                if text == "▦" {
                    size * 1.2
                } else {
                    text.chars().count() as f32 * size * 0.55
                },
                size,
            )
        }
    }
    #[test]
    fn small_header_keeps_the_launcher_glyph_inside_its_pill() {
        let model = crate::model::BarModel::default();
        let config = PresentationConfig {
            desktop_header: true,
            font_size: 12.0,
            pill_horizontal_padding: 12.0,
            vertical_padding: 7.0,
            ..Default::default()
        };
        let scene = build_scene(
            &config,
            &Metrics,
            model.view(),
            Size::new(1280.0, 42.0),
            &InteractionState::default(),
        );
        assert!(
            scene
                .nodes
                .iter()
                .any(|node| matches!(node,SceneNode::Text{text,..} if text=="▦"))
        );
    }
    #[test]
    fn header_shows_all_eligible_workspace_pills_center_title_and_no_second_dock() {
        let mut model = crate::model::BarModel::default();
        let mut config = PresentationConfig {
            desktop_header: true,
            ..PresentationConfig::default()
        };
        config.labels.cpu = "CPU".into();
        config.labels.memory = "MEM".into();
        let update = crate::model::WmSnapshot {
            client_name: "Focused application".into(),
            tags: vec![
                crate::model::TagState {
                    occupied: true,
                    ..Default::default()
                };
                9
            ],
            ..Default::default()
        };
        model
            .update(crate::model::BarEvent::WindowManager(update))
            .unwrap();
        let scene = build_scene(
            &config,
            &Metrics,
            model.view(),
            Size::new(1672.0, 50.0),
            &InteractionState::default(),
        );
        assert_eq!(
            scene
                .hits
                .iter()
                .filter(|hit| matches!(hit.id, NodeId::Tag(_)))
                .count(),
            9
        );
        assert!(
            !scene
                .hits
                .iter()
                .any(|hit| hit.id == NodeId::WorkspaceOverflow)
        );
        assert!(scene.nodes.iter().any(|node| node.id() == NodeId::Client));
        assert!(!scene.nodes.iter().any(|node| matches!(
            node.id(),
            NodeId::DockShelf | NodeId::MinimizedWindow(_) | NodeId::LayoutButton | NodeId::Media
        )));
        for (i, a) in scene.hits.iter().enumerate() {
            for b in scene.hits.iter().skip(i + 1) {
                assert!(a.bounds.intersection(b.bounds).is_none());
            }
        }
    }
    #[test]
    fn empty_header_tags_are_translucent_and_keep_their_targets_when_filled() {
        let mut config = PresentationConfig::default();
        config.apply_desktop_header_profile();
        for width in [480.0, 640.0, 800.0, 1280.0, 1920.0] {
            let mut model = crate::BarModel::default();
            let mut tags = vec![crate::TagState::default(); 9];
            tags[4].selected = true;
            let mut original = Vec::new();
            for occupied in [false, true] {
                tags[7].occupied = occupied;
                model
                    .update(crate::BarEvent::WindowManager(crate::WmSnapshot {
                        tags: tags.clone(),
                        ..Default::default()
                    }))
                    .unwrap();
                let scene = build_scene(
                    &config,
                    &Metrics,
                    model.view(),
                    Size::new(width, 38.0),
                    &InteractionState::default(),
                );
                let targets: Vec<_> = scene
                    .hits
                    .iter()
                    .filter_map(|hit| {
                        let NodeId::Tag(tag) = hit.id else {
                            return None;
                        };
                        assert_eq!(hit.primary, Some(UserAction::ViewTag(tag)));
                        assert_eq!(hit.secondary, Some(UserAction::ToggleTag(tag)));
                        Some((tag.index(), hit.bounds))
                    })
                    .collect();
                assert_eq!(
                    targets.iter().map(|t| t.0).collect::<Vec<_>>(),
                    (0..9).collect::<Vec<_>>()
                );
                if occupied {
                    assert_eq!(targets, original);
                } else {
                    original = targets;
                }
                for (i, a) in scene.hits.iter().enumerate() {
                    assert!(
                        scene.hits[i + 1..]
                            .iter()
                            .all(|b| a.bounds.intersection(b.bounds).is_none())
                    );
                }
                let id = NodeId::Tag(TagId::new(7).unwrap());
                assert!(scene.nodes_for(id).any(|node| matches!(node,
                    SceneNode::RoundedRect {fill, stroke, ..} if
                        if occupied { fill.alpha > 0.8 } else { fill.alpha < 0.5 && stroke.is_some() }
                )));
            }
        }
    }

    #[test]
    fn active_workspace_survives_narrow_header_and_hidden_tags_stay_reachable() {
        let mut model = crate::model::BarModel::default();
        let active = TagId::new(8).unwrap();
        let mut tags = vec![
            crate::model::TagState {
                occupied: true,
                ..Default::default()
            };
            9
        ];
        tags[8].selected = true;
        model
            .update(crate::model::BarEvent::WindowManager(
                crate::model::WmSnapshot {
                    tags,
                    ..Default::default()
                },
            ))
            .unwrap();
        let config = PresentationConfig {
            desktop_header: true,
            ..PresentationConfig::default()
        };
        let scene = build_scene(
            &config,
            &Metrics,
            model.view(),
            Size::new(310.0, 50.0),
            &InteractionState::default(),
        );
        assert!(scene.hits.iter().any(|hit| hit.id == NodeId::Tag(active)));
        assert!(
            scene
                .hits
                .iter()
                .any(|hit| hit.id == NodeId::WorkspaceOverflow && hit.scroll_down.is_some())
        );
        for hit in scene.hits {
            assert!(hit.bounds.x >= 0.0 && hit.bounds.right() <= 310.0);
        }
    }
    #[test]
    fn overflow_can_visit_every_hidden_workspace_instead_of_toggling_two() {
        let mut model = crate::model::BarModel::default();
        let config = PresentationConfig {
            desktop_header: true,
            ..Default::default()
        };
        let mut active = 0;
        let mut seen = std::collections::HashSet::new();
        for _ in 0..12 {
            let mut tags = vec![
                crate::model::TagState {
                    occupied: true,
                    ..Default::default()
                };
                9
            ];
            tags[active].selected = true;
            model
                .update(crate::model::BarEvent::WindowManager(
                    crate::model::WmSnapshot {
                        tags,
                        ..Default::default()
                    },
                ))
                .unwrap();
            let scene = build_scene(
                &config,
                &Metrics,
                model.view(),
                Size::new(310.0, 50.0),
                &InteractionState::default(),
            );
            let action = scene
                .hits
                .iter()
                .find(|hit| hit.id == NodeId::WorkspaceOverflow)
                .unwrap()
                .primary
                .unwrap();
            let tag = match action {
                UserAction::ViewTag(tag) | UserAction::ViewTagOn { tag, .. } => tag,
                _ => panic!("overflow must navigate workspaces"),
            };
            active = tag.index();
            seen.insert(active);
        }
        assert!((0..9).all(|index| seen.contains(&index)), "{seen:?}");
    }
}
