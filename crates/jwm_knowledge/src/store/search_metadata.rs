//! Durable search facets for tracked documents within a single knowledge space.

use super::{
    ReadingState, Result, SpaceId, Store, StoreError, absolute_path,
    tags::{is_markdown_path, normalized_tags},
};
use rusqlite::{OptionalExtension, Statement, params};
use std::path::Path;

pub(super) const SCHEMA_V7: &str = "
CREATE TABLE IF NOT EXISTS search_metadata_revisions (
    space_id INTEGER PRIMARY KEY REFERENCES spaces(id) ON DELETE CASCADE,
    revision INTEGER NOT NULL DEFAULT 0 CHECK (revision >= 0)
) STRICT;
INSERT OR IGNORE INTO search_metadata_revisions(space_id) SELECT id FROM spaces;
CREATE TRIGGER IF NOT EXISTS search_metadata_space_insert AFTER INSERT ON spaces
BEGIN
    INSERT INTO search_metadata_revisions(space_id) VALUES (NEW.id);
END;

CREATE TRIGGER IF NOT EXISTS search_metadata_document_insert AFTER INSERT ON space_documents
BEGIN
    UPDATE search_metadata_revisions SET revision = revision + 1 WHERE space_id = NEW.space_id;
END;
CREATE TRIGGER IF NOT EXISTS search_metadata_document_delete AFTER DELETE ON space_documents
BEGIN
    UPDATE search_metadata_revisions SET revision = revision + 1 WHERE space_id = OLD.space_id;
END;
CREATE TRIGGER IF NOT EXISTS search_metadata_document_update AFTER UPDATE ON space_documents
WHEN OLD.reading_state != NEW.reading_state OR OLD.space_id != NEW.space_id
    OR OLD.document_id != NEW.document_id
BEGIN
    UPDATE search_metadata_revisions SET revision = revision + 1
        WHERE space_id IN (OLD.space_id, NEW.space_id);
END;
CREATE TRIGGER IF NOT EXISTS search_metadata_source_update
AFTER UPDATE OF current_path, source_identity ON documents
WHEN OLD.current_path != NEW.current_path OR OLD.source_identity != NEW.source_identity
BEGIN
    UPDATE search_metadata_revisions SET revision = revision + 1
        WHERE space_id IN (SELECT space_id FROM space_documents WHERE document_id = NEW.id);
END;

CREATE TRIGGER IF NOT EXISTS search_metadata_collection_insert AFTER INSERT ON collections
BEGIN
    UPDATE search_metadata_revisions SET revision = revision + 1 WHERE space_id = NEW.space_id;
END;
CREATE TRIGGER IF NOT EXISTS search_metadata_collection_delete AFTER DELETE ON collections
BEGIN
    UPDATE search_metadata_revisions SET revision = revision + 1 WHERE space_id = OLD.space_id;
END;
CREATE TRIGGER IF NOT EXISTS search_metadata_collection_update AFTER UPDATE OF name, space_id ON collections
WHEN OLD.name != NEW.name OR OLD.space_id != NEW.space_id
BEGIN
    UPDATE search_metadata_revisions SET revision = revision + 1
        WHERE space_id IN (OLD.space_id, NEW.space_id);
END;
CREATE TRIGGER IF NOT EXISTS search_metadata_membership_insert AFTER INSERT ON memberships
BEGIN
    UPDATE search_metadata_revisions SET revision = revision + 1 WHERE space_id = NEW.space_id;
END;
CREATE TRIGGER IF NOT EXISTS search_metadata_membership_delete AFTER DELETE ON memberships
BEGIN
    UPDATE search_metadata_revisions SET revision = revision + 1 WHERE space_id = OLD.space_id;
END;
CREATE TRIGGER IF NOT EXISTS search_metadata_membership_update AFTER UPDATE ON memberships
WHEN OLD.space_id != NEW.space_id OR OLD.collection_id != NEW.collection_id
    OR OLD.document_id != NEW.document_id
BEGIN
    UPDATE search_metadata_revisions SET revision = revision + 1
        WHERE space_id IN (OLD.space_id, NEW.space_id);
END;

CREATE TRIGGER IF NOT EXISTS search_metadata_excerpt_insert AFTER INSERT ON excerpts
BEGIN
    UPDATE search_metadata_revisions SET revision = revision + 1 WHERE space_id = NEW.space_id;
END;
CREATE TRIGGER IF NOT EXISTS search_metadata_excerpt_delete AFTER DELETE ON excerpts
BEGIN
    UPDATE search_metadata_revisions SET revision = revision + 1 WHERE space_id = OLD.space_id;
END;
CREATE TRIGGER IF NOT EXISTS search_metadata_excerpt_update AFTER UPDATE ON excerpts
BEGIN
    UPDATE search_metadata_revisions SET revision = revision + 1
        WHERE space_id IN (OLD.space_id, NEW.space_id);
