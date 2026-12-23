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

fn navigation_hint(release: &str, same_app: bool, width: f32, font: &str, px: f32) -> String {
    let commit = if release.is_empty() || release == "Enter" {
        "Enter".to_owned()
    } else {
        format!("Release {release}")
    };
    let fits = |text: &str| {
        compositor_font::fit_ui_text(text, font, px, (width - 1.).max(0.) as u32) == text
    };
    if same_app {
        for text in [
            format!(
                "{commit} to switch · Tab next · Shift+Tab previous · Backtick same app · Esc cancel"
            ),
            format!("{commit} to switch · Tab next · Backtick same app · Esc cancel"),
            format!("{commit} · Backtick same app · Esc cancel"),
        ] {
            if fits(&text) {
                return text;
            }
        }
    }
    let long = format!("{commit} to switch · Tab next · Shift+Tab previous · Esc cancel");
    if fits(&long) {
        long
    } else {
        format!("{commit} to switch · Esc to cancel")
    }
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
    } else if switcher.application_only {
        "App Windows"
    } else {
        "Windows"
    };
    label(
        &mut surface,
        title,
        px * 1.10,
        geo.header,
        origin,
        ui.panel_title_ink,
        Align::Left,
    );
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
    let hint = if overlay.snap_assist.is_some() {
        if geo.footer[2] < 500. && total > 1 {
            "Tab next · Enter fill · Esc skip".into()
        } else if geo.footer[2] < 500. {
            "Enter fills · Esc skips".into()
        } else {
            "Tab chooses · [ ] ratio · Enter fills · Esc skips".into()
        }
    } else if overlay.switcher_can_restore_pair {
        pair_restore_hint(release, geo.footer[2], font, secondary)
    } else {
        navigation_hint(
            release,
            switcher.cards.iter().any(|c| c.cycle_group.is_some()),
            geo.footer[2],
            font,
            secondary,
        )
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
        let title = if data.title.trim().is_empty() {
            "Untitled window"
        } else {
            data.title.as_str()
        };
        let app = application_label(&data.application);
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
            let letter = app
                .chars()
                .find(|c| c.is_alphanumeric())
                .unwrap_or('W')
                .to_uppercase()
                .to_string();
            label(
                &mut surface,
                &letter,
                secondary,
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
    fn switcher_navigation_hints_fit_without_dropping_the_commit_key() {
        let font = "DejaVu Sans 11";
        for (width, px) in [(280., 12.), (440., 16.), (920., 14.)] {
            let text = navigation_hint("Super", true, width, font, px);
            assert!(text.contains("Release Super") && text.contains("Esc"));
            assert_eq!(
                compositor_font::fit_ui_text(&text, font, px, width as u32),
                text
            );
            if width >= 440. {
                assert!(text.contains("Backtick"));
            }
        }
        assert!(!navigation_hint("Alt", false, 1200., font, 14.).contains("Backtick"));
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
