//! Appearance preview ownership. A newer publication invalidates rollback and
//! saving; owned keys never restore an unrelated setting or frontend override.
use crate::config::Config;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub(crate) const OWNED_KEYS: &[&str] = &[
    "appearance.ui_theme",
    "appearance.system_ui_font",
    "appearance.ui_surface_opacity",
    "appearance.control_center_solid",
    "appearance.ui_density",
    "appearance.gap_px",
    "appearance.status_bar_height",
    "appearance.status_bar_padding",
    "animation.enabled",
    "behavior.blur_enabled",
    "behavior.blur_strength",
    "behavior.shadow_enabled",
    "behavior.border_glow_enabled",
];
pub(crate) const PRESETS: &[(&str, &str)] = &[
    (
        "@density:compact",
        "Density · Compact (28 px bar / 4 px gaps)",
    ),
    (
        "@density:comfortable",
        "Density · Comfortable (36 px bar / 8 px gaps)",
    ),
    (
        "@density:spacious",
        "Density · Spacious (44 px bar / 12 px gaps)",
    ),
    ("@font:11", "Font · Sans 11"),
    ("@font:14", "Font · Sans 14"),
    ("@font:18", "Font · Sans 18 · large text"),
    ("@font:20", "Font · Sans 20 · extra large"),
    ("@surface:0.85", "Surface opacity · 85% · text stays opaque"),
    ("@surface:0.95", "Surface opacity · 95% · text stays opaque"),
    ("@surface:1", "Surface opacity · 100% · authored coverage"),
    ("@control-center:solid", "Control Center background · Solid"),
    (
        "@control-center:theme",
        "Control Center background · Theme default",
    ),
    ("@motion:reduced", "Motion · Reduced"),
    ("@motion:normal", "Motion · Normal"),
    (
        "@effects:low",
        "Effects · Low cost (Paper / no blur / shadow / glow)",
    ),
    (
        "@effects:balanced",
        "Effects · Balanced (blur 2 / shadow / glow)",
    ),
    ("@effects:rich", "Effects · Rich (blur 4 / shadow / glow)"),
    ("@save", "Save all previewed settings · Ctrl+S"),
    ("@keep", "Keep preview · this session only"),
    ("@cancel", "Revert preview · Esc"),
];

pub(crate) fn changes_for_choice(choice: &str) -> Result<Vec<(String, Value)>, String> {
    let changes: Vec<(&str, Value)> = match choice {
        theme if crate::config::KNOWN_UI_THEMES.contains(&theme) => {
            vec![("appearance.ui_theme", json!(theme))]
        }
        "@density:compact" => vec![
            ("appearance.ui_density", json!(0.8)),
            ("appearance.status_bar_height", json!(28)),
            ("appearance.status_bar_padding", json!(2)),
            ("appearance.gap_px", json!(4)),
        ],
        "@density:comfortable" => vec![
            ("appearance.ui_density", json!(1.0)),
            ("appearance.status_bar_height", json!(36)),
            ("appearance.status_bar_padding", json!(4)),
            ("appearance.gap_px", json!(8)),
        ],
        "@density:spacious" => vec![
            ("appearance.ui_density", json!(1.2)),
            ("appearance.status_bar_height", json!(44)),
            ("appearance.status_bar_padding", json!(6)),
            ("appearance.gap_px", json!(12)),
        ],
        "@font:11" => vec![("appearance.system_ui_font", json!("Sans 11"))],
        "@font:14" => vec![("appearance.system_ui_font", json!("Sans 14"))],
        "@font:18" => vec![("appearance.system_ui_font", json!("Sans 18"))],
        "@font:20" => vec![("appearance.system_ui_font", json!("Sans 20"))],
        "@surface:0.85" => vec![("appearance.ui_surface_opacity", json!(0.85))],
        "@surface:0.95" => vec![("appearance.ui_surface_opacity", json!(0.95))],
        "@surface:1" => vec![("appearance.ui_surface_opacity", json!(1.0))],
        "@control-center:solid" => vec![("appearance.control_center_solid", json!(true))],
        "@control-center:theme" => vec![("appearance.control_center_solid", json!(false))],
        "@motion:reduced" => vec![("animation.enabled", json!(false))],
        "@motion:normal" => vec![("animation.enabled", json!(true))],
        "@effects:low" => vec![
            ("appearance.ui_theme", json!("paper")),
            ("behavior.blur_enabled", json!(false)),
            ("behavior.blur_strength", json!(0)),
            ("behavior.shadow_enabled", json!(false)),
            ("behavior.border_glow_enabled", json!(false)),
        ],
        "@effects:balanced" | "@effects:rich" => vec![
            ("behavior.blur_enabled", json!(true)),
            (
                "behavior.blur_strength",
                json!(if choice == "@effects:rich" { 4 } else { 2 }),
            ),
            ("behavior.shadow_enabled", json!(true)),
            ("behavior.border_glow_enabled", json!(true)),
        ],
        _ => return Err("No appearance preset is selected".into()),
    };
    Ok(changes
        .into_iter()
        .map(|(key, value)| (key.into(), value))
        .collect())
}

