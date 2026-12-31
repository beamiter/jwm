//! Wallpaper categories are projections of the current scan, not new scans.
//! Output selection and daily rotation always refer to the full catalog.
use super::{ListKind, OverlayParts, SystemUiState};
use crate::backend::api::{WallpaperRow, WallpaperScope};
use crate::backend::common_define::keys;
use crate::backend::compositor_common::system_ui_panel::ListBands;
use crate::backend::compositor_common::{celestial_catalog, sky_catalog};
use crate::jwm::features::wallpaper;

fn scene_detail_badge(key: &str, scene: Option<&str>) -> String {
    if let Some(id) = key.strip_prefix(sky_catalog::PREFIX) {
        if let Some(field) = sky_catalog::FIELDS.iter().find(|f| f.0 == id) {
            return field.3.to_owned();
        }
        return "Sky".to_owned();
    }
    match scene {
        Some("solar-system") => "Live · 8+6".to_owned(),
        Some("galaxy") => "Live · 12 Deep-Sky".to_owned(),
        Some(id) => {
            if let Some(body) = celestial_catalog::BODIES.iter().find(|b| b.id == id) {
                format!(
                    "Live · {} km",
                    format_thousands(body.radius_km.round() as u64)
                )
            } else {
                "Live".to_owned()
            }
        }
        None => "Live".to_owned(),
    }
}

fn format_thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (digits.len() - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

impl WallpaperScope {
    fn category(key: &str) -> Self {
        if wallpaper::is_effect_choice(key) {
            return Self::Scenes;
        }
        let Some(action) = key.strip_prefix("jwm-wallpaper:") else {
            return Self::Images;
        };
        match action.split(':').next() {
            Some("sky") => Self::Scenes,
            Some("layout" | "target" | "share" | "detach" | "image") => Self::Display,
            _ if action == "detail:scene" => Self::Display,
            _ => Self::Motion,
        }
    }
    pub(super) fn includes(self, key: &str) -> bool {
        self == Self::All || self == Self::category(key)
    }
    pub(super) fn prompt(self) -> &'static str {
        match self {
            Self::All => "Search wallpapers and settings",
            Self::Images => "Find an image",
            Self::Scenes => "Find a live scene",
            Self::Display => "Find display settings",
            Self::Motion => "Find lighting or motion",
        }
    }
}

impl SystemUiState {
    /// Typing or changing categories selects exact matches. Rescans preserve
    /// a manual selection, including a partial match chosen with arrow keys.
    pub(super) fn select_exact_sky_destination(&mut self) {
        if let Self::ListPanel {
            kind:
                ListKind::Wallpaper {
                    scope: WallpaperScope::All | WallpaperScope::Scenes,
                    ..
                },
            query,
            rows,
            selected,
            ..
        } = self
            && let Some(key) = crate::backend::compositor_common::sky_catalog::exact_key(query)
            && let Some(index) = rows.iter().position(|row| row.key == key)
        {
            // Put a precise identifier before incidental matches (e.g. Tel
            // is also a substring of every "Constellation" caption).
            rows[..=index].rotate_right(1);
            *selected = 0;
        }
    }

    pub(crate) fn set_live_wallpaper_available(&mut self, available: bool) {
        if let Self::ListPanel {
            kind: ListKind::Wallpaper { live_available, .. },
            ..
        } = self
        {
            *live_available = available;
        }
    }

    pub(crate) fn wallpaper_scope(&self) -> Option<WallpaperScope> {
        let (ListKind::Wallpaper { scope, .. }, _, _) = self.list_panel()? else {
            return None;
        };
        Some(scope)
    }

    pub(crate) fn set_wallpaper_scope(&mut self, next: WallpaperScope) -> bool {
        let Self::ListPanel {
            kind: ListKind::Wallpaper { scope, .. },
            list_scroll,
            ..
        } = self
        else {
            return false;
        };
        if *scope == next {
            return false;
        }
        *scope = next;
        *list_scroll = None;
        self.refresh_search_after_edit();
        true
    }

    pub(crate) fn fit_wallpapers(&mut self, height: f32, font: f32) {
        if let Self::ListPanel {
            kind: ListKind::Wallpaper { visible_rows, .. },
            message,
            ..
        } = self
        {
            let capacity = ListBands::wallpaper_capacity(height, font);
            *visible_rows = capacity
                .saturating_sub(if message.is_empty() { 0 } else { 2 })
                .clamp(1, 12);
        }
    }

