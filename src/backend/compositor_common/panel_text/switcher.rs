//! Static labels for a visible switcher page. Selection and pointer feedback
//! are painted from controls, allowing the text image to survive Tab repeats.
use super::{Bitmap, surface::Surface, ui_theme};
use crate::backend::{
    api::SystemUiOverlay,
    compositor_common::{
        layout_strip::Rect,
        switcher_cards::{self, Geometry},
    },
    compositor_font,
};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Copy)]
enum Align {
    Left,
    Center,
    Right,
}

/// Use the application component of a reverse-DNS app ID for the label and
/// monogram. The full class remains the grouping key and icon lookup input.
fn application_label(raw: &str) -> &str {
    let name = raw.trim();
    let mut parts = name.rsplit('.');
    let leaf = parts.next().unwrap_or_default();
    if name.is_empty() {
        "Window"
    } else if !leaf.is_empty()
        && !name.contains(char::is_whitespace)
        && parts.next().is_some_and(|part| !part.is_empty())
        && parts.next().is_some_and(|part| !part.is_empty())
        && !leaf.chars().all(|c| c.is_ascii_digit())
    {
        leaf
    } else {
        name
    }
}

/// Keep accents attached and avoid expanding one glyph into several
/// letters on the small fallback icon.
fn monogram(app: &str) -> String {
    let letter = app
        .graphemes(true)
        .find(|glyph| glyph.chars().any(char::is_alphanumeric))
        .unwrap_or("W");
    let upper = letter.to_uppercase();
    if upper.graphemes(true).nth(1).is_some() {
        letter.to_owned()
    } else {
        upper
    }
}

fn pair_restore_hint(release: &str, width: f32, font: &str, px: f32) -> String {
    let normal = if release.is_empty() || release == "Enter" {
        "Enter"
    } else {
        release
    };
    let long = if normal == "Enter" {
        "Enter restores one · Shift+Enter restores both · Esc cancels".into()
    } else {
        format!("Release {normal} for one · Shift+Enter restores both · Esc cancels")
    };
    let short = format!("{normal}: one · Shift+Enter: both");
    for text in [long, short, "Enter one · Shift+Enter both".into()] {
        if compositor_font::fit_ui_text(&text, font, px, width.max(0.) as u32) == text {
            return text;
        }
    }
    "Shift+Enter both".into()
}

/// The owning feature supplies the available search actions. Prefer that
/// shared hint while it fits, then keep the compact navigation fallback.
fn query_navigation_hint(
    release: &str,
    same_app: bool,
    query_hint: &str,
    width: f32,
    font: &str,
    px: f32,
) -> Option<String> {
    let commit = if release.is_empty() || release == "Enter" {
        "Enter".to_owned()
    } else {
        format!("Release {release}")
    };
    let fits = |text: &str| {
        compositor_font::fit_ui_text(text, font, px, (width - 1.).max(0.) as u32) == text
    };
    if same_app {
        let text = format!("{commit} · {query_hint} · Tab next · Backtick same app");
        if fits(&text) {
            return Some(text);
        }
        let text = format!("{commit} · {query_hint} · Backtick same app");
        if fits(&text) {
            return Some(text);
        }
    }
    let text = format!("{commit} · {query_hint}");
    fits(&text).then_some(text)
}

