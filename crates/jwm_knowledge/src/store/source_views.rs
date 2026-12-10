//! Saved source-browser filters scoped to a knowledge space.

use super::{Result, SpaceId, Store, StoreError, label};
use rusqlite::{TransactionBehavior, params};

const MAX_VIEWS: i64 = 64;
const MAX_SETTINGS_BYTES: usize = 16 * 1024;

pub(super) const SCHEMA_V13: &str = "
CREATE TABLE IF NOT EXISTS source_views (
    space_id INTEGER NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
    name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 128),
    settings TEXT NOT NULL CHECK (length(CAST(settings AS BLOB)) <= 16384),
    PRIMARY KEY (space_id, name)
) STRICT, WITHOUT ROWID;
";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceView {
    pub name: String,
    pub settings: String,
}

fn view_name(name: &str) -> Result<&str> {
    let name = label(name)?;
    if name.chars().count() > 128 {
        return Err(StoreError::Invalid(
            "A saved source view name can contain up to 128 characters",
        ));
    }
    Ok(name)
}

impl Store {
    pub fn source_views(&self, space: SpaceId) -> Result<Vec<SourceView>> {
        let mut query = self
            .0
            .prepare("SELECT name,settings FROM source_views WHERE space_id=? ORDER BY name")?;
        Ok(query
            .query_map([space.0], |row| {
                Ok(SourceView {
                    name: row.get(0)?,
                    settings: row.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Save or update a named filter snapshot without touching source files.
    pub fn create_source_view(&mut self, space: SpaceId, name: &str, settings: &str) -> Result<()> {
        let name = view_name(name)?;
        if settings.len() > MAX_SETTINGS_BYTES {
            return Err(StoreError::Invalid("Source view settings exceed 16 KiB"));
        }
        let parsed: serde_json::Value = serde_json::from_str(settings)
            .map_err(|_| StoreError::Invalid("Source view settings must be a JSON object"))?;
        if !parsed.is_object() {
            return Err(StoreError::Invalid(
                "Source view settings must be a JSON object",
            ));
        }
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Keep the count check and replacement under the same writer transaction.
        if !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM source_views WHERE space_id=? AND name=?)",
            params![space.0, name],
            |row| row.get::<_, bool>(0),
        )? && tx.query_row(
            "SELECT count(*) FROM source_views WHERE space_id=?",
            [space.0],
            |row| row.get::<_, i64>(0),
        )? >= MAX_VIEWS
        {
            return Err(StoreError::Invalid(
                "A knowledge space can have up to 64 saved source views",
            ));
        }
        tx.execute(
            "INSERT INTO source_views(space_id,name,settings) VALUES (?,?,?)
            ON CONFLICT(space_id,name) DO UPDATE SET settings=excluded.settings",
            params![space.0, name, settings],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn remove_source_view(&self, space: SpaceId, name: &str) -> Result<()> {
        let name = view_name(name)?;
        self.0.execute(
            "DELETE FROM source_views WHERE space_id=? AND name=?",
            params![space.0, name],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn saved_source_views_validate_settings_and_preserve_scoped_filters_on_reopen_and_export() {
        let directory = std::env::temp_dir().join(format!(
            "jwm-source-views-{}",
            crate::markdown::new_id().unwrap()
        ));
        let mut store = Store::at(&directory).unwrap();
        let space = store.create_space("Research").unwrap();
        let other = store.create_space("Other").unwrap();
        let settings = r#"{"kind":"video","filter":"teleop","age_days":7,"mark_filter":"starred"}"#;
        store
            .create_source_view(space, "Recent teleop", settings)
            .unwrap();
        assert!(store.source_views(other).unwrap().is_empty());
        assert!(store.create_source_view(space, "Invalid", "[]").is_err());
        assert!(store.create_source_view(space, "Invalid", "{").is_err());
        assert!(
            store
                .create_source_view(
                    space,
                    "Invalid",
                    &format!("{{\"filter\":\"{}\"}}", "x".repeat(MAX_SETTINGS_BYTES))
                )
                .is_err()
        );
        drop(store);
        let mut store = Store::at(&directory).unwrap();
        assert_eq!(
            store.source_views(space).unwrap(),
            vec![SourceView {
                name: "Recent teleop".into(),
                settings: settings.into()
            }]
        );
        store
            .create_source_view(space, "Recent teleop", r#"{"kind":"all"}"#)
            .unwrap();
        assert_eq!(store.source_views(space).unwrap().len(), 1);
        let backup = directory.join("export");
        store
            .export_bundle(&backup, false, &jwm_file_core::Cancellation::default())
            .unwrap();
        let manifest = fs::read_to_string(backup.join("records.jsonl")).unwrap();
        assert!(manifest.lines().any(|line| {
            let entry: serde_json::Value = serde_json::from_str(line).unwrap();
            entry["record"] == "source_view" && entry["name"] == "Recent teleop"
        }));
        store.remove_source_view(space, "Recent teleop").unwrap();
        assert!(store.source_views(space).unwrap().is_empty());
        drop(store);
        fs::remove_dir_all(directory).unwrap();
    }
}
