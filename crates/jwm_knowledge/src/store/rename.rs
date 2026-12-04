//! Update the live route without changing a document's captured versions.

use super::{
    FileObservation, OptionalExtension, Result, SpaceId, Store, StoreError, TransactionBehavior,
    VersionId, absolute_path, normal_components, params, valid_id,
};
use crate::local_source::{FINGERPRINT_BYTES, LocalIdentity};
use std::{os::unix::ffi::OsStrExt, path::Path};

pub(crate) struct RenameBinding<'a> {
    pub space: SpaceId,
    pub document: &'a str,
    pub old_path: &'a Path,
    pub authorization: i64,
}

impl Store {
    /// Compare the old binding and its authorization, then publish the new
    /// route and version together. The caller retains the verified descriptor
    /// and rechecks the filesystem while the provisional change is private.
    pub(crate) fn rebind_renamed_text(
        &mut self,
        binding: RenameBinding<'_>,
        observation: FileObservation<'_>,
        verify: impl FnOnce() -> Result<()>,
    ) -> Result<VersionId> {
        let root = absolute_path(observation.root_path)?;
        let old_path = absolute_path(binding.old_path)?;
        let old = binding
            .old_path
            .strip_prefix(observation.root_path)
            .map_err(|_| StoreError::RootNotAuthorized)?;
        let relative = observation.relative_path;
        if old.parent() != relative.parent()
            || old == relative
            || !normal_components(old.as_os_str().as_bytes())
            || !normal_components(relative.as_os_str().as_bytes())
            || observation.source_identity.len() != LocalIdentity::KEY_BYTES
            || observation.source_identity[16] != 1
            || observation.root_identity.len() != LocalIdentity::KEY_BYTES
            || observation.root_identity[16] != 1
            || observation.version_fingerprint.len() != FINGERPRINT_BYTES
            || observation.notes_id.is_some_and(|id| !valid_id(id))
        {
            return Err(StoreError::Invalid("Invalid verified text rename"));
        }
        let new_path = observation.root_path.join(relative);
        let new_path = new_path.as_os_str().as_bytes();
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let authorized = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM spaces s
             JOIN space_roots sr ON sr.space_id=s.id JOIN roots r ON r.id=sr.root_id
             WHERE s.id=? AND s.root_revision=? AND r.path=? AND r.identity=?)",
            params![
                binding.space.0,
                binding.authorization,
                root,
                observation.root_identity
            ],
            |row| row.get::<_, bool>(0),
        )?;
        if !authorized {
            return Err(StoreError::RootNotAuthorized);
        }
        let Some(notes_id) = tx
            .query_row(
                "SELECT d.notes_id FROM documents d JOIN space_documents sd ON sd.document_id=d.id
                 WHERE d.id=? AND d.current_path=? AND d.source_identity=? AND sd.space_id=?",
                params![
                    binding.document,
                    old_path,
                    observation.source_identity,
                    binding.space.0,
                ],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
        else {
            return Err(StoreError::SourceChanged);
        };
        if notes_id
            .as_deref()
            .is_some_and(|id| observation.notes_id != Some(id))
        {
            return Err(StoreError::NotesIdConflict);
        }
        if let Some(notes_id) = observation.notes_id
            && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM documents WHERE (id=?1 OR notes_id=?1) AND id!=?2)",
                params![notes_id, binding.document],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Err(StoreError::NotesIdConflict);
        }
        if tx.execute(
            "UPDATE documents SET current_path=?1, notes_id=coalesce(notes_id,?2)
             WHERE id=?3 AND current_path=?4 AND source_identity=?5
               AND NOT EXISTS(SELECT 1 FROM documents WHERE current_path=?1)",
            params![
                new_path,
                observation.notes_id,
                binding.document,
                old_path,
                observation.source_identity,
            ],
        )? != 1
        {
            return Err(StoreError::SourceChanged);
        }
        tx.execute(
            "INSERT INTO versions(document_id,fingerprint,captured_path) VALUES (?,?,?)
             ON CONFLICT DO NOTHING",
            params![binding.document, observation.version_fingerprint, new_path],
        )?;
        let version = tx.query_row(
            "SELECT id FROM versions WHERE document_id=? AND fingerprint=? AND captured_path=?",
            params![binding.document, observation.version_fingerprint, new_path],
            |row| row.get(0).map(VersionId),
        )?;
        verify()?;
        tx.commit()?;
        Ok(version)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_cas_rejects_a_changed_grant_and_rolls_back_a_failed_final_proof() {
        let mut store = Store::initialize(rusqlite::Connection::open_in_memory().unwrap()).unwrap();
        let space = store.create_space("Research").unwrap();
        let root = Path::new("/research");
        let mut root_key = [0; LocalIdentity::KEY_BYTES];
        root_key[16] = 1;
        let mut source_key = root_key;
        source_key[8] = 1;
        store.allow_root(space, root, &root_key).unwrap();
        let fingerprint = [0; FINGERPRINT_BYTES];
        let observation = |relative_path| FileObservation {
            root_path: root,
            root_identity: &root_key,
            relative_path,
            source_identity: &source_key,
            version_fingerprint: &fingerprint,
            notes_id: None,
        };
        let (document, captured) = store
            .register_file(space, observation(Path::new("source.md")))
            .unwrap();
        let bind = |authorization| RenameBinding {
            space,
            document: &document,
            old_path: Path::new("/research/source.md"),
            authorization,
        };
        let (old_revision, _) = store.root_authorization(space).unwrap();
        store.revoke_root(space, root).unwrap();
        store.allow_root(space, root, &root_key).unwrap();
        assert!(matches!(
            store.rebind_renamed_text(
                bind(old_revision),
                observation(Path::new("renamed.md")),
                || panic!("a stale grant must fail before final verification"),
            ),
            Err(StoreError::RootNotAuthorized)
        ));
        let (revision, _) = store.root_authorization(space).unwrap();
        assert!(matches!(
            store.rebind_renamed_text(
                bind(revision),
                observation(Path::new("renamed.md")),
                || Err(StoreError::SourceChanged),
            ),
            Err(StoreError::SourceChanged)
        ));
        let old_path = Path::new("/research/source.md");
        assert_eq!(
            store.document_binding(space, &document).unwrap().unwrap().0,
            old_path
        );
        assert_eq!(
            store.version(captured).unwrap().unwrap().captured_path,
            old_path
        );
        let versions: i64 = store
            .0
            .query_row("SELECT count(*) FROM versions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(versions, 1);
    }
}
