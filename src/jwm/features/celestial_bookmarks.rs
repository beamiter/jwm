//! Session-only 3D celestial scene/camera bookmarks with bounded storage and
//! atomic configuration restoration.

use crate::config::{AstronomyOutputConfig, BehaviorConfig};
use serde::Serialize;
use std::collections::BTreeMap;

pub const MAX_CELESTIAL_BOOKMARKS: usize = 32;
pub const MAX_BOOKMARK_NAME_BYTES: usize = 64;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CelestialBookmark {
    pub name: String,
    pub effect: String,
    pub scene: String,
    pub layout: String,
    pub presentation: String,
    pub outputs: BTreeMap<String, AstronomyOutputConfig>,
    pub earth_latitude: f64,
    pub earth_longitude: f64,
    pub earth_roll: f64,
    pub earth_view: String,
    pub moon_view: String,
    pub galaxy_guide: String,
    pub solar_orbit_mode: String,
    pub solar_time_scale: f64,
    pub solar_time_offset_days: f64,
    pub solar_spin_speed: f64,
}

impl CelestialBookmark {
    pub fn capture(name: String, behavior: &BehaviorConfig) -> Result<Self, String> {
        let name = validate_bookmark_name(&name)?;
        Ok(Self {
            name,
            effect: behavior.wallpaper_effect.clone(),
            scene: behavior.wallpaper_astronomy_scene.clone(),
            layout: behavior.wallpaper_astronomy_layout.clone(),
            presentation: behavior.wallpaper_astronomy_presentation.clone(),
            outputs: behavior.wallpaper_astronomy_outputs.clone(),
            earth_latitude: behavior.wallpaper_earth_latitude,
            earth_longitude: behavior.wallpaper_earth_longitude,
            earth_roll: behavior.wallpaper_earth_roll,
            earth_view: behavior.wallpaper_earth_view.clone(),
            moon_view: behavior.wallpaper_moon_view.clone(),
            galaxy_guide: behavior.wallpaper_galaxy_guide.clone(),
            solar_orbit_mode: behavior.wallpaper_solar_orbit_mode.clone(),
            solar_time_scale: behavior.wallpaper_solar_time_scale,
            solar_time_offset_days: behavior.wallpaper_solar_time_offset_days,
            solar_spin_speed: behavior.wallpaper_solar_spin_speed,
        })
    }

    /// Build a validated batch of config updates to restore this bookmark atomically.
    pub fn to_config_changes(&self) -> Vec<(String, serde_json::Value)> {
        use serde_json::json;
        vec![
            ("behavior.wallpaper_effect".into(), json!(self.effect)),
            (
                "behavior.wallpaper_astronomy_scene".into(),
                json!(self.scene),
            ),
            (
                "behavior.wallpaper_astronomy_layout".into(),
                json!(self.layout),
            ),
            (
                "behavior.wallpaper_astronomy_presentation".into(),
                json!(self.presentation),
            ),
            (
                "behavior.wallpaper_astronomy_outputs".into(),
                json!(self.outputs),
            ),
            (
                "behavior.wallpaper_earth_latitude".into(),
                json!(self.earth_latitude),
            ),
            (
                "behavior.wallpaper_earth_longitude".into(),
                json!(self.earth_longitude),
            ),
            (
                "behavior.wallpaper_earth_roll".into(),
                json!(self.earth_roll),
            ),
            (
                "behavior.wallpaper_earth_view".into(),
                json!(self.earth_view),
            ),
            ("behavior.wallpaper_moon_view".into(), json!(self.moon_view)),
            (
                "behavior.wallpaper_galaxy_guide".into(),
                json!(self.galaxy_guide),
            ),
            (
                "behavior.wallpaper_solar_orbit_mode".into(),
                json!(self.solar_orbit_mode),
            ),
            (
                "behavior.wallpaper_solar_time_scale".into(),
                json!(self.solar_time_scale),
            ),
            (
                "behavior.wallpaper_solar_time_offset_days".into(),
                json!(self.solar_time_offset_days),
            ),
            (
                "behavior.wallpaper_solar_spin_speed".into(),
                json!(self.solar_spin_speed),
            ),
        ]
    }
}

