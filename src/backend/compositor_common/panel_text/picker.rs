//! Picker metadata uses one texture for the count and one for the entire
//! shortcut column. Scrolling changes their placement without re-shaping text.
use super::{ROW_LABELS, Size, SystemUiOverlay, panel, ui_theme};
use crate::backend::api::SystemUiPicker;

/// All scope labels occupy the existing title slot. The selected pill and
/// hover/press materials are composited independently below the glyphs.
pub(super) fn scope_labels(
    tabs: crate::backend::api::SearchTabs,
    description: &str,
    scale: f32,
    ui: &ui_theme::UiPalette,
) -> Option<super::Bitmap> {
    let (w, h) = tabs.size;
    let mut sheet = super::surface::Surface::new(w, h, description, scale)?;
    for (scope, label, [x, _, width, _]) in tabs.buttons([0., 0.]) {
        let ink = if scope == tabs.active {
            ui.panel_title_ink
        } else {
            ui.item_ink
        };
        let image = super::font::render_ui_rows(label, description, tabs.px, scale, ink, 0.);
        if image.1 == 0 || image.1 as f32 > width * scale || image.2 > sheet.image.2 {
            return None;
        }
        sheet.centered(image, x + width * 0.5, h * 0.5);
    }
    Some(sheet.image)
}

const PAD: f32 = 6.0;
const GAP: f32 = 14.0;

pub(super) fn labels(overlay: &SystemUiOverlay, pitch: f32, width: u32) -> (String, String) {
    if super::wallpapers::has_tabs(overlay)
        || matches!(
            overlay.search_tabs.map(|tabs| tabs.active),
            Some(crate::backend::api::SearchScope::Shortcuts(_))
        )
    {
        let count = overlay.title.rsplit_once('·').map_or("", |(_, v)| v.trim());
        return (String::new(), count.to_owned());
    }
    let Some((kind, total, rows)) = overlay.picker_metrics() else {
        return Default::default();
    };
    let noun = match (kind, total) {
        (SystemUiPicker::Switcher, 1) => "window",
        (SystemUiPicker::Switcher, _) => "windows",
        (SystemUiPicker::Clipboard, 1) => "item",
        (SystemUiPicker::Clipboard, _) => "items",
        (_, 1) => "result",
        _ => "results",
    };
    let mut keys = String::new();
    // Keep the query and row labels readable on compact outputs.
    if kind == SystemUiPicker::Clipboard {
        if width >= 280 {
            keys = overlay.row_details.join("\n");
        }
    } else if width >= 240 && pitch >= 21.0 {
        let prefix = if kind == SystemUiPicker::Launcher {
            "Ctrl "
        } else {
            ""
        };
        for n in 1..=rows {
            if n > 1 {
                keys.push('\n');
            }
            if overlay.reserved_digits & (1 << (n - 1)) == 0 {
                keys.push_str(prefix);
                keys.push(char::from(b'0' + n as u8));
            }
        }
    }
    if keys.trim().is_empty() {
        keys.clear();
    }
    (keys, format!("{total} {noun}"))
}