END;
";

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SearchMetadataFilter {
    pub collection: Option<String>,
    pub reading_state: Option<ReadingState>,
    pub has_annotation: bool,
    pub tags: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchMetadataBinding {
    pub document_id: String,
    pub source_identity: Vec<u8>,
}

/// Reuse one exact-path lookup for several candidates in a search page. Every
/// call reads current metadata. Compare the space revision before and after the
/// candidate scan and verify each returned binding against its live source.
pub struct SearchMetadataPredicate<'a> {
    query: Statement<'a>,
    space: SpaceId,
    collection: Option<String>,
    reading_state: Option<ReadingState>,
    has_annotation: bool,
    tags: Option<String>,
}

impl Store {
    /// Persistent revision of the metadata visible to facet predicates.
    pub fn search_metadata_revision(&self, space: SpaceId) -> Result<i64> {
        self.0
            .query_row(
                "SELECT revision FROM search_metadata_revisions WHERE space_id = ?",
                [space.0],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(StoreError::Invalid("Knowledge space is unavailable"))
    }

    pub fn search_metadata_predicate(
        &self,
        space: SpaceId,
        filter: &SearchMetadataFilter,
    ) -> Result<SearchMetadataPredicate<'_>> {
        let normalized = normalized_tags(&filter.tags)?;
        let tags = if normalized.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&normalized)?)
        };
        let query = self.0.prepare(
            "SELECT d.id, d.source_identity
             FROM documents d JOIN space_documents sd ON sd.document_id = d.id
             WHERE d.current_path = ?1 AND sd.space_id = ?2
                AND (?3 IS NULL OR sd.reading_state = ?3)
                AND (?4 IS NULL OR EXISTS (
                    SELECT 1 FROM collections c JOIN memberships m
                    ON m.space_id = c.space_id AND m.collection_id = c.id
                    WHERE c.space_id = sd.space_id AND c.name = ?4 COLLATE BINARY
                      AND m.document_id = d.id))
                AND (NOT ?5 OR EXISTS (
                    SELECT 1 FROM versions v JOIN excerpts e ON e.version_id = v.id
                    WHERE v.document_id = d.id AND e.space_id = sd.space_id))
                AND (?6 IS NULL OR NOT EXISTS (
                    SELECT 1 FROM json_each(?6) requested
                    WHERE NOT EXISTS (
                        SELECT 1 FROM document_tags t WHERE t.space_id = sd.space_id
                        AND t.document_id = d.id AND t.tag = requested.value)))",
        )?;
        Ok(SearchMetadataPredicate {
            query,
            space,
            collection: filter.collection.clone(),
            reading_state: filter.reading_state,
            has_annotation: filter.has_annotation,
            tags,
        })
    }
}