fn navigation_hint(
    release: &str,
    same_app: bool,
    clear_shortcut: Option<bool>,
    width: f32,
    font: &str,
    px: f32,
) -> String {
    let commit = if release.is_empty() || release == "Enter" {
        "Enter".to_owned()
    } else {
        format!("Release {release}")
    };
    let fits = |text: &str| {
        compositor_font::fit_ui_text(text, font, px, (width - 1.).max(0.) as u32) == text
    };
    let filter = match clear_shortcut {
        Some(true) => "Ctrl+U clear",
        Some(false) => "Backspace edit",
        None => "Type to filter",
    };
    if same_app {
        for text in [
            format!(
                "{commit} to switch · {filter} · Tab next · Shift+Tab previous · Backtick same app · Esc cancel"
            ),
            format!("{commit} to switch · {filter} · Backtick same app · Esc cancel"),
            format!("{commit} · {filter} · Backtick same app · Esc"),
            format!("{commit} · Backtick same app · Esc cancel"),
        ] {
            if fits(&text) {
                return text;
            }
        }
    }
    for text in [
        format!("{commit} to switch · {filter} · Tab next · Shift+Tab previous · Esc cancel"),
        format!("{commit} to switch · {filter} · Esc cancel"),
        format!("{commit} · {filter} · Esc"),
        format!("{commit} · Esc cancel"),
        format!("{commit} · Esc"),
    ] {
        if fits(&text) {
            return text;
        }
    }
    commit
}

fn label(
    surface: &mut Surface<'_>,
    text: &str,
    px: f32,
    rect: Rect,
    origin: [f32; 2],
    ink: [u8; 4],
    align: Align,
) {
    let [x, y, w, h] = rect;
    if text.is_empty() || w < 2. || h < 2. {
        return;
    }
    // Fit to the line before measuring width. At large font sizes a
    // single icon letter can otherwise be ellipsized to an empty bitmap
    // before the height adjustment gets a chance to shrink it.
    let px = px.min((h - 2. * super::panel::TEXT_PAD).max(1.));
    let mut image = surface.label(text, px, w, ink);
    let height = image.2 as f32 / surface.scale;
    if height > h + 1. && height > 4. && h > 4. {
        let px = (px * (h - 4.) / (height - 4.)).max(1.);
        image = surface.label(text, px, w, ink);
    }
    let (width, height) = (
        image.1 as f32 / surface.scale,
        image.2 as f32 / surface.scale,
    );
    if height > h + 1. {
        return;
    }
    let left = x - origin[0]
        + match align {
            Align::Left => 0.,
            Align::Center => (w - width) * 0.5,
            Align::Right => w - width,
        };
    surface.put(image, left, y - origin[1] + h * 0.5);
}