/// The number of active shortcuts changes with the page. A partial guard
/// row can be clicked, but the keyboard skips it. Preserve all user binding
/// overrides and keep the primary command readable on narrow displays.
pub(super) fn commands(overlay: &SystemUiOverlay, fits: impl Fn(&str) -> bool) -> Option<String> {
    let (kind, _, rows) = overlay.picker_metrics()?;
    if !matches!(kind, SystemUiPicker::Launcher | SystemUiPicker::Clipboard)
        || overlay.query_prompt.is_none()
    {
        return None;
    }
    const DIGITS: &str = " or Ctrl+1–9";
    let mut hint = std::borrow::Cow::Borrowed(overlay.hint.as_str());
    if kind == SystemUiPicker::Launcher && hint.contains(DIGITS) {
        let count = overlay.list_viewport.map_or(rows, |view| {
            rows.min(
                view.visible_rows
                    .saturating_sub(usize::from(view.rows > view.visible_rows)),
            )
        });
        if overlay.reserved_digits != 0 || count == 0 {
            hint = hint.replace(DIGITS, "").into();
        } else if count == 1 {
            hint = hint.replace(DIGITS, " or Ctrl+1").into();
        } else if count < 9 {
            hint = hint.replace(DIGITS, &format!(" or Ctrl+1–{count}")).into();
        }
    }
    if fits(&hint) {
        return Some(hint.into_owned());
    }
    let commands = hint.split("   ").map(str::trim).filter(|s| !s.is_empty());
    let primary = commands.clone().find(|s| s.starts_with("Enter "))?;
    let mut line = if fits(primary) {
        primary.to_owned()
    } else {
        let (_, action) = primary.strip_prefix("Enter or Ctrl+")?.split_once(' ')?;
        let plain = format!("Enter {action}");
        if !fits(&plain) {
            return None;
        }
        plain
    };
    // The narrow clipboard picker has no detail buttons. Try fitting
    // all advertised actions before spending space on optional commands.
    // Never reintroduce a shortcut removed by a user binding.
    let is_json = |s: &str| {
        kind == SystemUiPicker::Clipboard && matches!(s, "F4 Format JSON" | "F5 Compact JSON")
    };
    let actions = commands.clone().take_while(|s| s.starts_with('F'));
    if actions.clone().any(is_json) {
        let start = line.len();
        for compact in [false, true] {
            for action in actions.clone() {
                line.push_str("   ");
                line.push_str(if compact && is_json(action) {
                    action.trim_end_matches(" JSON")
                } else {
                    action
                });
            }
            if fits(&line) {
                for extra in commands.skip(actions.count()).filter(|&s| s != primary) {
                    append_if_fits(&mut line, extra, &fits);
                }
                return Some(line);
            }
            line.truncate(start);
        }
        // If even the short names overflow, prioritize the JSON keys.
        for action in actions.filter(|s| is_json(s)) {
            append_if_fits(&mut line, action.trim_end_matches(" JSON"), &fits);
        }
    }
    for command in commands.filter(|&s| s != primary && !is_json(s)) {
        append_if_fits(&mut line, command, &fits);
    }
    Some(line)
}

fn append_if_fits(line: &mut String, command: &str, fits: &impl Fn(&str) -> bool) {
    let end = line.len();
    line.push_str("   ");
    line.push_str(command);
    if !fits(line) {
        line.truncate(end);
    }
}

pub(super) fn reserved_width(keys: f32) -> f32 {
    if keys > 0.0 {
        keys + 2.0 * PAD + GAP
    } else {
        0.0
    }
}

pub(crate) struct PickerLabels {
    keys: Size,
    count: Size,
}

#[derive(Default)]
pub(crate) struct Placement {
    pub(crate) positions: [Option<(f32, f32)>; 2],
    pub(crate) clip: Option<panel::Rect>,
    pitch: f32,
    rows: usize,
    reserved: u16,
}

impl PickerLabels {
    pub(crate) fn new(dims: &impl Fn(usize) -> Size) -> Self {
        Self {
            keys: dims(ROW_LABELS),
            count: dims(ROW_LABELS + 1),
        }
    }

    pub(crate) fn reserved_width(&self) -> f32 {
        reserved_width(self.keys.0)
    }

    pub(crate) fn layout(
        &self,
        layout: &panel::PanelContents,
        card: panel::Rect,
        sizes: &panel::SectionSizes,
        overlay: &SystemUiOverlay,
    ) -> Placement {
        let mut out = Placement::default();
        let [x, y, w, h] = card;
        let [tx, ty] = layout.title;
        let right = x + w - (tx - x);
        let (cw, ch) = self.count;
        if cw > 0.0 && tx + sizes.title.0 + GAP <= right - cw && ch <= sizes.title.1 {
            out.positions[1] = Some((
                (right - cw).round(),
                (ty + (sizes.title.1 - ch) * 0.5).round(),
            ));
        }
        let Some((kind, _, rows)) = overlay.picker_metrics() else {
            return out;
        };
        let right = layout.list_right.unwrap_or(right);
        let pitch = layout.row_height;
        let (kw, kh) = self.keys;
        let metadata = kind == SystemUiPicker::Clipboard;
        let rows = if metadata {
            overlay.row_details.len()
        } else {
            rows
        };
        // Hide the column if the fallback font didn't honour the item pitch.
        if kw <= 0.0 || rows == 0 || (kh - 2.0 * panel::TEXT_PAD - pitch * rows as f32).abs() > 1.0
        {
            return out;
        }
        let skip =
            usize::from(!metadata && layout.list_viewport.is_some_and(|view| view.fraction > 0.0));
        let Some(([ix, iy], clip)) = layout.row_origin(skip) else {
            return out;
        };
        if ix + sizes.items.0 > right + 0.01 {
            return out;
        }
        if metadata {
            out.positions[0] = Some(((right - kw).round(), iy));
            out.clip = clip;
            return out;
        }
        out.reserved = overlay.reserved_digits;
        // The key strip starts at the first full row. Cut off any last key
        // whose row is only partially visible, including during the spring.
        let top = iy + panel::TEXT_PAD + skip as f32 * pitch;
        let visible = layout
            .list_viewport
            .map_or(rows, |view| view.visible_rows.saturating_sub(skip));
        let bottom = layout
            .list_clip
            .map_or(y + h, |clip| (clip[1] + clip[3]).min(y + h));
        let fits = ((bottom - top + 0.01) / pitch).floor() as usize;
        out.rows = rows.min(visible).min(fits);
        if out.rows > 0 {
            let left = right - kw - 2.0 * PAD;
            out.positions[0] = Some(((left + PAD).round(), top - panel::TEXT_PAD));
            out.clip = Some([left, top, kw + 2.0 * PAD, pitch * out.rows as f32]);
            out.pitch = pitch;
        }
        out
    }
}