    /// Remove only the picker-owned leading decoration. An image name may
    /// contain exactly the same glyphs as the current marker or an icon.
    pub(crate) fn style_wallpapers(
        &self,
        parts: &mut OverlayParts,
        reserved: impl Fn(u32) -> bool,
    ) -> Vec<WallpaperRow> {
        let Some((
            ListKind::Wallpaper {
                scope,
                live_available,
                ..
            },
            rows,
            selected,
        )) = self.list_panel()
        else {
            return Vec::new();
        };
        let slice = self.rendered_panel_slice();
        let pos = if selected < rows.len() {
            selected + 1
        } else {
            0
        };
        parts.title = format!(
            "{}  ·  {pos}/{}",
            if scope == WallpaperScope::All {
                "Wallpapers"
            } else {
                scope.label()
            },
            rows.len()
        );
        let refresh_reserved = reserved(keys::KEY_F5);
        let speed_reserved = reserved(keys::KEY_F6);
        if refresh_reserved {
            parts.hint = parts
                .hint
                .replace("F5 refresh   ", "")
                .replace("F5 live    ", "");
        }
        if speed_reserved {
            parts.hint = parts.hint.replace("F6 speed    ", "");
        }
        if rows.is_empty() {
            return Vec::new();
        }
        if let Some(row) = rows.get(selected) {
            let key = row.key.as_str();
            let action = if key.starts_with("jwm-wallpaper:detail:") {
                Some("Information".to_owned())
            } else if wallpaper::WallpaperTarget::from_key(key).is_some() {
                Some("Enter next screen".to_owned())
            } else if wallpaper::is_effect_choice(key)
                || (wallpaper::is_control_choice(key)
                    && !crate::jwm::features::wallpaper_controls::is_choice(key))
            {
                if !live_available {
                    Some("Requires desktop compositor".to_owned())
                } else if wallpaper::is_effect_choice(key) {
                    Some(match self.wallpaper_target() {
                        wallpaper::WallpaperTarget::All => "Enter apply to all screens".into(),
                        wallpaper::WallpaperTarget::Output(name) => {
                            format!("Enter apply to {name}")
                        }
                    })
                } else {
                    None
                }
            } else if !wallpaper::is_control_choice(key)
                && matches!(
                    self.wallpaper_target(),
                    wallpaper::WallpaperTarget::Output(_)
                )
            {
                Some("Select All screens in Display".to_owned())
            } else {
                None
            };
            if let Some(action) = action {
                parts.hint = parts.hint.replacen("Enter apply", &action, 1);
            }
        }
        let mut styled = Vec::with_capacity(slice.rendered);
        for (item, row) in parts
            .items
            .iter_mut()
            .zip(rows.iter().skip(slice.first).take(slice.rendered))
        {
            let category = WallpaperScope::category(&row.key);
            let scene = wallpaper::choice_scene(&row.key).or_else(|| {
                row.key
                    .starts_with(crate::backend::compositor_common::sky_catalog::PREFIX)
                    .then_some("galaxy")
            });
            let text = row.text.as_str();
            let text = if text
                .starts_with(|ch: char| ch != '\u{f00c}' && ('\u{f000}'..='\u{f2ff}').contains(&ch))
            {
                text.split_once(' ').map_or(text, |(_, tail)| tail)
            } else {
                text
            };
            let current = text.starts_with("\u{f00c} ");
            let text = text
                .strip_prefix("\u{f00c} ")
                .or_else(|| text.strip_prefix("  "))
                .unwrap_or(text);
            let detail = match category {
                WallpaperScope::Images => std::path::Path::new(&row.key)
                    .extension()
                    .and_then(|v| v.to_str())
                    .unwrap_or("")
                    .to_ascii_uppercase(),
                WallpaperScope::Scenes => scene_detail_badge(&row.key, scene),
                _ => String::new(),
            };
            // Keep the unchanged search vocabulary in the source rows.
            // Show the distinguishing action before a narrow card truncates it.
            *item = match category {
                WallpaperScope::Motion => text
                    .strip_prefix("Global ")
                    .unwrap_or(text)
                    .replace("date-derived clock: ", "Clock · ")
                    .replace("solar spin: ", "Spin · ")
                    .replace("solar orbits: ", "Orbits · ")
                    .replace("lighting: ", "Lighting · "),
                WallpaperScope::Display
                    if refresh_reserved
                        && row.key == crate::jwm::features::wallpaper_controls::REFRESH =>
                {
                    text.trim_end_matches(" · F5").to_owned()
                }
                WallpaperScope::Display
                    if speed_reserved
                        && row.key == crate::jwm::features::wallpaper_controls::HEIC_DAY =>
                {
                    text.trim_end_matches(" · F6 cycle").to_owned()
                }
                WallpaperScope::Display if row.key.starts_with("jwm-wallpaper:image:mode:") => text
                    .strip_prefix("Global image sizing: ")
                    .unwrap_or(text)
                    .to_owned(),
                _ => text.to_owned(),
            };
            styled.push(WallpaperRow {
                category,
                current,
                scene,
                detail,
            });
        }
        styled
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wallpaper::WallpaperTarget;

    #[test]
    fn sky_search_resolves_identifiers_in_the_incremental_picker() {
        let config = crate::config::Config::default();
        for (query, id) in [
            ("Orion", "Ori"),
            ("猎户座", "Ori"),
            ("UMa", "UMa"),
            ("Sgr", "Sgr"),
            ("M42", "orion"),
            ("m1", "crab"),
            ("M 1", "crab"),
            ("M16", "eagle"),
            ("NGC3372", "carina"),
            ("NGC 6960", "veil"),
            ("马头星云", "horsehead"),
        ] {
            let mut panel = SystemUiState::wallpaper_picker(&[], "", "/");
            panel.set_wallpaper_astronomy_controls(config.behavior(), &[], &WallpaperTarget::All);
            panel.set_wallpaper_scope(WallpaperScope::Scenes);
            for c in query.chars() {
                panel.push_char(c);
            }
            let key = format!("jwm-wallpaper:sky:{id}");
            assert_eq!(
                panel.selected_wallpaper_choice(),
                Some(key.as_str()),
                "{query}"
            );
            if query == "M16" {
                panel.backspace();
                assert_eq!(
                    panel.selected_wallpaper_choice(),
                    Some("jwm-wallpaper:sky:crab")
                );
            }
            panel.set_wallpaper_scope(WallpaperScope::Images);
            assert_eq!(panel.selected_wallpaper_choice(), None);
            panel.set_wallpaper_scope(WallpaperScope::Scenes);
            let expected = if query == "M16" {
                "jwm-wallpaper:sky:crab"
            } else {
                &key
            };
            assert_eq!(panel.selected_wallpaper_choice(), Some(expected), "{query}");
        }
    }

    #[test]
    fn deleting_a_word_restores_the_exact_sky_destination_before_partial_matches() {
        let config = crate::config::Config::default();
        let mut panel = SystemUiState::wallpaper_picker(&[], "", "/");
        panel.set_wallpaper_astronomy_controls(config.behavior(), &[], &WallpaperTarget::All);
        panel.set_wallpaper_scope(WallpaperScope::Scenes);
        for ch in "M1 eagle".chars() {
            panel.push_char(ch);
        }
        assert_eq!(
            panel.selected_wallpaper_choice(),
            Some("jwm-wallpaper:sky:eagle")
        );
        panel.delete_search_word(&crate::jwm::features::ClipboardHistory::new());
        assert_eq!(panel.search_query(), Some("M1 "));
        assert_eq!(
            panel.selected_wallpaper_choice(),
            Some("jwm-wallpaper:sky:crab")
        );
    }

    #[test]
    fn wallpaper_scope_keeps_query_display_and_full_library_across_refresh() {
        let images = ["/a/moon.png".into(), "/b/sky.heic".into()];
        let mut panel = SystemUiState::wallpaper_picker(&images, "/b/sky.heic", "/a");
        let target = WallpaperTarget::Output("DP-1".into());
        let config = crate::config::CONFIG.load();
        panel.set_wallpaper_astronomy_controls(
            config.behavior(),
            &["DP-1".into(), "DP-2".into()],
            &target,
        );
        panel.set_wallpaper_scope(WallpaperScope::Images);
        assert_eq!(panel.selected_wallpaper(), Some("/b/sky.heic"));
        for c in "moon".chars() {
            panel.push_char(c);
        }
        assert_eq!(panel.selected_wallpaper(), Some("/a/moon.png"));
        panel.set_wallpaper_scope(WallpaperScope::Scenes);
        assert_eq!(panel.selected_wallpaper_choice(), Some("jwm-effect:moon"));
        assert_eq!(panel.selected_wallpaper(), None);
        panel.refresh_wallpaper_picker(&images, "/b/sky.heic", "/a", String::new());
        assert_eq!(panel.wallpaper_scope(), Some(WallpaperScope::Scenes));
        assert_eq!(panel.search_query(), Some("moon"));
        assert_eq!(panel.selected_wallpaper_choice(), Some("jwm-effect:moon"));
        assert_eq!(panel.wallpaper_target(), target);
        assert_eq!(
            panel.wallpaper_image_paths(),
            ["/a/moon.png", "/b/sky.heic"]
        );
        panel.set_wallpaper_scope(WallpaperScope::Images);
        panel.push_char('x');
        assert_eq!(panel.selected_wallpaper_choice(), None);
        panel.clear_search_query();
        assert_eq!(panel.overlay_parts().scroll.unwrap().total, 2);
        panel.set_wallpaper_scope(WallpaperScope::Motion);
        assert!(
            panel
                .selected_wallpaper_choice()
                .unwrap()
                .starts_with("jwm-wallpaper:")
        );
        panel.set_wallpaper_scope(WallpaperScope::Display);
        assert!(
            panel
                .selected_wallpaper_choice()
                .unwrap()
                .starts_with("jwm-wallpaper:target:")
        );
    }

    #[test]
    fn wallpaper_style_preserves_literal_filename_and_aligns_fractional_scroll() {
        let current = "/a/\u{f00c} example.png";
        let mut paths = vec![current.into()];
        paths.extend((0..24).map(|n| std::path::PathBuf::from(format!("/a/sky-{n}.jpg"))));
        let mut panel = SystemUiState::wallpaper_picker(&paths, current, "/a");
        panel.set_wallpaper_scope(WallpaperScope::Images);
        panel.fit_wallpapers(420., 22.);
        let mut parts = panel.overlay_parts();
        let meta = panel.style_wallpapers(&mut parts, |_| false);
        assert_eq!(parts.items[0], "\u{f00c} example.png");
        assert!(meta[0].current);
        assert_eq!(meta[0].detail, "PNG");
        assert!(meta.len() < 12);
        assert_eq!(panel.scroll_list(1.5), Some(true));
        let mut parts = panel.overlay_parts();
        let meta = panel.style_wallpapers(&mut parts, |_| false);
        assert_eq!(meta.len(), parts.items.len());
        assert_eq!(parts.items[0], "sky-0.jpg");
        assert!(meta.iter().all(|row| !row.current && row.detail == "JPG"));
        panel.set_wallpaper_scope(WallpaperScope::Scenes);
        assert_eq!(panel.overlay_parts().scroll.unwrap().first, 0);
    }

    #[test]
    fn wallpaper_settings_keep_visible_rows_still_and_suppress_reserved_keys() {
        let mut panel = SystemUiState::wallpaper_picker(&[], "", "/a");
        panel.set_wallpaper_astronomy_controls(
            crate::config::CONFIG.load().behavior(),
            &[],
            &WallpaperTarget::All,
        );
        for scope in [WallpaperScope::Motion, WallpaperScope::Display] {
            panel.set_wallpaper_scope(scope);
            panel.move_selection(1);
            let mut parts = panel.overlay_parts();
            assert_eq!(parts.scroll.unwrap().first, 0);
            assert_eq!(parts.selected, Some(1));
            panel.style_wallpapers(&mut parts, |key| matches!(key, keys::KEY_F5 | keys::KEY_F6));
            assert!(!parts.hint.contains("F5"));
            assert!(
                parts
                    .items
                    .iter()
                    .all(|label| !label.contains("F5") && !label.contains("F6"))
            );
        }
    }

    #[test]
    fn celestial_scene_rows_show_reference_badges() {
        assert_eq!(
            scene_detail_badge("jwm-effect:earth", Some("earth")),
            "Live · 6,371 km"
        );
        assert_eq!(
            scene_detail_badge("jwm-effect:solar-system", Some("solar-system")),
            "Live · 8+6"
        );
        assert_eq!(
            scene_detail_badge("jwm-effect:galaxy", Some("galaxy")),
            "Live · 12 Deep-Sky"
        );
        assert_eq!(
            scene_detail_badge("jwm-wallpaper:sky:orion", Some("galaxy")),
            "M42"
        );
    }

    #[test]
    fn wallpaper_first_view_starts_with_images_and_keeps_settings_reachable() {
        let mut panel =
            SystemUiState::wallpaper_picker(&["/a/seas.png".into()], "/a/seas.png", "/a");
        panel.set_wallpaper_astronomy_controls(
            crate::config::CONFIG.load().behavior(),
            &[],
            &WallpaperTarget::All,
        );
        let mut parts = panel.overlay_parts();
        let meta = panel.style_wallpapers(&mut parts, |_| false);
        assert_eq!(parts.items[0], "seas.png");
        assert_eq!(parts.selected, Some(0));
        assert_eq!(meta[1].scene, Some("earth"));
        assert_eq!(panel.select_visible_row(1), Some(true));
        assert_eq!(
            panel.selected_wallpaper_choice(),
            Some(wallpaper::ASTRONOMY_CHOICE)
        );
        panel.jump_selection(false);
        assert_eq!(
            panel.selected_wallpaper_choice(),
            Some("jwm-wallpaper:target:all")
        );
    }
}