pub fn validate_bookmark_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("bookmark name must not be empty".into());
    }
    if trimmed.len() > MAX_BOOKMARK_NAME_BYTES {
        return Err(format!(
            "bookmark name exceeds {MAX_BOOKMARK_NAME_BYTES} bytes"
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err("bookmark name must not contain control characters".into());
    }
    Ok(trimmed.to_owned())
}

#[derive(Clone, Debug, Default)]
pub struct CelestialBookmarkStore {
    entries: Vec<CelestialBookmark>,
}

impl CelestialBookmarkStore {
    pub fn save(
        &mut self,
        name: &str,
        behavior: &BehaviorConfig,
    ) -> Result<&CelestialBookmark, String> {
        let bookmark = CelestialBookmark::capture(name.to_owned(), behavior)?;
        if let Some(pos) = self.entries.iter().position(|b| b.name == bookmark.name) {
            self.entries[pos] = bookmark;
            return Ok(&self.entries[pos]);
        }
        if self.entries.len() >= MAX_CELESTIAL_BOOKMARKS {
            return Err(format!(
                "maximum of {MAX_CELESTIAL_BOOKMARKS} celestial bookmarks reached"
            ));
        }
        self.entries.push(bookmark);
        Ok(self.entries.last().unwrap())
    }

    pub fn get(&self, name: &str) -> Result<&CelestialBookmark, String> {
        let name = validate_bookmark_name(name)?;
        self.entries
            .iter()
            .find(|b| b.name == name)
            .ok_or_else(|| format!("celestial bookmark '{name}' not found"))
    }

    pub fn delete(&mut self, name: &str) -> Result<bool, String> {
        let name = validate_bookmark_name(name)?;
        let before = self.entries.len();
        self.entries.retain(|b| b.name != name);
        Ok(self.entries.len() != before)
    }

    pub fn list(&self) -> &[CelestialBookmark] {
        &self.entries
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn bookmarks_enforce_name_validation_bounds_and_roundtrip_config() {
        let mut store = CelestialBookmarkStore::default();
        let mut cfg = Config::default();
        cfg.set_values(&[
            (
                "behavior.wallpaper_effect".into(),
                serde_json::json!("astronomy"),
            ),
            (
                "behavior.wallpaper_astronomy_scene".into(),
                serde_json::json!("saturn"),
            ),
            (
                "behavior.wallpaper_astronomy_presentation".into(),
                serde_json::json!("illustrative"),
            ),
        ])
        .unwrap();

        assert!(store.save("", cfg.behavior()).is_err());
        assert!(store.save("bad\nname", cfg.behavior()).is_err());
        assert!(
            store
                .save(&"a".repeat(MAX_BOOKMARK_NAME_BYTES + 1), cfg.behavior())
                .is_err()
        );

        let saved = store.save("  saturn-hero  ", cfg.behavior()).unwrap();
        assert_eq!(saved.name, "saturn-hero");
        assert_eq!(saved.scene, "saturn");

        let mut restored = Config::default();
        let changes = store.get("saturn-hero").unwrap().to_config_changes();
        restored.set_values(&changes).unwrap();
        assert_eq!(restored.behavior().wallpaper_effect, "astronomy");
        assert_eq!(restored.behavior().wallpaper_astronomy_scene, "saturn");
        assert_eq!(
            restored.behavior().wallpaper_astronomy_presentation,
            "illustrative"
        );

        // Up to MAX_CELESTIAL_BOOKMARKS allowed; overwriting existing name succeeds.
        for i in 1..MAX_CELESTIAL_BOOKMARKS {
            store.save(&format!("slot-{i}"), cfg.behavior()).unwrap();
        }
        assert_eq!(store.list().len(), MAX_CELESTIAL_BOOKMARKS);
        assert!(store.save("overflow", cfg.behavior()).is_err());
        assert!(store.save("saturn-hero", cfg.behavior()).is_ok());

        assert!(store.delete("saturn-hero").unwrap());
        assert!(!store.delete("saturn-hero").unwrap());
        assert!(store.get("saturn-hero").is_err());
    }
}