/// Shared by the shortcut guide texture and compositor drawn digit keys.
pub(super) const KEYCAP_ALPHA: [u8; 2] = [19, 51];
pub(super) fn keycap_radius(height: f32) -> f32 {
    (height * 0.24).round()
}

impl Placement {
    pub(crate) fn keycaps(
        &self,
        style: &panel::ControlStyle<'_>,
    ) -> impl Iterator<Item = panel::Control> {
        let [x, y, width, _] = self.clip.unwrap_or_default();
        let height = (self.pitch * 0.61).clamp(19.0, 32.0);
        let ink = |alpha| ui_theme::UiPalette::ink(style.ui.hint_ink, alpha * style.opacity);
        (0..self.rows)
            .filter(|i| self.reserved & (1 << i) == 0)
            .map(move |i| panel::Control {
                rect: [
                    x,
                    (y + self.pitch * (i as f32 + 0.5) - height * 0.5).round(),
                    width,
                    height,
                ],
                radius: keycap_radius(height),
                fill: ink(KEYCAP_ALPHA[0] as f32 / 255.),
                stroke: Some(ink(KEYCAP_ALPHA[1] as f32 / 255.)),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::api::{ScrollWindow, SystemUiListViewport};

    fn fixture(kind: SystemUiPicker) -> SystemUiOverlay {
        SystemUiOverlay {
            title: "Example".into(),
            picker: Some(kind),
            items: vec!["An item".into(); 6],
            selected: Some(1),
            scroll: Some(ScrollWindow {
                first: 3,
                visible: 5,
                total: 24,
            }),
            list_viewport: Some(SystemUiListViewport {
                rows: 6,
                visible_rows: 5,
                fraction: 0.25,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn short_page_hints_only_offer_complete_rows_and_available_keys() {
        let mut overlay = fixture(SystemUiPicker::Launcher);
        overlay.query_prompt = Some("Find");
        overlay.hint = "Ctrl+P pin   Enter or Ctrl+1–9 open   Ctrl+Tab scope   Esc close".into();
        assert!(
            commands(&overlay, |_| true)
                .unwrap()
                .contains("Ctrl+1–4 open")
        );
        assert_eq!(
            commands(&overlay, |s| s.len() <= 12).as_deref(),
            Some("Enter open")
        );
        overlay.reserved_digits = 0b010;
        assert!(!commands(&overlay, |_| true).unwrap().contains("Ctrl+1"));
        overlay.reserved_digits = 0;
        overlay.hint = "Enter focus   Esc close".into();
        assert_eq!(
            commands(&overlay, |_| true).as_deref(),
            Some("Enter focus   Esc close")
        );
        overlay.locked = true;
        assert_eq!(commands(&overlay, |_| true), None);
    }

    #[test]
    fn narrow_clipboard_prioritizes_copy_and_never_partially_shows_delete_commands() {
        let mut overlay = fixture(SystemUiPicker::Clipboard);
        overlay.query_prompt = Some("Search");
        overlay.hint =
            "Ctrl+Space mark   Ctrl+A mark all text   Enter copy   Ctrl+Del clear all".into();
        assert_eq!(
            commands(&overlay, |s| s.len() <= 22).as_deref(),
            Some("Enter copy")
        );
        overlay.query_prompt = None;
        assert_eq!(commands(&overlay, |_| true), None);
    }

    #[test]
    fn narrow_json_hints_preserve_copy_and_only_the_available_actions() {
        let mut overlay = fixture(SystemUiPicker::Clipboard);
        overlay.query_prompt = Some("Search");
        overlay.hint = "F1 Join   F2 Dedent   F3 Unique   F4 Format JSON   F5 Compact JSON   Enter original   Ctrl+P pin".into();
        let all =
            "Enter original   F1 Join   F2 Dedent   F3 Unique   F4 Format JSON   F5 Compact JSON";
        let short = "Enter original   F1 Join   F2 Dedent   F3 Unique   F4 Format   F5 Compact";
        let pair = "Enter original   F4 Format   F5 Compact";
        for expected in [all, short, pair, "Enter original"] {
            assert_eq!(
                commands(&overlay, |s| s.len() <= expected.len()).as_deref(),
                Some(expected)
            );
        }
        assert_eq!(commands(&overlay, |_| true).as_ref(), Some(&overlay.hint));
        let original = overlay.hint.clone();
        for (removed, expected) in [
            ("F4 Format JSON   ", "Enter original   F5 Compact"),
            ("F5 Compact JSON   ", "Enter original   F4 Format"),
            (
                "F4 Format JSON   F5 Compact JSON   ",
                "Enter original   F1 Join",
            ),
        ] {
            overlay.hint = original.replace(removed, "");
            assert_eq!(
                commands(&overlay, |s| s.len() <= expected.len()).as_deref(),
                Some(expected)
            );
        }
        overlay.hint =
            "Enter copy 2   JSON   F1–3   F4 Tab   F5 CSV   F6 JSON   Ctrl+R reverse".into();
        let marked = "Enter copy 2   JSON   F1–3   F4 Tab   F5 CSV   F6 JSON";
        assert_eq!(
            commands(&overlay, |s| s.len() <= marked.len()).as_deref(),
            Some(marked)
        );
    }

    #[test]
    fn launcher_pin_controls_ignore_boundaries_and_share_the_scaled_hit_map() {
        use super::super::{BUTTON_START, rasterize};
        use crate::backend::api::{PinControls, PinMove};
        use panel::{FooterKind, Hit, HitGeometry};

        let mut overlay = fixture(SystemUiPicker::Launcher);
        let action = PinMove { from: 3, to: 6 };
        overlay.pin_controls = Some(PinControls {
            moves: [None, Some(action)],
            shortcuts: [true; 2],
        });
        for (width, scale) in [(400., 1.), (640., 1.5), (1280., 2.)] {
            let sections: Vec<_> = rasterize(
                &overlay,
                [0., 0., width, 570.],
                scale,
                None,
                |_| false,
                &mut Default::default(),
            )
            .collect();
            let dims = |i: usize| (sections[i].1 as f32 / scale, sections[i].2 as f32 / scale);
            let labels = std::array::from_fn(|i| dims(BUTTON_START + i));
            let footer = FooterKind::for_overlay(&overlay);
            let sizes = panel::SectionSizes {
                title: dims(0),
                query: dims(1),
                items: dims(2),
                hint: footer.size(labels).unwrap(),
                row_icons: 0.,
            };
            let (w, h) = panel::target_size(&sizes, width, 0.);
            let card = [8., 12., w, h];
            let layout = panel::contents(card, &sizes, 6, Some(1), None);
            let buttons = footer.layout(card, &layout, labels).unwrap();
            let hits = HitGeometry::new(card, &layout, 6).with_footer_buttons(Some(buttons));
            for ([x, y, w, h], expected) in buttons
                .rects
                .into_iter()
                .zip([Hit::Panel, Hit::MovePin(action)])
            {
                assert_eq!(
                    hits.hit_test((x + w / 2.).into(), (y + h / 2.).into()),
                    expected
                );
            }
        }
        overlay.locked = true;
        assert_eq!(FooterKind::for_overlay(&overlay), FooterKind::None);
    }

    #[test]
    fn launcher_scope_switch_keeps_the_width_floor_but_refreshes_content() {
        use crate::backend::api::{LauncherScope, SearchScope, SearchTabs};
        let mut apps = fixture(SystemUiPicker::Launcher);
        apps.title = "Applications".into();
        apps.search_tabs = SearchTabs::new(
            SearchScope::Launcher(LauncherScope::Apps),
            1200.,
            "monospace",
            18.,
        );
        let mut windows = apps.clone();
        windows.title = "Windows".into();
        windows.search_tabs = SearchTabs::new(
            SearchScope::Launcher(LauncherScope::Windows),
            1200.,
            "monospace",
            18.,
        );
        windows.picker = None;
        windows.scroll = None;
        assert_eq!(apps.panel_identity(), windows.panel_identity());
        assert!(super::super::invalidations(Some(&apps), Some(&windows), false).0);
        windows.search_tabs = None;
        assert_ne!(apps.panel_identity(), windows.panel_identity());
    }

    #[test]
    fn launcher_scope_labels_and_hits_share_the_title_across_scales_and_themes() {
        use crate::backend::api::{
            LauncherScope, SearchScope, SearchTabs, SystemUiButton, SystemUiButtonState,
        };
        use ui_theme::UiTheme;

        let font = "monospace 11";
        for (screen, px, scale, count) in [
            (1280., 18., 1., LauncherScope::ORDER.len()),
            (360., 22., 1.5, 3),
            (1280., 28., 2., LauncherScope::ORDER.len()),
        ] {
            let tabs = SearchTabs::new(
                SearchScope::Launcher(LauncherScope::Windows),
                screen,
                font,
                px,
            )
            .unwrap();
            let sizes = panel::SectionSizes {
                title: tabs.size,
                query: (200., 22.),
                ..Default::default()
            };
            let (w, h) = panel::target_size(&sizes, screen, 0.);
            let card = [24., 50., w, h];
            let layout = panel::contents(card, &sizes, 0, None, None);
            assert!(tabs.place([24., 50., 32., h], &layout, tabs.size).is_none());
            assert!(tabs.place(card, &layout, (0., 0.)).is_none());
            for theme in [UiTheme::Glass, UiTheme::GlassDark] {
                let ui = theme.palette();
                let (rgba, tw, th) = scope_labels(tabs, font, scale, ui).unwrap();
                assert!(rgba.chunks_exact(4).any(|pixel| pixel[3] > 0));
                let placed = tabs
                    .place(card, &layout, (tw as f32 / scale, th as f32 / scale))
                    .unwrap();
                let geometry =
                    panel::HitGeometry::new(card, &layout, 0).with_search_tabs(Some(placed));
                let style = panel::ControlStyle {
                    ui,
                    opacity: 1.,
                    accent: [0.1, 0.4, 0.8, 1.],
                };
                assert_eq!(placed.controls(&style, Default::default()).count(), 1);
                let buttons: Vec<_> = tabs.buttons(layout.title).collect();
                assert_eq!(buttons.len(), count);
                if count == 3 {
                    assert_eq!(buttons[0].0, SearchScope::Launcher(LauncherScope::Apps));
                    assert_eq!(buttons[2].0, SearchScope::Launcher(LauncherScope::Settings));
                }
                for (scope, _, rect @ [x, y, width, height]) in buttons {
                    assert_eq!(
                        geometry.hit_test((x + 0.5 * width).into(), (y + 0.5 * height).into()),
                        panel::Hit::SearchScope(scope),
                    );
                    assert_eq!(
                        geometry.hit_test((x + width + 1.).into(), (y + 2.).into()),
                        panel::Hit::Panel
                    );
                    let state = SystemUiButtonState {
                        hovered: Some(SystemUiButton::SearchScope(scope)),
                        pressed: None,
                    };
                    assert!(
                        placed
                            .controls(&style, state)
                            .any(|button| button.rect == rect)
                    );
                }
            }
        }
        assert!(
            SearchTabs::new(SearchScope::Launcher(LauncherScope::All), 96., font, 32.).is_none()
        );
    }

    #[test]
    fn clipboard_search_tabs_use_the_same_hit_map_in_compact_and_wide_layouts() {
        use crate::backend::api::{ClipboardScope, SearchScope::Clipboard};
        check_search_tabs(&ClipboardScope::ORDER.map(Clipboard));
    }

    #[test]
    fn appearance_search_tabs_use_the_same_hit_map_in_compact_and_wide_layouts() {
        use crate::backend::api::{AppearanceScope, SearchScope::Appearance};
        check_search_tabs(&AppearanceScope::ORDER.map(Appearance));
    }

    #[test]
    fn wallpaper_categories_fit_and_hit_at_fractional_scale() {
        use crate::backend::api::{SearchScope::Wallpaper, WallpaperScope};
        check_search_tabs(&WallpaperScope::ORDER.map(Wallpaper));
    }

    #[test]
    fn shortcut_groups_fit_and_hit_at_fractional_scale() {
        use crate::backend::api::{SearchScope::Shortcuts, ShortcutScope};
        check_search_tabs(&ShortcutScope::ORDER.map(Shortcuts));
    }

    fn check_search_tabs(order: &[crate::backend::api::SearchScope]) {
        use crate::backend::api::SearchTabs;
        use ui_theme::UiTheme;
        let font = "monospace 11";
        for (screen, px, scale, theme) in [
            (1280., 18., 1., UiTheme::GlassDark),
            (360., 22., 1.5, UiTheme::Glass),
        ] {
            let mut previous = None;
            for (i, &active) in order.iter().enumerate() {
                let tabs = SearchTabs::new(active, screen, font, px).unwrap();
                let (_, tw, th) = scope_labels(tabs, font, scale, theme.palette()).unwrap();
                let sizes = panel::SectionSizes {
                    title: tabs.size,
                    query: (200., 22.),
                    ..Default::default()
                };
                let (w, h) = panel::target_size(&sizes, screen, 0.);
                let card = [24., 50., w, h];
                let layout = panel::contents(card, &sizes, 0, None, None);
                let placed = tabs
                    .place(card, &layout, (tw as f32 / scale, th as f32 / scale))
                    .unwrap();
                let geometry =
                    panel::HitGeometry::new(card, &layout, 0).with_search_tabs(Some(placed));
                let buttons: Vec<_> = tabs.buttons(layout.title).collect();
                let expected = if screen == 360. {
                    vec![
                        order[(i + order.len() - 1) % order.len()],
                        active,
                        order[(i + 1) % order.len()],
                    ]
                } else {
                    order.to_vec()
                };
                assert_eq!(buttons.len(), expected.len());
                let rects: Vec<_> = buttons.iter().map(|b| b.2).collect();
                if let Some(previous) = previous.replace(rects.clone()) {
                    assert_eq!(rects, previous, "switching scopes must keep targets still");
                }
                for ((_, _, [x, y, width, height]), target) in buttons.into_iter().zip(expected) {
                    assert_eq!(
                        geometry.hit_test((x + 0.5 * width).into(), (y + 0.5 * height).into()),
                        panel::Hit::SearchScope(target),
                    );
                }
            }
        }
    }

    #[test]
    fn counts_exclude_guard_and_scroll_does_not_invalidate_text() {
        let mut overlay = fixture(SystemUiPicker::Launcher);
        let metrics = overlay.picker_metrics();
        assert_eq!(
            labels(&overlay, 36., 360),
            (
                "Ctrl 1\nCtrl 2\nCtrl 3\nCtrl 4\nCtrl 5".into(),
                "24 results".into()
            )
        );
        overlay.list_viewport.as_mut().unwrap().fraction = 0.;
        overlay.scroll.as_mut().unwrap().first = 4;
        overlay.selected = Some(0);
        assert_eq!(metrics, overlay.picker_metrics());
        overlay.scroll.as_mut().unwrap().total = 25;
        assert_ne!(metrics, overlay.picker_metrics());
        overlay.picker = Some(SystemUiPicker::Switcher);
        assert_eq!(
            labels(&overlay, 36., 360),
            ("1\n2\n3\n4\n5".into(), "25 windows".into())
        );
        assert!(labels(&overlay, 36., 180).0.is_empty());
        assert!(labels(&overlay, 18., 360).0.is_empty());
        overlay.reserved_digits = 0b10110;
        assert_eq!(labels(&overlay, 36., 360).0, "1\n\n\n4\n");
        overlay.picker = Some(SystemUiPicker::Clipboard);
        assert_eq!(
            labels(&overlay, 36., 360),
            (String::new(), "25 items".into())
        );
        overlay.locked = true;
        assert_eq!(labels(&overlay, 36., 360), Default::default());
    }

    #[test]
    fn key_strip_follows_only_complete_rows_and_never_overlaps_titles() {
        let overlay = fixture(SystemUiPicker::Launcher);
        let labels = PickerLabels {
            keys: (38., 184.),
            count: (78., 20.),
        };
        let sizes = panel::SectionSizes {
            title: (140., 28.),
            items: (280. + labels.reserved_width(), 220.),
            row_icons: 30.,
            ..Default::default()
        };
        let card = [25., 20., 480., 360.];
        let layout =
            panel::contents_scrolled(card, &sizes, 6, Some(1), None, overlay.list_viewport);
        let placed = labels.layout(&layout, card, &sizes, &overlay);
        let [ix, iy] = layout.items.unwrap();
        let [x, y, w, h] = placed.clip.unwrap();
        assert_eq!(y, iy + panel::TEXT_PAD + 0.75 * 36.);
        assert_eq!(h, 4. * 36.);
        assert!(x >= ix + 280. + GAP);
        assert_eq!(x + w, card[0] + card[2] - (layout.title[0] - card[0]));
        assert!(placed.positions[1].unwrap().0 >= layout.title[0] + sizes.title.0 + GAP);
        let style = panel::ControlStyle {
            ui: ui_theme::palette(),
            accent: [0.; 4],
            opacity: 1.,
        };
        assert_eq!(placed.keycaps(&style).count(), 4);
        for (i, key) in placed.keycaps(&style).enumerate() {
            let mid = key.rect[1] + key.rect[3] * 0.5;
            assert!((mid - (y + (i as f32 + 0.5) * 36.)).abs() <= 0.5);
        }
        assert_eq!(
            labels
                .layout(&layout, [25., 20., 220., 360.], &sizes, &overlay)
                .positions,
            [None; 2]
        );
    }

    #[test]
    fn clipboard_metadata_moves_with_the_guard_row_and_ignores_fixed_status_lines() {
        let mut overlay = fixture(SystemUiPicker::Clipboard);
        overlay.items.push("Status".into());
        overlay.row_details = (1..=6).map(|n| format!("{n}  ·  12 chars")).collect();
        let column = labels(&overlay, 36., 400).0;
        assert_eq!(column.lines().count(), 6);
        assert!(column.ends_with("6  ·  12 chars"));
        assert!(labels(&overlay, 36., 160).0.is_empty());
        let sizes = panel::SectionSizes {
            title: (140., 28.),
            items: (390., 256.),
            ..Default::default()
        };
        let card = [25., 20., 480., 360.];
        let layout = panel::contents_scrolled(card, &sizes, 7, None, None, overlay.list_viewport);
        let labels = PickerLabels {
            keys: (90., 220.),
            count: (78., 20.),
        };
        let placed = labels.layout(&layout, card, &sizes, &overlay);
        assert_eq!(placed.rows, 0, "metadata has no keycaps");
        assert_eq!(placed.clip, layout.list_clip);
        assert_eq!(
            placed.positions[0].unwrap().1,
            layout.items.unwrap()[1] - 9.
        );
        assert!(
            placed.clip.unwrap()[1] + placed.clip.unwrap()[3]
                <= layout.fixed_items_clip.unwrap()[1] + panel::TEXT_PAD
        );
    }

    #[test]
    fn scaled_picker_textures_preserve_the_same_shortcut_mapping() {
        let overlay = fixture(SystemUiPicker::Launcher);
        let card = [0., 0., 720., 600.];
        for scale in [1., 1.25, 1.5, 2.] {
            let bitmaps: Vec<_> = super::super::rasterize(
                &overlay,
                card,
                scale,
                None,
                |_| false,
                &mut Default::default(),
            )
            .collect();
            let dims = |i: usize| (bitmaps[i].1 as f32 / scale, bitmaps[i].2 as f32 / scale);
            let labels = PickerLabels::new(&dims);
            let sizes = panel::SectionSizes {
                title: dims(0),
                items: (dims(2).0 + labels.reserved_width(), dims(2).1),
                ..Default::default()
            };
            let layout =
                panel::contents_scrolled(card, &sizes, 6, Some(1), None, overlay.list_viewport);
            let placed = labels.layout(&layout, card, &sizes, &overlay);
            assert!(placed.positions.iter().all(Option::is_some));
            assert_eq!(placed.rows, 4);
        }
    }
}
