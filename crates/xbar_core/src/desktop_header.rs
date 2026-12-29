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

        // Let decorative gaps yield before displacing a numbered workspace
        // or the compact time. Keep a visible seam between adjacent targets.
        let tag_count = projected.tags.len() as f32;
        let clock_width = projected
            .status
            .iter()
            .find(|control| control.id == NodeId::Clock)
            .map_or(0.0, |control| self.control_extent(control, true));
        let targets = tag_count * self.minimum_target_extent().ceil();
        let gap_limit = ((available - targets - clock_width) / tag_count.max(1.0)).floor();
        let gap = finite_non_negative(self.config.item_gap).min(gap_limit.clamp(2.0, 12.0));
        let strip = targets + (tag_count - 1.0).max(0.0) * gap;
        let launcher_width = height.clamp(32.0, 40.0);
        let launcher = projected
            .status
            .iter()
            .find(|control| matches!(control.id, NodeId::ShellHub(_)))
            .filter(|_| {
                available >= 480.0 && available >= strip + launcher_width + clock_width + 2.0 * gap
            });
        let launcher_space = launcher.map_or(0.0, |_| launcher_width + gap);
        let room = (available - launcher_space - strip - gap).max(0.0);
        // The usual half-width budget can grow into unused centre space
        // when a complete pair of rate columns fits alongside a readable title.
        let status_budget = (available * 0.49).max(room - 160.0).min(room);

        // First fit the compact controls, keeping their bindings and level
        // indicators. Spend leftover space on readings, with fixed slots for
        // mute, charging and rate changes, independent of live digit widths.
        let mut remaining = status_budget + gap;
        let mut status_cells = Vec::with_capacity(6);
        for id in [
            NodeId::Clock,
            NodeId::Battery,
            NodeId::Audio,
            NodeId::Cpu,
            NodeId::Memory,
            NodeId::Network,
        ] {
            let Some(control) = projected.status.iter().find(|control| control.id == id) else {
                continue;
            };
            let width = if id == NodeId::Clock {
                clock_width
            } else {
                self.control_extent(control, true)
            };
            if width + gap <= remaining {
                remaining -= width + gap;
                status_cells.push((control, width, true));
            }
        }
        // Keep a usable slot for the title or a hovered reading before
        // expanding any one cell. Details also work with client names off.
        const MIN_TITLE: f32 = 80.0;
        let spare = room - status_budget + remaining;
        let title_reserve = if spare >= MIN_TITLE + gap {
            MIN_TITLE + gap
        } else {
            0.0
        };
        remaining = remaining.min(spare - title_reserve);
        for (control, width, compact) in &mut status_cells {
            if control.id == NodeId::Clock && available < 1400.0 {
                continue;
            }
            let full = self.control_extent(control, false);
            if full - *width <= remaining {
                remaining -= full - *width;
                *width = full;
                *compact = false;
            }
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
        let mut detail = None;
        for (control, width, compact) in status_cells {
            trailing -= width;
            // A compact reading can borrow the non-interactive title slot.
            // No control moves under the pointer, even during a held click.
            if compact && interaction.hovered() == Some(control.id) && !control.value.is_empty() {
                let text = control.text();
                if text != control.compact_value() {
                    detail = Some(text);
                }
            }
            self.push_pill(
                &mut scene,
                Rect::new(trailing, y, width, height),
                self.pill_spec(control.clone(), compact),
                interaction,
                if control.id == NodeId::Clock {
                    palette
                } else {
                    flat_palette
                },
                Some(bar),
            );
            trailing -= gap;
        }

        let mut leading = start;
        if let Some(launcher) = launcher {
            let mut spec = self.pill_spec(launcher.clone(), true);
            if spec.id == NodeId::ShellHub(ShellRoute::Hub)
                && spec.text == PresentationLabels::DEFAULT_SHELL_ROUTE_ICONS[0]
            {
                spec.text = "▦".to_owned();
            }
            self.push_pill(
                &mut scene,
                Rect::new(leading, y, launcher_width, height),
                spec,
                interaction,
                palette,
                Some(bar),
            );
            leading += launcher_space;
        }
        let tag_palette = TagPalette::for_wallpaper(
            projected.theme,
            view.wallpaper_luminance,
            self.config.tag_contrast,
        )
        .for_header();
        let tag_budget = (available * 0.40)
            .max(strip)
            .min((trailing - leading - title_reserve).max(0.0));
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
        if trailing - leading >= MIN_TITLE
            && (self.config.visibility.client_name || detail.is_some())
        {
            let mut title_palette = palette;
            title_palette.muted_text = palette.text;
            let (title, icon) = match detail.as_deref() {
                Some(text) => (text, None),
                None => (
                    projected
                        .client_name
                        .as_ref()
                        .map_or("JWM Desktop", |title| title.value.as_str()),
                    projected.client_icon.as_ref(),
                ),
            };
            self.push_client_title(
                &mut scene,
                Rect::new(leading, y, trailing - leading, height),
                title,
                icon,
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
    fn header_fixture() -> (PresentationConfig, crate::BarSnapshot) {
        let mut config = PresentationConfig::default();
        config.apply_desktop_header_profile();
        let mut snapshot = crate::BarModel::default().snapshot();
        snapshot.wm_available = true;
        snapshot.tags = vec![crate::TagState::default(); 9];
        snapshot.tags[4].selected = true;
        snapshot.active_tag = TagId::new(4);
        snapshot.client_name = "Editor".into();
        snapshot.time = "2026-12-24 12:34".into();
        snapshot.system.memory_percent = Some(Percent::from_whole(83).unwrap());
        snapshot.audio.volume_percent = Some(Percent::from_whole(42).unwrap());
        (config, snapshot)
    }

    fn has_label(scene: &Scene, id: NodeId, expected: &str) -> bool {
        scene
            .nodes_for(id)
            .any(|node| matches!(node, SceneNode::Text { text, .. } if text == expected))
    }

    #[test]
    fn tight_header_keeps_the_clock_and_all_nine_workspace_destinations() {
        let (config, snapshot) = header_fixture();
        for width in [380.0, 420.0, 480.0, 600.0, 800.0, 1024.0] {
            let scene = build_scene(
                &config,
                &Metrics,
                snapshot.view(),
                Size::new(width, 38.0),
                &InteractionState::default(),
            );
            assert!(has_label(&scene, NodeId::Clock, "12:34"), "{width}");
            assert_eq!(
                scene
                    .hits
                    .iter()
                    .filter(|hit| matches!(hit.id, NodeId::Tag(_)))
                    .count(),
                9
            );
            for (i, hit) in scene.hits.iter().enumerate() {
                assert!(
                    hit.bounds.width >= 32.0 && hit.bounds.x >= 0.0 && hit.bounds.right() <= width
                );
                assert!(
                    scene.hits[i + 1..]
                        .iter()
                        .all(|other| hit.bounds.intersection(other.bounds).is_none())
                );
            }
            if width >= 600.0 {
                let audio = scene
                    .hits
                    .iter()
                    .find(|hit| hit.id == NodeId::Audio)
                    .unwrap();
                assert_eq!(audio.scroll_up, Some(UserAction::VolumeUp));
                assert_eq!(audio.secondary, Some(UserAction::OpenAudioControl));
            }
        }
    }

    #[test]
    fn compact_hover_reveals_the_reading_without_moving_the_pressed_control() {
        let (mut config, mut snapshot) = header_fixture();
        for theme in [ThemeMode::Dark, ThemeMode::Light] {
            snapshot.theme = theme;
            config.visibility.client_name = theme == ThemeMode::Dark;
            let draw = |interaction: &InteractionState| {
                build_scene(
                    &config,
                    &Metrics,
                    snapshot.view(),
                    Size::new(800.0, 38.0),
                    interaction,
                )
            };
            let mut interaction = InteractionState::default();
            let rest = draw(&interaction);
            assert_eq!(
                has_label(&rest, NodeId::Client, "Editor"),
                config.visibility.client_name
            );
            let memory = rest
                .hits
                .iter()
                .find(|hit| hit.id == NodeId::Memory)
                .unwrap();
            let point = Point::new(memory.bounds.x + 2.0, 1.0);
            interaction.update_hover(&rest, point);
            interaction.press(&rest, point);
            let pressed = draw(&interaction);
            assert_eq!(rest.hits, pressed.hits);
            assert!(has_label(&pressed, NodeId::Client, "MEM  83%"));
            assert_eq!(
                interaction.release(&pressed, point, PointerAction::Primary),
                Some(UserAction::OpenShellHub(ShellRoute::Hub))
            );
            interaction.clear_hover();
            assert_eq!(draw(&interaction), rest);
        }
    }

    #[test]
    fn laptop_header_uses_stable_rate_columns_and_respects_custom_visibility_and_labels() {
        let (mut config, mut snapshot) = header_fixture();
        config.visibility.client_name = false;
        config.labels.shell_routes[0] = "SET".into();
        let draw = |snapshot: &crate::BarSnapshot| {
            build_scene(
                &config,
                &Metrics,
                snapshot.view(),
                Size::new(1280.0, 42.0),
                &InteractionState::default(),
            )
        };
        let initial = draw(&snapshot);
        assert!(has_label(
            &initial,
            NodeId::ShellHub(ShellRoute::Hub),
            "SET"
        ));
        assert!(initial.nodes_for(NodeId::Client).next().is_none());
        snapshot.audio.muted = true;
        snapshot.audio.volume_percent = Some(Percent::from_whole(100).unwrap());
        snapshot.network = crate::NetworkState::connected("eth0", Some(1024), Some(u64::MAX));
        let updated = draw(&snapshot);
        assert_eq!(initial.hits, updated.hits);
        assert!(has_label(&updated, NodeId::Audio, "100%"));
        let projected = PresentationProjector::project(snapshot.view(), &config);
        let network = projected
            .status
            .iter()
            .find(|control| control.id == NodeId::Network)
            .unwrap();
        for rate in network.network_rates().unwrap() {
            assert!(has_label(&updated, NodeId::Network, rate), "{rate}");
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