/// Composite presets match only when every required setting matches.
/// Configuration floats round through f32, so compare numeric values at that precision.
pub(crate) fn matches_choice(values: &BTreeMap<String, Value>, key: &str) -> bool {
    changes_for_choice(key).is_ok_and(|changes| {
        changes.iter().all(|(key, expected)| {
            values
                .get(key)
                .is_some_and(|actual| match (actual.as_f64(), expected.as_f64()) {
                    (Some(actual), Some(expected)) => actual as f32 == expected as f32,
                    _ => actual == expected,
                })
        })
    })
}

pub(crate) struct ThemePreview {
    originals: BTreeMap<String, Value>,
    applied: Arc<Config>,
    disk_baseline: Option<Arc<str>>,
}
impl std::fmt::Debug for ThemePreview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThemePreview")
            .field("owned_keys", &self.originals.keys())
            .field("applied_theme", &self.applied.ui_theme())
            .finish_non_exhaustive()
    }
}
impl ThemePreview {
    #[cfg(test)]
    pub(crate) fn new(original: String, applied: Arc<Config>) -> Self {
        Self {
            originals: BTreeMap::from([("appearance.ui_theme".into(), json!(original))]),
            applied,
            disk_baseline: None,
        }
    }
    /// Prepare a replacement without consuming the active preview. Callers publish
    /// both returned values only on success, preserving cancellation after errors.
    pub(crate) fn stage(
        previous: Option<&Self>,
        current: Arc<Config>,
        changes: &[(String, Value)],
        disk_baseline: Option<String>,
    ) -> Result<(Arc<Config>, Self), String> {
        let mut preview = match previous {
            Some(preview) if preview.owns(&current) => Self {
                originals: preview.originals.clone(),
                applied: current.clone(),
                disk_baseline: preview.disk_baseline.clone(),
            },
            Some(_) => return Err("Appearance changed elsewhere; close this preview and reopen settings before editing".into()),
            None => Self {
                originals: BTreeMap::new(),
                applied: current.clone(),
                disk_baseline: disk_baseline.map(Arc::from),
            },
        };
        let values = current.appearance_values();
        for (key, _) in changes {
            if !OWNED_KEYS.contains(&key.as_str()) {
                return Err(format!("Appearance preview does not own {key}"));
            }
            if !preview.originals.contains_key(key) {
                preview.originals.insert(
                    key.clone(),
                    values
                        .get(key)
                        .cloned()
                        .ok_or_else(|| format!("Unknown appearance key {key}"))?,
                );
            }
        }
        let mut candidate = (*current).clone();
        candidate.set_values(changes)?;
        let applied = Arc::new(candidate);
        preview.applied = applied.clone();
        Ok((applied, preview))
    }
    /// Count edited setting groups, ignoring keys returned to their original value.
    pub(crate) fn changed_group_count(&self) -> usize {
        let values = self.applied.appearance_values();
        self.originals
            .iter()
            .filter(|(key, original)| values.get(*key) != Some(*original))
            .filter_map(|(key, _)| match key.as_str() {
                "appearance.ui_theme" => Some("theme"),
                "appearance.ui_density"
                | "appearance.gap_px"
                | "appearance.status_bar_height"
                | "appearance.status_bar_padding" => Some("density"),
                "appearance.system_ui_font" => Some("font"),
                "appearance.ui_surface_opacity" => Some("opacity"),
                "appearance.control_center_solid" => Some("control-center"),
                "animation.enabled" => Some("motion"),
                "behavior.blur_enabled"
                | "behavior.blur_strength"
                | "behavior.shadow_enabled"
                | "behavior.border_glow_enabled" => Some("effects"),
                _ => None,
            })
            .collect::<BTreeSet<_>>()
            .len()
    }