impl SearchMetadataPredicate<'_> {
    /// Match a registered absolute path byte-for-byte, with no filesystem I/O.
    pub fn matches_path(&mut self, path: &Path) -> Result<Option<SearchMetadataBinding>> {
        let raw_path = absolute_path(path)?;
        if self.tags.is_some() && is_markdown_path(path) {
            return Ok(None);
        }
        Ok(self
            .query
            .query_row(
                params![
                    raw_path,
                    self.space.0,
                    self.reading_state.map(|state| state as i64),
                    self.collection.as_deref(),
                    self.has_annotation,
                    self.tags.as_deref(),
                ],
                |row| {
                    Ok(SearchMetadataBinding {
                        document_id: row.get(0)?,
                        source_identity: row.get(1)?,
                    })
                },
            )
            .optional()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        anchors::TextAnchor,
        markdown,
        store::{
            APPLICATION_ID, EXCERPTS_SCHEMA, Excerpt, FileObservation, ROOT_REVISION_TRIGGERS,
            VersionId,
        },
    };
    use rusqlite::Connection;
    use std::{
        ffi::OsStr,
        fs::{self, DirBuilder, OpenOptions},
        os::unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, OpenOptionsExt},
        },
        path::PathBuf,
    };

    const SOURCE_ID: &[u8] = b"verified source identity";

    fn register(
        store: &mut Store,
        space: SpaceId,
        relative: &Path,
        fingerprint: &[u8],
    ) -> (String, VersionId) {
        let root = Path::new("/research");
        store.allow_root(space, root, b"verified root").unwrap();
        store
            .register_file(
                space,
                FileObservation {
                    root_path: root,
                    root_identity: b"verified root",
                    relative_path: relative,
                    source_identity: SOURCE_ID,
                    version_fingerprint: fingerprint,
                    notes_id: None,
                },
            )
            .unwrap()
    }

    fn annotation(version: VersionId) -> Excerpt {
        Excerpt {
            id: markdown::new_id().unwrap(),
            version,
            anchor: TextAnchor::capture("Measured baseline", 0..8).unwrap(),
            comment: "Review the instrument reading".to_owned(),
        }
    }

    fn matched(
        store: &Store,
        space: SpaceId,
        path: &Path,
        filter: &SearchMetadataFilter,
    ) -> Option<SearchMetadataBinding> {
        store
            .search_metadata_predicate(space, filter)
            .unwrap()
            .matches_path(path)
            .unwrap()
    }

    #[test]
    fn metadata_predicate_combines_exact_collection_state_and_old_annotations_in_one_space() {
        let mut store = Store::initialize(Connection::open_in_memory().unwrap()).unwrap();
        let research = store.create_space("Research").unwrap();
        let archive = store.create_space("Archive").unwrap();
        let relative = Path::new(OsStr::from_bytes(b"raw-\x81/Review.txt"));
        let path = Path::new("/research").join(relative);
        let (document, old_version) = register(&mut store, research, relative, b"initial");
        let (same_document, _) = register(&mut store, archive, relative, b"current");
        assert_eq!(document, same_document);
        let collection = store
            .create_collection(research, "Field notes / 研究")
            .unwrap();
        store
            .create_collection(archive, "Field notes / 研究")
            .unwrap();
        store
            .set_membership(research, collection, &document, true)
            .unwrap();
        store
            .set_reading_state(research, &document, ReadingState::Reading)
            .unwrap();
        store.capture(research, &annotation(old_version)).unwrap();

        let mut filter = SearchMetadataFilter {
            collection: Some("Field notes / 研究".to_owned()),
            reading_state: Some(ReadingState::Reading),
            has_annotation: true,
            tags: Vec::new(),
        };
        let expected = SearchMetadataBinding {
            document_id: document,
            source_identity: SOURCE_ID.to_vec(),
        };
        assert_eq!(
            matched(&store, research, &path, &filter),
            Some(expected.clone())
        );
        assert_eq!(matched(&store, archive, &path, &filter), None);
        filter.collection = Some("field notes / 研究".to_owned());
        assert_eq!(matched(&store, research, &path, &filter), None);
        filter.collection = None;
        filter.reading_state = Some(ReadingState::Inbox);
        assert_eq!(matched(&store, archive, &path, &filter), None);
        filter.has_annotation = false;
        assert_eq!(matched(&store, archive, &path, &filter), Some(expected));
        let mut repeated = store.search_metadata_predicate(archive, &filter).unwrap();
        assert_eq!(
            repeated
                .matches_path(Path::new("/research/untracked.txt"))
                .unwrap(),
            None
        );
        assert!(
            repeated
                .matches_path(Path::new("raw/relative.txt"))
                .is_err()
        );
        assert!(repeated.matches_path(&path).unwrap().is_some());
    }

    #[test]
    fn metadata_revision_tracks_durable_scoped_edits_and_document_binding_moves() {
        let mut store = Store::initialize(Connection::open_in_memory().unwrap()).unwrap();
        let research = store.create_space("Research").unwrap();
        let archive = store.create_space("Archive").unwrap();
        let relative = Path::new("notes.md");
        let (document, version) = register(&mut store, research, relative, b"initial");
        register(&mut store, archive, relative, b"initial");
        let before = store.search_metadata_revision(research).unwrap();
        let unrelated = store.search_metadata_revision(archive).unwrap();

        let collection = store
            .create_collection(research, "Original collection")
            .unwrap();
        let after_collection = store.search_metadata_revision(research).unwrap();
        assert!(after_collection > before);
        store
            .set_membership(research, collection, &document, true)
            .unwrap();
        let after_membership = store.search_metadata_revision(research).unwrap();
        assert!(after_membership > after_collection);
        store
            .set_membership(research, collection, &document, true)
            .unwrap();
        assert_eq!(
            store.search_metadata_revision(research).unwrap(),
            after_membership
        );
        store
            .set_reading_state(research, &document, ReadingState::Organized)
            .unwrap();
        let after_state = store.search_metadata_revision(research).unwrap();
        assert!(after_state > after_membership);
        store
            .set_reading_state(research, &document, ReadingState::Organized)
            .unwrap();
        assert_eq!(
            store.search_metadata_revision(research).unwrap(),
            after_state
        );

        let saved = annotation(version);
        store.capture(research, &saved).unwrap();
        let after_capture = store.search_metadata_revision(research).unwrap();
        assert!(after_capture > after_state);
        store.capture(research, &saved).unwrap();
        assert_eq!(
            store.search_metadata_revision(research).unwrap(),
            after_capture
        );
        store
            .0
            .execute("DELETE FROM excerpts WHERE id = ?", [&saved.id])
            .unwrap();
        let after_delete = store.search_metadata_revision(research).unwrap();
        assert!(after_delete > after_capture);
        store
            .0
            .execute(
                "UPDATE collections SET name = 'Revised collection' WHERE id = ?",
                [collection.0],
            )
            .unwrap();
        let after_rename = store.search_metadata_revision(research).unwrap();
        assert!(after_rename > after_delete);
        let filter = SearchMetadataFilter {
            collection: Some("Revised collection".to_owned()),
            ..Default::default()
        };
        assert!(matched(&store, research, Path::new("/research/notes.md"), &filter).is_some());
        assert_eq!(store.search_metadata_revision(archive).unwrap(), unrelated);

        let moved = b"/research/moved.md".as_slice();
        store
            .0
            .execute(
                "UPDATE documents SET current_path = ? WHERE id = ?",
                params![moved, &document],
            )
            .unwrap();
        let after_move = store.search_metadata_revision(research).unwrap();
        assert!(after_move > after_rename);
        let archive_move = store.search_metadata_revision(archive).unwrap();
        assert!(archive_move > unrelated);
        assert_eq!(
            matched(&store, research, Path::new("/research/notes.md"), &filter),
            None
        );
        assert!(matched(&store, research, Path::new("/research/moved.md"), &filter).is_some());
        store.remove_document(research, &document).unwrap();
        assert!(store.search_metadata_revision(research).unwrap() > after_move);
        assert_eq!(
            store.search_metadata_revision(archive).unwrap(),
            archive_move
        );
        assert_eq!(
            matched(&store, research, Path::new("/research/moved.md"), &filter),
            None
        );
    }

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn v6_migration_preserves_existing_facets_in_reopen_and_export() {
        let scratch = Scratch(std::env::temp_dir().join(format!(
            "jwm-search-metadata-{}",
            markdown::new_id().unwrap()
        )));
        let profile = scratch.0.join("profile");
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&profile)
            .unwrap();
        let database = profile.join("knowledge.sqlite");
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&database)
            .unwrap();
        let connection = Connection::open(&database).unwrap();
        connection
            .execute_batch(include_str!("../store.sql"))
            .unwrap();
        connection.execute_batch(EXCERPTS_SCHEMA).unwrap();
        connection.execute_batch(ROOT_REVISION_TRIGGERS).unwrap();
        connection
            .execute_batch(include_str!("../index-refresh-jobs.sql"))
            .unwrap();
        connection
            .pragma_update(None, "application_id", APPLICATION_ID)
            .unwrap();
        connection.pragma_update(None, "user_version", 6).unwrap();
        let mut previous = Store(connection);
        let space = previous.create_space("Research").unwrap();
        super::super::insert_legacy_source(
            &previous,
            space,
            Path::new("/research"),
            b"verified root",
        );
        let (document, version) = register(
            &mut previous,
            space,
            Path::new("archive.md"),
            b"prior capture",
        );
        let collection = previous.create_collection(space, "Field notes").unwrap();
        previous
            .set_membership(space, collection, &document, true)
            .unwrap();
        let saved = annotation(version);
        previous.capture(space, &saved).unwrap();
        drop(previous);

        let path = Path::new("/research/archive.md");
        let default_filter = SearchMetadataFilter {
            collection: Some("Field notes".to_owned()),
            reading_state: Some(ReadingState::Inbox),
            has_annotation: true,
            tags: Vec::new(),
        };
        let reading_filter = SearchMetadataFilter {
            reading_state: Some(ReadingState::Reading),
            ..default_filter.clone()
        };
        let store = Store::at(&profile).unwrap();
        let starting_revision = store.search_metadata_revision(space).unwrap();
        assert_eq!(store.excerpts(space, &document).unwrap(), [saved]);
        let mut predicate = store
            .search_metadata_predicate(space, &default_filter)
            .unwrap();
        assert!(predicate.matches_path(path).unwrap().is_some());
        Store::at(&profile)
            .unwrap()
            .set_reading_state(space, &document, ReadingState::Reading)
            .unwrap();
        assert!(predicate.matches_path(path).unwrap().is_none());
        drop(predicate);
        let changed_revision = store.search_metadata_revision(space).unwrap();
        assert!(changed_revision > starting_revision);
        drop(store);

        let reopened = Store::at(&profile).unwrap();
        assert_eq!(
            reopened.search_metadata_revision(space).unwrap(),
            changed_revision
        );
        let destination = scratch.0.join("backup");
        reopened
            .export_bundle(&destination, false, &jwm_file_core::Cancellation::default())
            .unwrap();
        let exported = Store::at(&destination).unwrap();
        assert_eq!(
            exported.search_metadata_revision(space).unwrap(),
            changed_revision
        );
        assert!(matched(&exported, space, path, &reading_filter).is_some());
    }
}
