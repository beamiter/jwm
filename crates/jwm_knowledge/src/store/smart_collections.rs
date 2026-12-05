use super::{Result, SpaceId, Store, StoreError, label};
use rusqlite::params;

pub(super) const SCHEMA_V10: &str = "
    CREATE TABLE IF NOT EXISTS smart_collections (
        space_id INTEGER NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
        name TEXT NOT NULL,
        query TEXT NOT NULL,
        PRIMARY KEY (space_id, name)
    ) STRICT, WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS document_tags_exact_search
        ON document_tags(space_id, tag, document_id);";

const MAX_NAME_CHARS: usize = 96;
const MAX_QUERY_BYTES: usize = 256;
#[cfg(feature = "text-index")]
const _: () = assert!(MAX_QUERY_BYTES == jwm_content_index::SEARCH_QUERY_MAX_BYTES);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SmartCollection {
    pub name: String,
    pub query: String,
}

impl Store {
    pub fn smart_collections(&self, space: SpaceId) -> Result<Vec<SmartCollection>> {
        let mut statement = self.0.prepare(
            "SELECT name, query FROM smart_collections WHERE space_id = ? ORDER BY name",
        )?;
        let rows = statement.query_map([space.0], |row| {
            Ok(SmartCollection {
                name: row.get(0)?,
                query: row.get(1)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn create_smart_collection(&self, space: SpaceId, name: &str, query: &str) -> Result<()> {
        let name = label(name)?;
        if name.chars().count() > MAX_NAME_CHARS || name.chars().any(char::is_control) {
            return Err(StoreError::Invalid("Invalid smart collection name"));
        }
        let query = query.trim();
        if query.is_empty() || query.len() > MAX_QUERY_BYTES || query.contains('\0') {
            return Err(StoreError::Invalid("Invalid smart collection query"));
        }
        let added = self.0.execute(
            "INSERT INTO smart_collections(space_id, name, query) VALUES (?, ?, ?)
             ON CONFLICT(space_id, name) DO NOTHING",
            params![space.0, name, query],
        )?;
        if added == 0 {
            return Err(StoreError::Invalid(
                "A smart collection already has that name",
            ));
        }
        Ok(())
    }

    pub fn remove_smart_collection(&self, space: SpaceId, saved: &SmartCollection) -> Result<()> {
        let removed = self.0.execute(
            "DELETE FROM smart_collections WHERE space_id = ? AND name = ? AND query = ?",
            params![space.0, saved.name, saved.query],
        )?;
        if removed == 0 {
            return Err(StoreError::Invalid(
                "The smart collection changed; refresh the space",
            ));
        }
        Ok(())
    }
}