    pub(crate) fn owns(&self, current: &Arc<Config>) -> bool {
        Arc::ptr_eq(&self.applied, current)
    }
    pub(crate) fn rollback_changes(&self, current: &Arc<Config>) -> Option<Vec<(String, Value)>> {
        self.owns(current).then(|| {
            self.originals
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        })
    }
    pub(crate) fn staged_changes(
        &self,
        current: &Arc<Config>,
    ) -> Result<Vec<(String, Value)>, String> {
        if !self.owns(current) {
            return Err("Appearance changed elsewhere; newer settings were retained".into());
        }
        let values = current.appearance_values();
        self.originals
            .keys()
            .map(|key| {
                values
                    .get(key)
                    .cloned()
                    .map(|v| (key.clone(), v))
                    .ok_or_else(|| format!("Appearance key disappeared: {key}"))
            })
            .collect()
    }
    pub(crate) fn disk_baseline(&self) -> Option<&str> {
        self.disk_baseline.as_deref()
    }
    #[cfg(test)]
    pub(crate) fn rollback_theme(&self, current: &Arc<Config>) -> Option<&str> {
        self.owns(current)
            .then(|| {
                self.originals
                    .get("appearance.ui_theme")
                    .and_then(Value::as_str)
            })
            .flatten()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn appearance_snapshot_preserves_values_and_matches_complete_presets() {
        let mut config = Config::default();
        config
            .set_values(&changes_for_choice("@density:compact").unwrap())
            .unwrap();
        let values = config.appearance_values();
        assert_eq!(values.len(), OWNED_KEYS.len());
        for key in OWNED_KEYS {
            assert_eq!(values.get(*key), config.value_at(key).as_ref());
        }
        assert!(matches_choice(&values, "@density:compact"));
        assert!(!matches_choice(&values, "@density:comfortable"));
        assert!(!matches_choice(&values, "@save"));
        let mut partial = values.clone();
        partial.remove("appearance.status_bar_padding");
        assert!(!matches_choice(&partial, "@density:compact"));
        let mut mixed = values;
        mixed.insert("appearance.gap_px".into(), json!(8));
        assert!(!matches_choice(&mixed, "@density:compact"));
        config
            .set_values(&changes_for_choice("@effects:rich").unwrap())
            .unwrap();
        let mut effects = config.appearance_values();
        assert!(matches_choice(&effects, "@effects:rich"));
        effects.insert("behavior.shadow_enabled".into(), json!(false));
        assert!(!matches_choice(&effects, "@effects:rich"));
        config
            .set_values(&changes_for_choice("@surface:0.85").unwrap())
            .unwrap();
        assert!(matches_choice(&config.appearance_values(), "@surface:0.85"));
    }

    #[test]
    fn failed_updates_preserve_preview_ownership_baseline_and_rollback() {
        let baseline = Arc::new(Config::default());
        let (current, preview) = ThemePreview::stage(
            None,
            baseline.clone(),
            &changes_for_choice("@font:18").unwrap(),
            Some("original disk content".into()),
        )
        .unwrap();
        let rollback = preview.rollback_changes(&current).unwrap();
        for changes in [
            vec![
                ("appearance.gap_px".into(), json!(3)),
                ("behavior.wallpaper".into(), json!("bad")),
            ],
            vec![
                ("appearance.gap_px".into(), json!(3)),
                ("appearance.ui_density".into(), json!(-1)),
            ],
        ] {
            assert!(
                ThemePreview::stage(
                    Some(&preview),
                    current.clone(),
                    &changes,
                    Some("replacement".into())
                )
                .is_err()
            );
            assert!(preview.owns(&current));
            assert_eq!(preview.disk_baseline(), Some("original disk content"));
            assert_eq!(preview.rollback_changes(&current), Some(rollback.clone()));
            assert_eq!(preview.changed_group_count(), 1);
            assert_eq!(current.gap_px(), baseline.gap_px());
        }
        let newer = Arc::new((*current).clone());
        assert!(ThemePreview::stage(Some(&preview), newer.clone(), &[], None).is_err());
        assert!(preview.owns(&current));
        assert!(!preview.owns(&newer));
        let (next, next_preview) = ThemePreview::stage(
            Some(&preview),
            current,
            &changes_for_choice("@surface:0.85").unwrap(),
            None,
        )
        .unwrap();
        let mut restored = (*next).clone();
        restored
            .set_values(&next_preview.rollback_changes(&next).unwrap())
            .unwrap();
        assert_eq!(restored.system_ui_font(), baseline.system_ui_font());
        assert_eq!(restored.ui_surface_opacity(), baseline.ui_surface_opacity());
        assert_eq!(next_preview.disk_baseline(), Some("original disk content"));
    }

    #[test]
    fn edited_groups_deduplicate_density_and_effects_and_disappear_when_reverted() {
        let baseline = Arc::new(Config::default());
        let boolean_flip = |key: &str| json!(!baseline.value_at(key).unwrap().as_bool().unwrap());
        let changes = vec![
            (
                "appearance.ui_theme".into(),
                json!(if baseline.ui_theme() == "paper" {
                    "nord"
                } else {
                    "paper"
                }),
            ),
            (
                "appearance.ui_density".into(),
                json!(
                    if baseline.value_at("appearance.ui_density") == Some(json!(0.8)) {
                        1.2
                    } else {
                        0.8
                    }
                ),
            ),
            ("appearance.gap_px".into(), json!(baseline.gap_px() + 1)),
            ("appearance.status_bar_height".into(), json!(44)),
            ("appearance.status_bar_padding".into(), json!(6)),
            (
                "appearance.system_ui_font".into(),
                json!(if baseline.system_ui_font() == "Sans 14" {
                    "Sans 18"
                } else {
                    "Sans 14"
                }),
            ),
            (
                "appearance.ui_surface_opacity".into(),
                json!(if baseline.ui_surface_opacity() == 0.85 {
                    0.95
                } else {
                    0.85
                }),
            ),
            (
                "appearance.control_center_solid".into(),
                boolean_flip("appearance.control_center_solid"),
            ),
            (
                "animation.enabled".into(),
                boolean_flip("animation.enabled"),
            ),
            (
                "behavior.blur_enabled".into(),
                boolean_flip("behavior.blur_enabled"),
            ),
            (
                "behavior.shadow_enabled".into(),
                boolean_flip("behavior.shadow_enabled"),
            ),
            (
                "behavior.border_glow_enabled".into(),
                boolean_flip("behavior.border_glow_enabled"),
            ),
        ];
        let (current, preview) =
            ThemePreview::stage(None, baseline.clone(), &changes, None).unwrap();
        assert_eq!(preview.changed_group_count(), 7);
        let restore = preview.rollback_changes(&current).unwrap();
        let (restored, reverted) =
            ThemePreview::stage(Some(&preview), current, &restore, None).unwrap();
        assert_eq!(reverted.changed_group_count(), 0);
        assert!(reverted.owns(&restored));
        assert!(!reverted.rollback_changes(&restored).unwrap().is_empty());
    }

    #[test]
    fn extra_large_font_preset_reaches_the_supported_rendering_limit() {
        let changes = changes_for_choice("@font:20").unwrap();
        assert_eq!(
            changes,
            vec![("appearance.system_ui_font".to_string(), json!("Sans 20"))]
        );
        assert_eq!(
            crate::backend::compositor_font::ui_font_pixel_size("Sans 20"),
            32.0
        );
    }

    #[test]
    fn solid_control_center_is_opt_in_and_has_isolated_rollback() {
        let baseline = Arc::new(Config::default());
        assert!(!baseline.control_center_solid());
        let changes = changes_for_choice("@control-center:solid").unwrap();
        assert_eq!(
            changes,
            vec![("appearance.control_center_solid".to_string(), json!(true))]
        );
        let (staged, preview) =
            ThemePreview::stage(None, baseline.clone(), &changes, None).unwrap();
        assert!(staged.control_center_solid());
        assert_eq!(staged.ui_surface_opacity(), baseline.ui_surface_opacity());
        assert_eq!(staged.ui_theme(), baseline.ui_theme());
        assert_eq!(
            preview.rollback_changes(&staged),
            Some(vec![(
                "appearance.control_center_solid".to_string(),
                json!(false)
            )])
        );
        assert!(
            preview
                .rollback_changes(&Arc::new((*staged).clone()))
                .is_none()
        );
    }

    #[test]
    fn cancel_restores_only_the_revision_owned_by_the_preview() {
        let applied = Arc::new(Config::default());
        let preview = ThemePreview::new("paper".into(), applied.clone());
        assert_eq!(preview.rollback_theme(&applied), Some("paper"));
        let newer = Arc::new((*applied).clone());
        assert_eq!(preview.rollback_changes(&newer), None);
    }
    #[test]
    fn successive_presets_restore_owned_fields_without_touching_frontend_defaults() {
        let baseline = Arc::new(Config::default());
        let original_gap = baseline.gap_px();
        let font = baseline.system_ui_font().to_owned();
        let (first, preview) = ThemePreview::stage(
            None,
            baseline.clone(),
            &changes_for_choice("@density:compact").unwrap(),
            None,
        )
        .unwrap();
        let (second, preview) = ThemePreview::stage(
            Some(&preview),
            first,
            &changes_for_choice("@font:18").unwrap(),
            None,
        )
        .unwrap();
        assert_eq!(second.system_ui_font(), "Sans 18");
        assert_eq!(second.gap_px(), 4);
        let mut reverted = (*second).clone();
        reverted
            .set_values(&preview.rollback_changes(&second).unwrap())
            .unwrap();
        assert_eq!(reverted.system_ui_font(), font);
        assert_eq!(reverted.gap_px(), original_gap);
        let mut other = (*second).clone();
        other.set_value("appearance.gap_px", &json!(31)).unwrap();
        assert!(preview.rollback_changes(&Arc::new(other)).is_none());
    }
    #[test]
    fn invalid_or_unowned_stage_cannot_publish_partial_values() {
        let baseline = Arc::new(Config::default());
        assert!(
            ThemePreview::stage(
                None,
                baseline.clone(),
                &[
                    ("appearance.gap_px".into(), json!(3)),
                    ("behavior.wallpaper".into(), json!("/tmp/nope"))
                ],
                None
            )
            .is_err()
        );
        assert_eq!(baseline.gap_px(), Config::default().gap_px());
    }
}

#[cfg(test)]
mod preset_validation_tests {
    use super::*;
    #[test]
    fn every_concrete_appearance_preset_is_an_atomic_valid_config_batch() {
        for (key, _) in PRESETS {
            if ["@save", "@keep", "@cancel"].contains(key) {
                continue;
            }
            let mut config = Config::default();
            config
                .set_values(&changes_for_choice(key).unwrap())
                .unwrap_or_else(|e| panic!("{key}: {e}"));
        }
        let mut low = Config::default();
        low.set_values(&changes_for_choice("@effects:low").unwrap())
            .unwrap();
        assert_eq!(low.ui_theme(), "paper");
        assert!(!low.behavior().blur_enabled);
    }
}
