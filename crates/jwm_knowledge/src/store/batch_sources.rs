//! Atomic attachment of a batch of already verified local root observations.
use super::{Result, Root, SpaceId, Store, StoreError, absolute_path, ensure_source_slot};
use rusqlite::{TransactionBehavior, params};
use std::collections::BTreeMap;

impl Store {
    /// Observations must be obtained and rechecked by the filesystem caller.
    /// Duplicate identical roots are idempotent; conflicting observations fail.
    pub fn allow_roots(&mut self, space: SpaceId, roots: &[Root]) -> Result<()> {
        self.allow_root_batch(space, roots, None, false)
    }
    /// Capture before inspecting the requested directories. The guarded batch
    /// below rejects any intervening attachment/revocation, including ABA edits.
    pub fn root_revision(&self, space: SpaceId) -> Result<i64> {
        Ok(self.0.query_row(
            "SELECT root_revision FROM spaces WHERE id=?",
            [space.0],
            |row| row.get(0),
        )?)
    }
    /// Attach the batch and queue its default indexing in the same transaction.
    pub fn allow_roots_and_refresh(
        &mut self,
        space: SpaceId,
        roots: &[Root],
        expected_revision: i64,
    ) -> Result<()> {
        self.allow_root_batch(space, roots, Some(expected_revision), true)
    }
    fn allow_root_batch(
        &mut self,
        space: SpaceId,
        roots: &[Root],
        expected_revision: Option<i64>,
        refresh: bool,
    ) -> Result<()> {
        if roots.is_empty() {
            return Err(StoreError::Invalid(
                "Select between 1 and 20 source directories",
            ));
        }
        let mut unique = BTreeMap::new();
        for root in roots {
            let path = absolute_path(&root.path)?;
            if root.identity.is_empty() {
                return Err(StoreError::Invalid("Missing root identity"));
            }
            if let Some(previous) = unique.insert(path, &root.identity) {
                if previous != &root.identity {
                    return Err(StoreError::SourceChanged);
                }
            }
        }
        if unique.len() > 20 {
            return Err(StoreError::Invalid(
                "Select between 1 and 20 source directories",
            ));
        }
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let revision: i64 = tx.query_row(
            "SELECT root_revision FROM spaces WHERE id=?",
            [space.0],
            |row| row.get(0),
        )?;
        if expected_revision.is_some_and(|expected| expected != revision) {
            return Err(StoreError::RootNotAuthorized);
        }
        for (path, identity) in unique {
            let existing:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM space_roots sr JOIN roots r ON r.id=sr.root_id WHERE sr.space_id=? AND r.path=?)",params![space.0,path],|row|row.get(0))?;
            ensure_source_slot(&tx, space, existing)?;
            tx.execute(
                "INSERT INTO roots(path,identity) VALUES (?,?) ON CONFLICT DO NOTHING",
                params![path, identity],
            )?;
            tx.execute("DELETE FROM space_roots WHERE space_id=? AND root_id IN (SELECT id FROM roots WHERE path=? AND identity<>?)",params![space.0,path,identity])?;
            tx.execute("INSERT INTO space_roots(space_id,root_id) SELECT ?,id FROM roots WHERE path=? AND identity=? ON CONFLICT DO NOTHING",params![space.0,path,identity])?;
            if refresh {
                tx.execute("INSERT INTO index_refresh_jobs(space_id,root_id,request) SELECT sr.space_id,r.id,lower(hex(randomblob(16))) FROM space_roots sr JOIN roots r ON r.id=sr.root_id WHERE sr.space_id=? AND r.path=? AND r.identity=? ON CONFLICT(space_id,root_id) DO UPDATE SET request=excluded.request",params![space.0,path,identity])?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!(
                "jwm-batch-store-{}",
                crate::markdown::new_id().unwrap()
            )))
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn jobs(store: &Store, space: SpaceId) -> i64 {
        store
            .0
            .query_row(
                "SELECT count(*) FROM index_refresh_jobs WHERE space_id=?",
                [space.0],
                |row| row.get(0),
            )
            .unwrap()
    }
    fn root(n: usize) -> Root {
        Root {
            path: PathBuf::from(format!("/source-{n}")),
            identity: vec![n as u8 + 1; 29],
        }
    }
    #[test]
    fn batch_is_atomic_at_shared_capacity_and_queues_once_per_unique_root() {
        let dir = Fixture::new();
        let mut store = Store::at(&dir.0).unwrap();
        let space = store.create_space("Batch").unwrap();
        for i in 0..19 {
            store
                .add_remote_source(space, &format!("sftp://host.example/source-{i}"))
                .unwrap();
        }
        let rev = store.root_revision(space).unwrap();
        assert!(
            store
                .allow_roots_and_refresh(space, &[root(1), root(2)], rev)
                .is_err()
        );
        assert!(store.roots(space).unwrap().is_empty());
        assert!(jobs(&store, space) == 0);
        store
            .allow_roots_and_refresh(space, &[root(1), root(1)], rev)
            .unwrap();
        assert_eq!(store.roots(space).unwrap().len(), 1);
        store.allow_roots(space, &vec![root(1); 21]).unwrap();
        assert_eq!(jobs(&store, space), 1);
    }
    #[test]
    fn invalid_duplicate_conflict_and_revocation_cannot_partially_attach() {
        let dir = Fixture::new();
        let mut store = Store::at(&dir.0).unwrap();
        let space = store.create_space("Batch").unwrap();
        let mut bad = root(2);
        bad.path = "relative".into();
        assert!(store.allow_roots(space, &[root(1), bad]).is_err());
        assert!(store.roots(space).unwrap().is_empty());
        let mut conflict = root(1);
        conflict.identity = vec![9];
        assert!(store.allow_roots(space, &[root(1), conflict]).is_err());
        store.allow_roots(space, &[root(3)]).unwrap();
        let rev = store.root_revision(space).unwrap();
        store.revoke_root(space, &root(3).path).unwrap();
        assert!(
            store
                .allow_roots_and_refresh(space, &[root(1), root(2)], rev)
                .is_err()
        );
        assert!(store.roots(space).unwrap().is_empty());
        assert!(jobs(&store, space) == 0);
    }
}
