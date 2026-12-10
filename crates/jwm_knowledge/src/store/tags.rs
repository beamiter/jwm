//! Space-local tags for documents without authored Markdown tag metadata.

use super::{
    ReadingState, Result, SpaceId, Store, StoreError, absolute_path, read_document_binding,
};
use crate::markdown::valid_tag;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::{
    collections::BTreeSet,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

const MAX_TAGS: usize = 64;

pub(super) const SCHEMA_V8: &str = "
CREATE TABLE IF NOT EXISTS document_tags (
    space_id INTEGER NOT NULL,
    document_id TEXT NOT NULL,
    tag TEXT NOT NULL CHECK (length(tag) BETWEEN 1 AND 128),
    PRIMARY KEY (space_id, document_id, tag),
    FOREIGN KEY (space_id, document_id) REFERENCES space_documents(space_id, document_id)
        ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

CREATE TRIGGER IF NOT EXISTS search_metadata_tag_insert AFTER INSERT ON document_tags
BEGIN
    UPDATE search_metadata_revisions SET revision = revision + 1 WHERE space_id = NEW.space_id;
END;
CREATE TRIGGER IF NOT EXISTS search_metadata_tag_delete AFTER DELETE ON document_tags
BEGIN
    UPDATE search_metadata_revisions SET revision = revision + 1 WHERE space_id = OLD.space_id;
END;
CREATE TRIGGER IF NOT EXISTS search_metadata_tag_update AFTER UPDATE ON document_tags
WHEN OLD.space_id != NEW.space_id OR OLD.document_id != NEW.document_id OR OLD.tag != NEW.tag
BEGIN
    UPDATE search_metadata_revisions SET revision = revision + 1
        WHERE space_id IN (OLD.space_id, NEW.space_id);
END;
";

/// Use the same exact tag vocabulary and Unicode lowercasing as authored Notes.
pub fn normalize_search_tag(tag: &str) -> Option<String> {
    let tag = tag.trim();
    if !valid_tag(tag) {
        return None;
    }
    let normalized = tag.to_lowercase();
    valid_tag(&normalized).then_some(normalized)
}

pub(super) fn normalized_tags(tags: &[String]) -> Result<Vec<String>> {
    if tags.len() > MAX_TAGS {
        return Err(StoreError::Invalid("A document can have up to 64 tags"));
    }
    let normalized = tags
        .iter()
        .map(|tag| normalize_search_tag(tag).ok_or(StoreError::Invalid("Invalid knowledge tag")))
        .collect::<Result<BTreeSet<_>>>()?;
    Ok(normalized.into_iter().collect())
}

pub(super) fn is_markdown_path(path: &Path) -> bool {
    path.extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("md") || extension.eq_ignore_ascii_case("markdown")
    })
}

impl Store {
    #[cfg(feature = "text-index")]
    pub(crate) fn exact_search_tag_exists(&self, space: SpaceId, tag: &str) -> Result<bool> {
        Ok(self
            .0
            .prepare("SELECT EXISTS(SELECT 1 FROM document_tags WHERE space_id=? AND tag=?)")?
            .query_row(params![space.0, tag], |row| row.get(0))?)
    }