/// A transparent sheet in panel-local pixels. Only a change to page content,
/// typography or metadata requires rasterization.
pub(super) fn raster(
    overlay: &SystemUiOverlay,
    geo: &Geometry,
    scale: f32,
    icons: Option<&[Option<String>]>,
    uploaded: impl Fn(&str) -> bool,
) -> Bitmap {
    let Some(switcher) = overlay.switcher.as_ref() else {
        return Bitmap::default();
    };
    if !scale.is_finite() || scale <= 0. || switcher.cards.len() != geo.cards.len() {
        return Bitmap::default();
    }
    let config = crate::config::CONFIG.load();
    let font = config.system_ui_font();
    let px = compositor_font::ui_font_pixel_size(font);
    // Keep shortcut and position labels legible at the default density.
    // The shared label helper still fits the text to short viewports.
    let secondary = (px * 0.90).max(13.);
    let ui = ui_theme::palette();
    let [x, y, w, h] = geo.panel;
    let Some(mut surface) = Surface::new(w, h, font, scale) else {
        return Bitmap::default();
    };
    let origin = [x, y];
    let title = if let Some(assist) = overlay.snap_assist {
        if geo.header[2] < 240. {
            "Fill space"
        } else if assist.companion.x + assist.companion.width * 0.5
            > assist.anchor.x + assist.anchor.width * 0.5
        {
            "Fill the right side"
        } else {
            "Fill the left side"
        }
    } else if let Some(workspace) = &switcher.workspace {
        workspace
    } else if let Some(app) = &switcher.isolated_app {
        application_label(app)
    } else if switcher.application_only {
        "App Windows"
    } else if switcher.grouped {
        "Apps"
    } else {
        "Windows"
    };
    if let Some(query) = overlay.query.as_deref()
        && switcher.search_total.is_some()
    {
        let [left, top, width, height] = geo.header;
        let text = if query.is_empty() {
            "Find a window or app".into()
        } else {
            format!("{query}│")
        };
        let field = super::search::raster(
            &text,
            font,
            px.min(height / 1.4),
            scale,
            width as u32,
            ui.panel_title_ink,
        );
        surface.put(field, left - x, top - y + height * 0.5);
    } else {
        label(
            &mut surface,
            title,
            px * 1.10,
            geo.header,
            origin,
            ui.panel_title_ink,
            Align::Left,
        );
    }
    for (rect, group) in [(geo.app_filter, false), (geo.group_filter, true)] {
        let Some(rect) = rect else { continue };
        let size = secondary.min(rect[3] * 0.66);
        let fits = |s: &&str| {
            compositor_font::measure_ui_text_width(s, font, size) as f32 <= rect[2] - 12.
        };
        let labels = if group {
            match (switcher.grouped, switcher.group_shortcut) {
                (false, true) => ["F3 · Group apps", "F3 · Apps", "F3 Apps", "F3"],
                (false, false) => ["Group apps", "Apps", "Apps", "Apps"],
                (true, true) => ["F3 · Windows", "F3 Windows", "Windows", "F3"],
                (true, false) => ["All windows", "Windows", "All", "All"],
            }
        } else if switcher.workspace.is_some() {
            ["Esc · Back to grid", "Back to grid", "Back", "Esc"]
        } else {
            match (switcher.isolated_app.is_some(), switcher.app_shortcut) {
                (false, true) => ["F2 · Only this app", "F2 · This app", "F2 App", "F2"],
                (false, false) => ["Only this app", "This app", "App", "App"],
                (true, true) => ["F2 · Show all", "F2 · All", "F2 All", "F2"],
                (true, false) => ["Show all windows", "Show all", "All", "All"],
            }
        };
        label(
            &mut surface,
            labels.into_iter().find(fits).unwrap_or(labels[3]),
            size,
            rect,
            origin,
            ui.item_ink,
            Align::Center,
        );
    }
    let total = overlay
        .scroll
        .map_or(switcher.cards.len(), |scroll| scroll.total);
    let count = if let Some(page) = overlay.scroll
        && page.visible < total
    {
        let first = page.first + 1;
        if page.visible == 1 {
            format!("{first} / {total}")
        } else {
            format!("{first}–{} / {total}", page.first + page.visible)
        }
    } else if switcher.grouped {
        format!("{total} {}", if total == 1 { "app" } else { "apps" })
    } else if let Some(original) = switcher.search_total {
        format!("{total} of {original}")
    } else {
        format!("{total} {}", if total == 1 { "window" } else { "windows" })
    };
    label(
        &mut surface,
        &count,
        secondary,
        geo.counter,
        origin,
        ui.hint_ink,
        Align::Right,
    );
    let release = switcher.release.trim();
    let hint = if switcher.cards.is_empty() {
        let top = geo.header[1] + geo.header[3];
        let scope = switcher
            .isolated_app
            .as_deref()
            .map(|app| format!("No matches in {}", application_label(app)));
        label(
            &mut surface,
            scope
                .as_deref()
                .unwrap_or_else(|| overlay.items.first().map_or("", |item| item.trim())),
            px,
            [geo.footer[0], top, geo.footer[2], geo.footer[1] - top],
            origin,
            ui.item_ink,
            Align::Left,
        );
        overlay.hint.clone()
    } else if overlay.snap_assist.is_some() {
        if geo.footer[2] < 500. && total > 1 {
            "Tab next · Enter fill · Esc skip".into()
        } else if geo.footer[2] < 500. {
            "Enter fills · Esc skips".into()
        } else {
            "Tab chooses · [ ] ratio · Enter fills · Esc skips".into()
        }
    } else if switcher.workspace.is_some() {
        [
            "Enter to focus · Tab next · Shift+Tab previous · Esc back to grid",
            "Enter to focus · Tab next · Esc back",
            "Enter focus · Esc back",
        ]
        .into_iter()
        .find(|s| {
            compositor_font::measure_ui_text_width(s, font, secondary) as f32 <= geo.footer[2]
        })
        .unwrap_or("Enter · Esc")
        .to_string()
    } else if overlay.switcher_can_restore_pair {
        pair_restore_hint(release, geo.footer[2], font, secondary)
    } else {
        let same_app = switcher.cards.iter().any(|c| c.cycle_group.is_some());
        switcher
            .search_total
            .and_then(|_| {
                query_navigation_hint(
                    release,
                    same_app,
                    &overlay.hint,
                    geo.footer[2],
                    font,
                    secondary,
                )
            })
            .unwrap_or_else(|| {
                navigation_hint(
                    release,
                    same_app,
                    switcher.search_total.map(|_| switcher.clear_shortcut),
                    geo.footer[2],
                    font,
                    secondary,
                )
            })
    };
    label(
        &mut surface,
        &hint,
        secondary,
        geo.footer,
        origin,
        ui.hint_ink,
        Align::Left,
    );
    if let Some(assist) = &geo.assist {
        for (i, &rect) in assist.ratios.iter().enumerate() {
            label(
                &mut surface,
                ["1 : 2", "1 : 1", "2 : 1"][i],
                px * 0.80,
                switcher_cards::ratio_parts(rect, px).1,
                origin,
                if i == usize::from(assist.selected) {
                    ui.item_ink
                } else {
                    ui.hint_ink
                },
                Align::Center,
            );
        }
    }
    for (card, data) in geo.cards.iter().zip(&switcher.cards) {
        // Editors often put the full path first. Two search results under
        // the same long directory must still show their distinct filenames.
        let fitted;
        let title = if data.title.trim().is_empty() {
            "Untitled window"
        } else if data.title.starts_with('/') || data.title.starts_with("~/") {
            fitted = compositor_font::fit_ui_text_tail(
                &data.title,
                font,
                px * 1.05,
                (card.title[2] - 1.).max(0.) as u32,
            );
            fitted.as_str()
        } else {
            data.title.as_str()
        };
        let app = application_label(&data.application);
        // Show a stacked app monogram instead of an empty preview for
        // windows on an inactive workspace. No parked pixels are sampled.
        if switcher.workspace.is_some() && data.window.is_none() && !data.application.is_empty() {
            let [left, top, width, height] = card.preview;
            let side = (height * 0.44).min(width * 0.52).min(96.);
            if side >= 24. {
                let center = [left - x + width * 0.5, top - y + height * 0.48];
                for (offset, alpha) in [(0.09, [18, 55]), (0., [42, 105])] {
                    let n = side * offset;
                    surface.rounded_label(
                        [
                            center[0] - side * 0.5 + n,
                            center[1] - side * 0.5 - n,
                            side,
                            side,
                        ],
                        side * 0.225,
                        ui.query_ink,
                        alpha,
                    );
                }
                let letter = monogram(app);
                let glyph = surface.label(&letter, side * 0.56, side * 0.9, ui.panel_title_ink);
                let glyph_left = center[0] - glyph.1 as f32 / (2. * scale);
                surface.over(glyph, glyph_left, center[1]);
            }
        }
        let location = data.other_screen.map(|n| format!("Screen {n} · {app}"));
        label(
            &mut surface,
            title,
            px * 1.05,
            card.title,
            origin,
            ui.item_ink,
            Align::Left,
        );
        label(
            &mut surface,
            location.as_deref().unwrap_or(app),
            secondary,
            card.subtitle,
            origin,
            ui.hint_ink,
            Align::Left,
        );
        if data.count > 1 {
            let ordinal = format!("{} / {}", data.ordinal.clamp(1, data.count), data.count);
            label(
                &mut surface,
                &ordinal,
                secondary,
                card.ordinal,
                origin,
                ui.hint_ink,
                Align::Center,
            );
        }
        if overlay.reserved_digits & (1 << card.index) == 0 {
            let key = (card.index + 1).to_string();
            label(
                &mut surface,
                &key,
                secondary,
                card.keycap,
                origin,
                ui.item_ink,
                Align::Center,
            );
        }
        let image_ready = icons
            .and_then(|rows| rows.get(card.index))
            .and_then(Option::as_deref)
            .is_some_and(&uploaded);
        if !image_ready {
            let letter = monogram(app);
            label(
                &mut surface,
                &letter,
                secondary.min((card.icon[2] - 5.).max(1.)),
                card.icon,
                origin,
                ui.item_ink,
                Align::Center,
            );
        }
        if data.minimized || data.window.is_none() {
            let rect = switcher_cards::status_rect(card, px);
            let state = if data.minimized {
                "Minimized"
            } else if switcher.workspace.is_some() && !data.application.is_empty() {
                "Inactive"
            } else {
                "Unavailable"
            };
            label(
                &mut surface,
                state,
                secondary,
                rect,
                origin,
                ui.item_ink,
                Align::Center,
            );
        }
    }
    surface.image
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{
        api::{SwitcherCard, SwitcherCards},
        common_define::WindowId,
    };

    #[test]
    fn monogram_comes_from_the_app_name_without_stripping_plain_classes() {
        assert_eq!(application_label("org.jwm.Notebook"), "Notebook");
        assert_eq!(application_label("org.gnome.TextEditor"), "TextEditor");
        assert_eq!(application_label("Code.exe"), "Code.exe");
        assert_eq!(application_label("Editor 1.2.3"), "Editor 1.2.3");
        assert_eq!(application_label(" "), "Window");
    }

    fn fixture() -> SystemUiOverlay {
        SystemUiOverlay {
            selected: Some(0),
            picker: Some(crate::backend::api::SystemUiPicker::Switcher),
            items: vec!["Design review".into(), "Project notes".into()],
            switcher: Some(SwitcherCards {
                workspace: None,
                cards: vec![
                    SwitcherCard {
                        window: Some(WindowId::from_raw(7)),
                        title: "Design review".into(),
                        application: "Studio".into(),
                        other_screen: None,
                        ordinal: 1,
                        count: 2,
                        cycle_group: Some(0),
                        minimized: false,
                    },
                    SwitcherCard {
                        window: None,
                        title: "Project notes".into(),
                        application: "Studio".into(),
                        other_screen: Some(2),
                        ordinal: 2,
                        count: 2,
                        cycle_group: None,
                        minimized: true,
                    },
                ],
                app_filter: false,
                app_shortcut: false,
                grouped: false,
                group_shortcut: false,
                isolated_app: None,
                search_total: None,
                clear_shortcut: false,
                application_only: false,
                release: "Alt".into(),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn switcher_requires_a_consistent_page_outside_swipes_and_locks() {
        let mut overlay = fixture();
        let view = [0., 0., 1280., 800.];
        assert!(overlay.switcher_geometry(view).is_some());
        overlay.locked = true;
        assert!(overlay.switcher_geometry(view).is_none());
        overlay.locked = false;
        overlay.touchpad_swipe_id = Some(7);
        assert!(overlay.switcher_geometry(view).is_none());
        overlay.touchpad_swipe_id = None;
        overlay.selected = Some(2);
        assert!(overlay.switcher_geometry(view).is_none());
        overlay.selected = Some(0);
        overlay.items.pop();
        assert!(overlay.switcher_geometry(view).is_none());
    }

    #[test]
    fn switcher_search_history_footer_reuses_available_actions_and_fits() {
        let source = "Ctrl+Z undo · Ctrl+Y redo · Enter switch · Ctrl+U clear · Esc cancel";
        let hint =
            query_navigation_hint("Alt", true, source, 1400., "DejaVu Sans 11", 14.).unwrap();
        assert!(hint.contains("Ctrl+Z undo") && hint.contains("Ctrl+Y redo"));
        assert!(hint.contains("Release Alt") && hint.contains("Backtick same app"));
        assert_eq!(
            compositor_font::fit_ui_text(&hint, "DejaVu Sans 11", 14., 1399),
            hint
        );
        assert!(query_navigation_hint("Alt", true, source, 166., "DejaVu Sans 11", 20.).is_none());
        let fallback = navigation_hint("Alt", true, Some(true), 166., "DejaVu Sans 11", 20.);
        assert!(fallback.starts_with("Release Alt"));
        assert_eq!(
            compositor_font::fit_ui_text(&fallback, "DejaVu Sans 11", 20., 166),
            fallback
        );
    }

    #[test]
    fn pair_restore_hint_is_visible_and_invalidates_the_switcher_labels() {
        let mut overlay = fixture();
        let geometry = switcher_cards::geometry([0., 0., 1280., 800.], 2).unwrap();
        let ordinary = raster(&overlay, &geometry, 1., None, |_| false);
        overlay.switcher_can_restore_pair = true;
        assert_ne!(ordinary, raster(&overlay, &geometry, 1., None, |_| false));
        let other = fixture();
        assert!(super::super::invalidations(Some(&other), Some(&overlay), false).0);
        for width in [280., 334., 600., 1000.] {
            let text = pair_restore_hint("Alt", width, "DejaVu Sans 11", 14.);
            assert!(text.contains("Shift+Enter") && !text.contains('…'));
            assert_eq!(
                compositor_font::fit_ui_text(&text, "DejaVu Sans 11", 14., width as u32),
                text
            );
        }
    }

    #[test]
    fn compact_monograms_fit_their_slot_before_width_truncation() {
        assert_eq!(monogram("-e\u{301}diteur"), "E\u{301}");
        assert_eq!(monogram("ßeta"), "ß");
        assert_eq!(monogram("画板"), "画");
        assert_eq!(monogram(""), "W");
        for scale in [1., 1.25, 2.] {
            let mut surface = Surface::new(24., 24., "DejaVu Sans 18", scale).unwrap();
            label(
                &mut surface,
                "X",
                29.,
                [2., 2., 19., 19.],
                [0., 0.],
                [255; 4],
                Align::Center,
            );
            assert!(surface.image.0.chunks_exact(4).any(|p| p[3] != 0));
        }
    }

    #[test]
    fn switcher_navigation_hints_fit_without_dropping_the_commit_key() {
        let font = "DejaVu Sans 11";
        for (width, px) in [(280., 12.), (440., 16.), (920., 14.)] {
            let text = navigation_hint("Super", true, None, width, font, px);
            assert!(text.contains("Release Super") && text.contains("Esc"));
            assert_eq!(
                compositor_font::fit_ui_text(&text, font, px, width as u32),
                text
            );
            if width >= 440. {
                assert!(text.contains("Backtick"));
            }
        }
        assert!(!navigation_hint("Alt", false, None, 1200., font, 14.).contains("Backtick"));
        let short = navigation_hint("Alt", true, None, 166., font, 20.);
        assert!(short.starts_with("Release Alt"));
        assert_eq!(compositor_font::fit_ui_text(&short, font, 20., 166), short);
    }

    #[test]
    fn switcher_search_distinguishes_documents_with_the_same_long_path() {
        let mut overlay = fixture();
        let geometry = switcher_cards::geometry([0., 0., 740., 480.], 2).unwrap();
        let path = "/home/editor/projects/observations/shared/notebooks/drafts";
        overlay.switcher.as_mut().unwrap().cards[0].title = format!("{path}/Atlas 1.txt");
        let initial = raster(&overlay, &geometry, 1., None, |_| false);
        overlay.switcher.as_mut().unwrap().cards[0].title = format!("{path}/Atlas 2.txt");
        assert_ne!(initial, raster(&overlay, &geometry, 1., None, |_| false));
    }

    #[test]
    fn switcher_search_empty_state_has_no_preview_or_pointer_target() {
        let mut overlay = fixture();
        overlay.selected = None;
        overlay.query = Some("missing".into());
        overlay.items = vec!["No matching windows".into()];
        let switcher = overlay.switcher.as_mut().unwrap();
        switcher.cards.clear();
        switcher.search_total = Some(2);
        let view = [0., 0., 400., 570.];
        let geometry = overlay.switcher_geometry(view).unwrap();
        assert!(geometry.cards.is_empty());
        assert_eq!(geometry.indicator(0), None);
        assert!(geometry.panel[1] > 100.);
        let message = raster(&overlay, &geometry, 1., None, |_| false);
        overlay.items[0].clear();
        assert_ne!(message, raster(&overlay, &geometry, 1., None, |_| false));
        overlay.query = None;
        assert!(overlay.switcher_geometry(view).is_none());
    }

    #[test]
    fn switcher_search_shows_the_query_tail_without_rasterizing_each_tab() {
        let mut overlay = fixture();
        overlay.switcher.as_mut().unwrap().search_total = Some(7);
        overlay.reserved_digits = 0x1ff;
        overlay.query = Some("工作".repeat(100));
        let geometry = switcher_cards::geometry([0., 0., 740., 480.], 2).unwrap();
        let initial = raster(&overlay, &geometry, 1.5, None, |_| false);
        overlay.selected = Some(1);
        assert_eq!(initial, raster(&overlay, &geometry, 1.5, None, |_| false));
        overlay.query.as_mut().unwrap().push('2');
        assert_ne!(initial, raster(&overlay, &geometry, 1.5, None, |_| false));
        let hint = navigation_hint("Alt", true, Some(true), 920., "DejaVu Sans 11", 14.);
        assert!(hint.contains("Ctrl+U clear") && hint.contains("Backtick"));
        let bound = navigation_hint("Alt", true, Some(false), 920., "DejaVu Sans 11", 14.);
        assert!(bound.contains("Backspace edit") && !bound.contains("Ctrl+U"));
    }

    #[test]
    fn switcher_range_tracks_visible_cards_and_reuses_text_for_in_page_moves() {
        use crate::backend::api::ScrollWindow;
        let mut overlay = fixture();
        let geometry = switcher_cards::geometry([0., 0., 740., 480.], 2).unwrap();
        overlay.scroll = Some(ScrollWindow {
            first: 0,
            visible: 2,
            total: 9,
        });
        let initial = raster(&overlay, &geometry, 1.5, None, |_| false);
        overlay.selected = Some(1);
        assert_eq!(initial, raster(&overlay, &geometry, 1.5, None, |_| false));
        overlay.scroll.as_mut().unwrap().first = 7;
        assert_ne!(initial, raster(&overlay, &geometry, 1.5, None, |_| false));
    }

    #[test]
    fn changing_selection_reuses_all_static_card_labels() {
        let mut overlay = fixture();
        let geometry = switcher_cards::geometry([0., 0., 1280., 800.], 2).unwrap();
        let initial = raster(&overlay, &geometry, 1., None, |_| false);
        assert!(initial.1 > 0 && initial.2 > 0);
        assert!(initial.0.chunks_exact(4).any(|pixel| pixel[3] > 0));
        overlay.selected = Some(1);
        assert_eq!(initial, raster(&overlay, &geometry, 1., None, |_| false));
        overlay.switcher.as_mut().unwrap().cards[1].title = "Updated note".into();
        assert_ne!(
            initial.0,
            raster(&overlay, &geometry, 1., None, |_| false).0
        );
    }

    #[test]
    fn bad_scale_and_incomplete_payload_do_not_leave_stale_text() {
        let mut overlay = fixture();
        let geometry = switcher_cards::geometry([0., 0., 1280., 800.], 2).unwrap();
        assert_eq!(
            raster(&overlay, &geometry, 0., None, |_| false),
            Bitmap::default()
        );
        overlay.switcher.as_mut().unwrap().cards.pop();
        assert_eq!(
            raster(&overlay, &geometry, 1., None, |_| false),
            Bitmap::default()
        );
    }
}
