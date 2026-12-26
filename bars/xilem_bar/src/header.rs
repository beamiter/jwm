//! Xilem/Masonry adapter for the shared desktop-header scene and hit map.
use super::*;
use masonry::core::render_text;
use masonry::kurbo::{Affine, BezPath, RoundedRect};
use masonry::parley::style::{FontFamily, FontFamilyName, GenericFamily, StyleProperty};
use masonry::parley::{FontContext, LayoutContext};
use std::cell::RefCell;
use xbar_core::presentation::{
    InteractionState, LayoutEngine, NodeId, Palette, Rgba, Scene, SceneNode, TextAlign,
    TextMeasurer,
};
use xilem::view::canvas;

thread_local! {
    static METRICS: RefCell<(FontContext, LayoutContext<()>)> =
        RefCell::new((FontContext::new(), LayoutContext::new()));
    static IMAGES: RefCell<Vec<(u64, Option<masonry::peniko::ImageData>)>> = const { RefCell::new(Vec::new()) };
}

// Pango's generic aliases are not concrete font-family names in Parley.
// Keep measurement and drawing on the same family selection path.
fn font_family(family: &str) -> FontFamilyName<'_> {
    let generic = match family.to_ascii_lowercase().as_str() {
        "sans" | "sans-serif" => Some(GenericFamily::SansSerif),
        "serif" => Some(GenericFamily::Serif),
        "monospace" => Some(GenericFamily::Monospace),
        "cursive" => Some(GenericFamily::Cursive),
        "fantasy" => Some(GenericFamily::Fantasy),
        _ => None,
    };
    generic.map_or(FontFamilyName::named(family), FontFamilyName::Generic)
}

struct HeaderFont {
    families: Vec<FontFamilyName<'static>>,
}

impl HeaderFont {
    fn new(family: &str) -> Self {
        let mut families: Vec<_> = family
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(|name| font_family(name).into_owned())
            .collect();
        // A missing named face can leave Parley without a Latin run, so even
        // the hit map can lose its label. Keep the configured families first.
        let fallback = FontFamilyName::Generic(GenericFamily::SansSerif);
        if !families.contains(&fallback) {
            families.push(fallback);
        }
        Self { families }
    }

    fn family(&self) -> FontFamily<'_> {
        self.families.as_slice().into()
    }
}

impl TextMeasurer for &HeaderFont {
    fn last_text_boundary(&self, text: &str) -> Option<usize> {
        use unicode_segmentation::UnicodeSegmentation;
        text.grapheme_indices(true)
            .next_back()
            .map(|(index, _)| index)
    }

    fn measure(&self, text: &str, size: f32) -> xbar_core::presentation::Size {
        METRICS.with(|metrics| {
            let mut metrics = metrics.borrow_mut();
            let (fonts, context) = &mut *metrics;
            let mut builder = context.ranged_builder(fonts, text, 1.0, true);
            builder.push_default(StyleProperty::FontSize(size));
            builder.push_default(StyleProperty::FontFamily(self.family()));
            let mut layout = builder.build(text);
            layout.break_all_lines(None);
            xbar_core::presentation::Size::new(layout.width(), layout.height())
        })
    }
}

fn color(value: xbar_core::presentation::Rgba) -> Color {
    Color::from_rgba8(
        (value.red * 255.0).round() as u8,
        (value.green * 255.0).round() as u8,
        (value.blue * 255.0).round() as u8,
        (value.alpha * 255.0).round() as u8,
    )
}

fn image(source: &xbar_core::presentation::ImageSource) -> Option<masonry::peniko::ImageData> {
    IMAGES.with(|images| {
        let mut images = images.borrow_mut();
        if let Some((_, image)) = images.iter().find(|(key, _)| *key == source.key) {
            return image.clone();
        }
        let decoded = (|| {
            if std::fs::metadata(&source.path).ok()?.len() > 8 * 1024 * 1024 {
                return None;
            }
            let mut reader = image::ImageReader::open(&source.path).ok()?;
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(2048);
            limits.max_image_height = Some(2048);
            limits.max_alloc = Some(32 * 1024 * 1024);
            reader.limits(limits);
            let pixels = reader.decode().ok()?.to_rgba8();
            Some(masonry::peniko::ImageData {
                width: pixels.width(),
                height: pixels.height(),
                format: masonry::peniko::ImageFormat::Rgba8,
                alpha_type: masonry::peniko::ImageAlphaType::Alpha,
                data: pixels.into_raw().into(),
            })
        })();
        if images.len() >= 64 {
            images.remove(0);
        }
        images.push((source.key, decoded.clone()));
        decoded
    })
}