    /// Fetch exact saved tag paths in one attached root. The caller verifies
    /// their source identity and scope against its current catalog.
    #[cfg(feature = "text-index")]
    pub(crate) fn exact_search_tag_paths(
        &self,
        space: SpaceId,
        root: &Path,
        tag: &str,
        after: Option<&Path>,
        limit: usize,
    ) -> Result<Vec<(PathBuf, Vec<u8>)>> {
        let mut prefix = absolute_path(root)?.to_vec();
        if prefix.last() != Some(&b'/') {
            prefix.push(b'/');
        }
        let mut upper = prefix.clone();
        // The raw byte after '/' bounds the whole path prefix.
        *upper.last_mut().expect("absolute root prefix") = b'/' + 1;
        let lower = after.map_or(prefix, |relative| {
            root.join(relative).as_os_str().as_bytes().to_vec()
        });
        Ok(self
            .0
            .prepare(
                "SELECT d.current_path, d.source_identity
             FROM document_tags t JOIN documents d ON d.id=t.document_id
             WHERE t.space_id=? AND t.tag=? AND d.current_path>? AND d.current_path<?
             ORDER BY d.current_path LIMIT ?",
            )?
            .query_map(params![space.0, tag, lower, upper, limit as i64], |row| {
                Ok((super::decode_path(row.get(0)?), row.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Return the current reading state for one tracked document in this space.
    pub fn document_reading_state(
        &self,
        space: SpaceId,
        document: &str,
    ) -> Result<Option<ReadingState>> {
        Ok(self
            .0
            .query_row(
                "SELECT reading_state FROM space_documents WHERE space_id = ? AND document_id = ?",
                params![space.0, document],
                |row| ReadingState::from_sql(row.get(0)?),
            )
            .optional()?)
    }

    /// Return the sorted tags for a registered, non-Markdown document in this space.
    pub fn document_tags(&self, space: SpaceId, document: &str) -> Result<Vec<String>> {
        let snapshot = self.0.unchecked_transaction()?;
        let (path, _) = tracked_binding(&snapshot, space, document)?;
        require_editable_tags(&path)?;
        let tags = read_tags(&snapshot, space, document)?;
        snapshot.commit()?;
        Ok(tags)
    }

    /// Replace the tags after comparing the registered path and source identity
    /// with the caller's verified binding. This method never opens the source.
    pub fn set_document_tags(
        &mut self,
        space: SpaceId,
        document: &str,
        expected_path: &Path,
        expected_source_identity: &[u8],
        tags: &[String],
    ) -> Result<Vec<String>> {
        let expected_path = absolute_path(expected_path)?;
        let tags = normalized_tags(tags)?;
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (path, identity) = tracked_binding(&tx, space, document)?;
        if path.as_os_str().as_bytes() != expected_path || identity != expected_source_identity {
            return Err(StoreError::SourceChanged);
        }
        require_editable_tags(&path)?;
        if read_tags(&tx, space, document)? != tags {
            tx.execute(
                "DELETE FROM document_tags WHERE space_id = ? AND document_id = ?",
                params![space.0, document],
            )?;
            let mut insert = tx.prepare(
                "INSERT INTO document_tags(space_id, document_id, tag) VALUES (?, ?, ?)",
            )?;
            for tag in &tags {
                insert.execute(params![space.0, document, tag])?;
            }
        }
        tx.commit()?;
        Ok(tags)
    }
}

fn tracked_binding(
    database: &Connection,
    space: SpaceId,
    document: &str,
) -> Result<(PathBuf, Vec<u8>)> {
    read_document_binding(database, space, document)?
        .ok_or(StoreError::Invalid("Document is not in this space"))
}

fn require_editable_tags(path: &Path) -> Result<()> {
    if is_markdown_path(path) {
        return Err(StoreError::Invalid("Edit Markdown tags in the source note"));
    }
    Ok(())
}

fn read_tags(database: &Connection, space: SpaceId, document: &str) -> Result<Vec<String>> {
    let mut query = database.prepare(
        "SELECT tag FROM document_tags WHERE space_id = ? AND document_id = ? ORDER BY tag",
    )?;
    let rows = query.query_map(params![space.0, document], |row| row.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        markdown,
        store::{
            APPLICATION_ID, EXCERPTS_SCHEMA, FileObservation, ROOT_REVISION_TRIGGERS,
            SearchMetadataFilter, search_metadata::SCHEMA_V7,
        },
    };
    use jwm_file_core::Cancellation;
    use std::{
        ffi::OsStr,
        fs::{self, DirBuilder, OpenOptions},
        os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    };

    const SOURCE_ID: &[u8] = b"verified local source identity";

    fn register(store: &mut Store, space: SpaceId, relative: &Path) -> String {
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
                    version_fingerprint: b"initial",
                    notes_id: None,
                },
            )
            .unwrap()
            .0
    }

    fn names(raw: &[&str]) -> Vec<String> {
        raw.iter().map(|name| (*name).to_owned()).collect()
    }

    fn matches_tags(store: &Store, space: SpaceId, path: &Path, tags: &[&str]) -> bool {
        store
            .search_metadata_predicate(
                space,
                &SearchMetadataFilter {
                    tags: names(tags),
                    ..SearchMetadataFilter::default()
                },
            )
            .unwrap()
            .matches_path(path)
            .unwrap()
            .is_some()
    }

    #[test]
    fn tags_are_normalized_exact_space_local_and_checked_against_the_binding() {
        let mut store = Store::initialize(Connection::open_in_memory().unwrap()).unwrap();
        let research = store.create_space("Research").unwrap();
        let archive = store.create_space("Archive").unwrap();
        let relative = Path::new(OsStr::from_bytes(b"lab-\x84.PDF"));
        let path = Path::new("/research").join(relative);
        let document = register(&mut store, research, relative);
        assert_eq!(
            store.document_reading_state(archive, &document).unwrap(),
            None
        );
        assert_eq!(register(&mut store, archive, relative), document);
        assert_eq!(
            store.document_reading_state(archive, &document).unwrap(),
            Some(ReadingState::Inbox)
        );
        let untouched = store.search_metadata_revision(archive).unwrap();
        let before = store.search_metadata_revision(research).unwrap();

        let canonical = names(&["i\u{0307}", "retarget", "研究/实验"]);
        assert_eq!(
            store
                .set_document_tags(
                    research,
                    &document,
                    &path,
                    SOURCE_ID,
                    &names(&[" Retarget  ", "retarget", "İ", "研究/实验"])
                )
                .unwrap(),
            canonical
        );
        let tagged = store.search_metadata_revision(research).unwrap();
        assert!(tagged > before);
        assert_eq!(store.search_metadata_revision(archive).unwrap(), untouched);
        assert_eq!(
            store.document_tags(archive, &document).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(store.document_tags(research, &document).unwrap(), canonical);
        assert!(matches_tags(
            &store,
            research,
            &path,
            &["RETARGET", "İ", "研究/实验"]
        ));
        assert!(!matches_tags(&store, archive, &path, &["retarget"]));
        assert!(!matches_tags(&store, research, &path, &["retarg"]));
        assert!(!matches_tags(
            &store,
            research,
            &path,
            &["retarget", "missing"]
        ));

        store
            .set_document_tags(research, &document, &path, SOURCE_ID, &canonical)
            .unwrap();
        assert_eq!(store.search_metadata_revision(research).unwrap(), tagged);
        assert!(
            store
                .set_document_tags(
                    research,
                    &document,
                    &path,
                    SOURCE_ID,
                    &names(&["retarget", "invalid tag"])
                )
                .is_err()
        );
        assert!(matches!(
            store.set_document_tags(research, &document, &path, b"replaced identity", &[]),
            Err(StoreError::SourceChanged)
        ));
        assert!(matches!(
            store.set_document_tags(
                research,
                &document,
                Path::new("/research/stale.pdf"),
                SOURCE_ID,
                &[]
            ),
            Err(StoreError::SourceChanged)
        ));
        assert_eq!(store.search_metadata_revision(research).unwrap(), tagged);
        assert_eq!(store.document_tags(research, &document).unwrap(), canonical);

        store
            .set_document_tags(research, &document, &path, SOURCE_ID, &[])
            .unwrap();
        assert!(store.search_metadata_revision(research).unwrap() > tagged);
        assert!(!matches_tags(&store, research, &path, &["retarget"]));
    }

    #[test]
    fn authored_markdown_paths_never_receive_or_match_editable_tags() {
        let mut store = Store::initialize(Connection::open_in_memory().unwrap()).unwrap();
        let space = store.create_space("Research").unwrap();
        let relative = Path::new("review.MARKDOWN");
        let markdown_path = Path::new("/research").join(relative);
        let authored = register(&mut store, space, relative);
        assert!(store.document_tags(space, &authored).is_err());
        assert!(
            store
                .set_document_tags(
                    space,
                    &authored,
                    &markdown_path,
                    SOURCE_ID,
                    &names(&["retarget"])
                )
                .is_err()
        );

        let relative = Path::new("accepted.pdf");
        let pdf_path = Path::new("/research").join(relative);
        let document = register(&mut store, space, relative);
        store
            .set_document_tags(
                space,
                &document,
                &pdf_path,
                SOURCE_ID,
                &names(&["retarget"]),
            )
            .unwrap();
        let changed = Path::new("/research/accepted.MD");
        store
            .0
            .execute(
                "UPDATE documents SET current_path = ? WHERE id = ?",
                params![changed.as_os_str().as_bytes(), &document],
            )
            .unwrap();
        assert!(store.document_tags(space, &document).is_err());
        assert!(!matches_tags(&store, space, changed, &["retarget"]));
        assert!(matches_tags(&store, space, changed, &[]));
    }

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn v7_migration_and_portable_export_keep_scoped_tags() {
        let scratch = Scratch(
            std::env::temp_dir().join(format!("jwm-document-tags-{}", markdown::new_id().unwrap())),
        );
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
        connection.execute_batch(SCHEMA_V7).unwrap();
        connection
            .pragma_update(None, "application_id", APPLICATION_ID)
            .unwrap();
        connection.pragma_update(None, "user_version", 7).unwrap();
        let mut previous = Store(connection);
        let space = previous.create_space("Research").unwrap();
        super::super::insert_legacy_source(
            &previous,
            space,
            Path::new("/research"),
            b"verified root",
        );
        let document = register(&mut previous, space, Path::new("results.pdf"));
        let collection = previous.create_collection(space, "Field notes").unwrap();
        previous
            .set_membership(space, collection, &document, true)
            .unwrap();
        previous
            .set_reading_state(space, &document, ReadingState::Reading)
            .unwrap();
        let revision = previous.search_metadata_revision(space).unwrap();
        drop(previous);

        let path = Path::new("/research/results.pdf");
        let mut current = Store::at(&profile).unwrap();
        assert_eq!(
            current.document_reading_state(space, &document).unwrap(),
            Some(ReadingState::Reading)
        );
        assert_eq!(current.search_metadata_revision(space).unwrap(), revision);
        assert!(current.document_tags(space, &document).unwrap().is_empty());
        let stored = names(&["retarget", "验证"]);
        current
            .set_document_tags(space, &document, path, SOURCE_ID, &stored)
            .unwrap();
        let tag_revision = current.search_metadata_revision(space).unwrap();
        assert!(tag_revision > revision);
        drop(current);

        let reopened = Store::at(&profile).unwrap();
        assert_eq!(
            reopened.search_metadata_revision(space).unwrap(),
            tag_revision
        );
        let mut facet = reopened
            .search_metadata_predicate(
                space,
                &SearchMetadataFilter {
                    collection: Some("Field notes".to_owned()),
                    reading_state: Some(ReadingState::Reading),
                    has_annotation: false,
                    tags: stored.clone(),
                },
            )
            .unwrap();
        assert!(facet.matches_path(path).unwrap().is_some());
        let destination = scratch.0.join("backup");
        reopened
            .export_bundle(&destination, false, &Cancellation::default())
            .unwrap();
        let exported = Store::at(&destination).unwrap();
        assert_eq!(exported.document_tags(space, &document).unwrap(), stored);
        let manifest = fs::read_to_string(destination.join("records.jsonl")).unwrap();
        let tags: Vec<_> = manifest
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|record| record["record"] == "document_tag")
            .collect();
        assert_eq!(
            tags,
            [
                serde_json::json!({"record": "document_tag", "space_id": space.0, "document_id": document, "tag": "retarget"}),
                serde_json::json!({"record": "document_tag", "space_id": space.0, "document_id": document, "tag": "验证"}),
            ]
        );
    }
}
