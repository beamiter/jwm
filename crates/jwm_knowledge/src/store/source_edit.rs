//! Keep existing document references across a verified editor replacement.

use super::{
    FileObservation, OptionalExtension, Result, SpaceId, Store, StoreError, TransactionBehavior,
    absolute_path, normal_components, params, valid_id,
};
use crate::local_source::{FINGERPRINT_BYTES, split_source_key};
use std::os::unix::ffi::OsStrExt;

impl Store {
    pub(crate) fn rebind_edited_source(
        &mut self,
        space: SpaceId,
        authorization: i64,
        expected_document: Option<&str>,
        previous: &[u8],
        observation: FileObservation<'_>,
        verify: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        if !normal_components(observation.relative_path.as_os_str().as_bytes())
            || split_source_key(previous).is_none()
            || split_source_key(observation.source_identity).is_none()
            || observation.version_fingerprint.len() != FINGERPRINT_BYTES
            || observation.notes_id.is_some_and(|id| !valid_id(id))
        {
            return Err(StoreError::Invalid("Invalid verified source edit"));
        }
        let root = absolute_path(observation.root_path)?;
        let path = observation.root_path.join(observation.relative_path);
        let path = absolute_path(&path)?;
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let authorized: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM spaces s
             JOIN space_roots sr ON sr.space_id=s.id JOIN roots r ON r.id=sr.root_id
             WHERE s.id=? AND s.root_revision=? AND r.path=? AND r.identity=?)",
            params![space.0, authorization, root, observation.root_identity],
            |row| row.get(0),
        )?;
        if !authorized {
            return Err(StoreError::RootNotAuthorized);
        }
        let existing = tx
            .query_row(
                "SELECT id,notes_id,source_identity FROM documents WHERE current_path=?",
                [path],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Vec<u8>>(2)?,
                    ))
                },
            )
            .optional()?;
        if let Some(expected) = expected_document {
            // A registered handoff is scoped to the original document and
            // its membership, not merely whatever currently occupies a path.
            if !existing.as_ref().is_some_and(|(id, _, key)| id == expected && key == previous)
                || !tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM space_documents WHERE space_id=? AND document_id=?)",
                    params![space.0, expected], |row| row.get::<_, bool>(0),
                )?
            {
                return Err(StoreError::SourceChanged);
            }
        }
        if let Some((document, notes_id, identity)) = existing {
            if identity != previous && identity != observation.source_identity {
                return Err(StoreError::SourceChanged);
            }
            if notes_id
                .as_deref()
                .is_some_and(|id| observation.notes_id != Some(id))
            {
                return Err(StoreError::NotesIdConflict);
            }
            if let Some(id) = observation.notes_id
                && tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM documents WHERE (id=?1 OR notes_id=?1) AND id!=?2)",
                    params![id, document], |row| row.get::<_, bool>(0),
                )?
            { return Err(StoreError::NotesIdConflict); }
            tx.execute(
                "UPDATE documents SET source_identity=?1,notes_id=coalesce(notes_id,?2) WHERE id=?3",
                params![observation.source_identity, observation.notes_id, document],
            )?;
            tx.execute(
                "INSERT INTO versions(document_id,fingerprint,captured_path) VALUES (?,?,?) ON CONFLICT DO NOTHING",
                params![document, observation.version_fingerprint, path],
            )?;
        }
        // A deliberate editor replacement keeps existing recent shortcuts on
        // the same file route without changing their last-opened ordering.
        tx.execute(
            "UPDATE recent_sources SET file_identity=?1
             WHERE kind='local' AND target=?2 AND file_identity=?3",
            params![&observation.source_identity[..16], path, &previous[..16]],
        )?;
        verify()?;
        tx.commit()?;
        Ok(())
    }
}