// The clear Xilem surface has no header tint behind vacant buttons. Keep
// their numbers and outlines legible even with a light theme over dark wallpaper.
fn adapt_clear_buttons(nodes: &mut [SceneNode], ink: Rgba) {
    for node in nodes {
        let state = node.visual_state();
        if state.occupied
            || state.selected
            || state.urgent
            || state.hovered
            || !matches!(node.id(), NodeId::Tag(_) | NodeId::ShellHub(_))
        {
            continue;
        }
        match node {
            SceneNode::RoundedRect { fill, stroke, .. } => {
                *fill = Rgba { alpha: 0.12, ..ink };
                if let Some(stroke) = stroke {
                    stroke.color = Rgba {
                        alpha: stroke.color.alpha,
                        ..ink
                    };
                }
            }
            SceneNode::Text { color, .. } => *color = ink,
            _ => {}
        }
    }
}

fn adapt_header_theme(
    scene: &mut Scene,
    view: &xbar_core::BarView<'_>,
    theme: &xbar_core::theme_inheritance::ThemeUpdate,
    auto_theme: bool,
    alpha: f32,
) {
    // Adapt ordinary text while its original palette roles are still known.
    // Pinned themes and tinted surfaces keep their authored colors.
    if auto_theme
        && alpha < 0.1
        && view.wallpaper_luminance.is_some()
        && matches!(theme.name.as_str(), "glass" | "glass-dark")
    {
        scene.adapt_text_to_background(view.theme, view.wallpaper_luminance, f64::from(alpha));
    }
    scene.adapt_semantic_tokens(view.theme, theme.tokens);
}

pub fn view(state: &mut XilemBar) -> Box<xilem::AnyWidgetView<XilemBar>> {
    let bridge = state.geometry_bridge.snapshot();
    let scale = bridge.scale_factor.max(f64::EPSILON);
    let view = state.runtime.view();
    let geometry = view
        .geometry
        .or(bridge.geometry)
        .unwrap_or(MonitorGeometry {
            x: 0,
            y: 0,
            width: 1280,
            height: 42,
        });
    let viewport = xbar_core::presentation::Size::new(
        geometry.width as f32 / scale as f32,
        state.presentation.logical_thickness(scale) as f32,
    );
    let inherited_theme = state
        .semantic_theme
        .as_ref()
        .filter(|_| state.inherit_theme);
    let inherited_font = state
        .font_override
        .as_deref()
        .or_else(|| inherited_theme.and_then(|theme| theme.font.as_deref()))
        .unwrap_or("Sans 11");
    let (family, point_size) = xbar_core::theme_inheritance::font_spec(inherited_font);
    let mut presentation = state.presentation.clone();
    if state.font_override.is_some() || inherited_theme.is_some() {
        presentation.font_size = point_size * 96.0 / 72.0;
    }
    if let Some(theme) = inherited_theme {
        let density = theme.tokens.density;
        // Typography follows the independent font preference, not density.
        presentation.horizontal_padding *= density;
        presentation.vertical_padding *= density;
        presentation.item_gap *= density;
        presentation.pill_horizontal_padding *= density;
        presentation.corner_radius *= density;
    }
    let font = HeaderFont::new(&family);
    let mut scene =
        LayoutEngine::new(presentation, &font).build(view, viewport, &InteractionState::default());
    if let Some(transport) = state.runtime.transport() {
        transport.report_header(view, &scene);
    }
    let alpha = xbar_core::background::bar_background_opacity(
        view.blur_status_bar,
        state.background_opacity,
        state.translucent,
    ) as f32;
    if let Some(theme) = inherited_theme {
        adapt_header_theme(&mut scene, &view, theme, state.auto_theme, alpha);
    }
    if let Some(summary) = state.agent_summary {
        scene.add_measured_agent_summary(summary, view.theme, &font);
    }
    let hits = scene.hits.clone();
    let bounds = xbar_core::presentation::Rect::from_size(viewport);
    if alpha < 0.1 {
        let ink = Palette::for_background(view.theme, view.wallpaper_luminance, f64::from(alpha))
            .muted_text;
        adapt_clear_buttons(&mut scene.nodes, ink);
    }
    let corner_radius = inherited_theme.map_or(f64::from(viewport.height) * 0.5, |theme| {
        f64::from(theme.tokens.radius).min(f64::from(viewport.height) * 0.5)
    });
    let drawing = canvas(move |_: &mut XilemBar, ctx, recording, _size| {
        let mut painter = Painter::new(recording);
        let outer = RoundedRect::new(
            0.0,
            0.0,
            f64::from(viewport.width),
            f64::from(viewport.height),
            corner_radius,
        );
        painter.with_fill_clip(outer, |painter| {
            for node in &scene.nodes {
                let b = node.bounds();
                let rect = masonry::kurbo::Rect::new(
                    f64::from(b.x),
                    f64::from(b.y),
                    f64::from(b.right()),
                    f64::from(b.bottom()),
                );
                match node {
                    SceneNode::Background { fill, .. } => {
                        let mut fill = *fill;
                        fill.alpha *= alpha;
                        painter.fill(rect, color(fill)).draw();
                    }
                    SceneNode::RoundedRect {
                        radius,
                        fill,
                        stroke,
                        ..
                    } => {
                        let shape = rect.to_rounded_rect(f64::from(*radius));
                        painter.fill(shape, color(*fill)).draw();
                        if let Some(stroke) = stroke {
                            painter
                                .stroke(
                                    shape,
                                    &masonry::kurbo::Stroke::new(f64::from(stroke.width)),
                                    color(stroke.color),
                                )
                                .draw();
                        }
                    }
                    SceneNode::Text {
                        text,
                        size,
                        color: foreground,
                        align,
                        ..
                    } => {
                        let (fonts, layouts) = ctx.text_contexts();
                        let mut builder = layouts.ranged_builder(fonts, text, 1.0, true);
                        builder.push_default(StyleProperty::FontSize(*size));
                        builder.push_default(StyleProperty::FontFamily(font.family()));
                        let mut layout = builder.build(text);
                        layout.break_all_lines(None);
                        let alignment = match align {
                            TextAlign::Start => masonry::TextAlign::Start,
                            TextAlign::Center => masonry::TextAlign::Center,
                            TextAlign::End => masonry::TextAlign::End,
                        };
                        layout.align(Some(b.width), alignment, Default::default());
                        let transform = Affine::translate((
                            f64::from(b.x),
                            f64::from(b.y)
                                + (f64::from(b.height) - f64::from(layout.height())) * 0.5,
                        ));
                        painter.with_fill_clip(rect, |painter| {
                            render_text(
                                painter,
                                transform,
                                &layout,
                                &[color(*foreground).into()],
                                true,
                            )
                        });
                    }
                    SceneNode::Polyline {
                        points,
                        color: foreground,
                        width,
                        ..
                    } => {
                        let mut path = BezPath::new();
                        for (index, p) in points.iter().enumerate() {
                            if index == 0 {
                                path.move_to((f64::from(p.x), f64::from(p.y)));
                            } else {
                                path.line_to((f64::from(p.x), f64::from(p.y)));
                            }
                        }
                        painter
                            .stroke(
                                &path,
                                &masonry::kurbo::Stroke::new(f64::from(*width)),
                                color(*foreground),
                            )
                            .draw();
                    }
                    SceneNode::Image { source, .. } => {
                        if let Some(image) = image(source) {
                            let source_rect = masonry::kurbo::Rect::new(
                                0.0,
                                0.0,
                                f64::from(image.width),
                                f64::from(image.height),
                            );
                            let transform =
                                masonry::properties::ObjectFit::Contain.affine(rect, source_rect);
                            painter.with_fill_clip(rect, |painter| {
                                painter.draw_image(&image, transform)
                            });
                        }
                    }
                }
            }
        });
    })
    .alt_text(
        "JWM desktop header: launcher, numbered workspaces, focused application and system status",
    );
    let controls: Vec<_> = hits
        .into_iter()
        .map(|hit| {
            let control = button_any_pointer(label(""), move |state: &mut XilemBar, pointer| {
                let action = if matches!(pointer, Some(PointerButton::Secondary)) {
                    hit.secondary
                } else {
                    hit.primary
                };
                if let Some(action) = action {
                    state.dispatch(action);
                }
            })
            .prop(Background::Color(Color::TRANSPARENT))
            .prop(BorderColor::new(Color::TRANSPARENT))
            .prop(BorderWidth::all(Length::ZERO))
            .prop(Padding::ZERO)
            .dims(Dimensions::new(Dim::Stretch, Dim::Stretch));
            let control = hover_sensor(
                control,
                format!("{:?}", hit.id),
                move |state: &mut XilemBar, event| {
                    handle_control_scroll(state, hit.id, hit.scroll_up, hit.scroll_down, event);
                },
            )
            .capture_wheel(hit.scroll_up.is_some() || hit.scroll_down.is_some());
            zstack_item(
                sized_box(control).dims(Dimensions::new(
                    Dim::Fixed(Length::px(f64::from(hit.bounds.width))),
                    Dim::Fixed(Length::px(f64::from(hit.bounds.height))),
                )),
                dock_alignment(bounds, hit.bounds),
            )
        })
        .collect();
    sized_box(zstack((drawing, controls)))
        .dims(Dimensions::new(Dim::Stretch, Dim::Stretch))
        .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_header_changes_vacant_ink_without_recoloring_active_or_occupied_tags() {
        let mut snapshot = xbar_core::BarModel::default().snapshot();
        snapshot.wm_available = true;
        snapshot.tags[0].selected = true;
        snapshot.tags[2].occupied = true;
        snapshot.tags[3].urgent = true;
        let mut config = xbar_core::presentation::PresentationConfig::default();
        config.apply_desktop_header_profile();
        let font = HeaderFont::new("Sans");
        let engine = LayoutEngine::new(config, &font);
        let scene = engine.build(
            snapshot.view(),
            xbar_core::presentation::Size::new(1280.0, 42.0),
            &InteractionState::default(),
        );
        for (theme, sample) in [(ThemeMode::Light, 0), (ThemeMode::Dark, 255)] {
            let mut nodes = scene.nodes.clone();
            let ink = Palette::for_background(theme, Some(sample), 0.0).muted_text;
            adapt_clear_buttons(&mut nodes, ink);
            let mut digits = 0;
            for (before, after) in scene.nodes.iter().zip(&nodes) {
                let NodeId::Tag(id) = before.id() else {
                    continue;
                };
                assert_eq!(before.bounds(), after.bounds());
                if matches!(id.index(), 0 | 2 | 3) {
                    assert_eq!(before, after);
                } else if let SceneNode::Text { color, .. } = after {
                    assert_eq!(*color, ink);
                    digits += 1;
                }
            }
            assert_eq!(digits, 6);
        }
    }

    #[test]
    fn only_clear_automatically_inherited_glass_adapts_ordinary_text() {
        let mut snapshot = xbar_core::BarModel::default().snapshot();
        let mut config = xbar_core::presentation::PresentationConfig::default();
        config.apply_desktop_header_profile();
        let font = HeaderFont::new("Sans");
        let engine = LayoutEngine::new(config, &font);
        for (mode, name, sample) in [
            (ThemeMode::Light, "glass", 0),
            (ThemeMode::Dark, "glass-dark", 255),
        ] {
            snapshot.theme = mode;
            snapshot.wallpaper_luminance = Some(sample);
            let view = snapshot.view();
            let scene = engine.build(
                view,
                xbar_core::presentation::Size::new(1280.0, 42.0),
                &InteractionState::default(),
            );
            let mut theme = xbar_core::theme_inheritance::ThemeUpdate {
                name: name.into(),
                tokens: xbar_core::shell_palette::ShellPalette::for_dark(mode == ThemeMode::Dark)
                    .tokens(),
                font: None,
            };
            let mut clear = scene.clone();
            adapt_header_theme(&mut clear, &view, &theme, true, 0.0);
            let ink = Palette::for_background(mode, Some(sample), 0.0).text;
            assert_eq!(clear.hits, scene.hits);
            for id in [NodeId::Client, NodeId::Cpu] {
                assert!(
                    clear.nodes_for(id).any(|node| matches!(
                        node, SceneNode::Text { color, .. } if *color == ink
                    )),
                    "{mode:?} {id:?}"
                );
            }
            let mut authored = scene.clone();
            authored.adapt_semantic_tokens(mode, theme.tokens);
            for (auto, alpha, luminance, name) in [
                (false, 0.0, Some(sample), name),
                (true, 0.1, Some(sample), name),
                (true, 0.55, Some(sample), name),
                (true, 1.0, Some(sample), name),
                (true, 0.0, None, name),
                (true, 0.0, Some(sample), "nord"),
            ] {
                let mut actual = scene.clone();
                let mut view = view;
                view.wallpaper_luminance = luminance;
                theme.name = name.into();
                adapt_header_theme(&mut actual, &view, &theme, auto, alpha);
                assert_eq!(actual, authored, "{name} {alpha} {luminance:?} {auto}");
            }
        }
    }

    #[test]
    fn generic_aliases_are_not_named_fonts() {
        for (alias, expected) in [
            ("Sans", GenericFamily::SansSerif),
            ("sans-serif", GenericFamily::SansSerif),
            ("SANS", GenericFamily::SansSerif),
            ("Serif", GenericFamily::Serif),
            ("Monospace", GenericFamily::Monospace),
            ("Cursive", GenericFamily::Cursive),
            ("Fantasy", GenericFamily::Fantasy),
        ] {
            assert_eq!(font_family(alias), FontFamilyName::Generic(expected));
        }
        for name in [
            "DejaVu Sans",
            "Noto Sans CJK SC",
            "Liberation Serif",
            "Unknown Custom Font",
        ] {
            assert_eq!(font_family(name), FontFamilyName::Named(name.into()));
        }
    }

    #[test]
    fn header_keeps_configured_families_before_the_generic_fallback() {
        let sans = FontFamilyName::Generic(GenericFamily::SansSerif);
        assert_eq!(
            HeaderFont::new("Custom UI, Monospace").families,
            [
                FontFamilyName::Named("Custom UI".into()),
                FontFamilyName::Generic(GenericFamily::Monospace),
                sans.clone()
            ]
        );
        assert_eq!(HeaderFont::new("Sans").families, [sans]);
    }

    #[test]
    fn missing_inherited_family_keeps_labels_and_agent_summary_measurable() {
        let missing = &HeaderFont::new("JWM Absent Test Family");
        let fallback = &HeaderFont::new("Sans");
        for text in ["CPU", "1", "Agents 0 run · 1 wait"] {
            let expected = fallback.measure(text, 14.0);
            assert!(
                expected.width > 0.0 && expected.height > 0.0,
                "{text}: {expected:?}"
            );
            assert_eq!(missing.measure(text, 14.0), expected, "{text}");
        }
    }

    #[test]
    fn title_truncation_keeps_combining_marks_flags_and_joined_emoji_intact() {
        let font = &HeaderFont::new("Sans");
        for grapheme in ["中", "e\u{301}", "نَ", "🇨🇳", "👩‍💻"] {
            let title = format!("项目{grapheme}");
            assert_eq!(font.last_text_boundary(&title), Some("项目".len()));
        }
        assert_eq!(font.last_text_boundary(""), None);
    }

    #[test]
    fn fractional_font_size_keeps_every_workspace_label() {
        let mut snapshot = xbar_core::BarModel::default().snapshot();
        snapshot.wm_available = true;
        snapshot.tags[0].selected = true;
        let mut config = xbar_core::presentation::PresentationConfig::default();
        config.apply_desktop_header_profile();
        config.font_size = 11.0 * 96.0 / 72.0;
        let font = HeaderFont::new("JWM Absent Test Family");
        let scene = LayoutEngine::new(config, &font).build(
            snapshot.view(),
            xbar_core::presentation::Size::new(1270.0, 42.0),
            &InteractionState::default(),
        );
        let labels: Vec<_> = scene
            .nodes
            .iter()
            .filter_map(|node| match node {
                SceneNode::Text {
                    id: NodeId::Tag(_),
                    text,
                    ..
                } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(labels, ["1", "2", "3", "4", "5", "6", "7", "8", "9"]);
    }

    #[test]
    fn default_header_font_measures_digits_and_status_text() {
        let metrics = &HeaderFont::new("Sans");
        for text in ["1", "2", "3", "4", "5", "6", "7", "8", "9", "CPU"] {
            let size = metrics.measure(text, 12.0);
            assert!(
                size.width.is_finite() && size.width > 0.0,
                "{text}: {size:?}"
            );
            assert!(
                size.height.is_finite() && size.height > 0.0,
                "{text}: {size:?}"
            );
        }
    }
}
