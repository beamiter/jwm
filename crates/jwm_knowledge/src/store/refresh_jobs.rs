//! Durable requests for reconciliation of explicitly indexed roots.

use super::{Result, Root, SpaceId, Store, StoreError, decode_path};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::os::unix::ffi::OsStrExt;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexRefreshJob {
    pub(crate) space: SpaceId,
    pub(crate) root: Root,
    root_id: i64,
    request: String,
}

impl IndexRefreshJob {
    pub fn root(&self) -> &Root {
        &self.root
    }
}

impl Store {
    /// Coalesce refresh requests for the exact attached source. A worker
    /// processing an earlier request cannot acknowledge this later request.
    pub fn request_index_refresh(&self, space: SpaceId, root: &Root) -> Result<IndexRefreshJob> {
        let (root_id, request) = self
            .0
            .query_row(
                "INSERT INTO index_refresh_jobs (space_id,root_id,request)
                 SELECT sr.space_id,r.id,lower(hex(randomblob(16))) FROM space_roots sr
                 JOIN roots r ON r.id=sr.root_id WHERE sr.space_id=? AND r.path=? AND r.identity=?
                 ON CONFLICT(space_id,root_id) DO UPDATE SET request=excluded.request
                 RETURNING root_id,request",
                params![space.0, root.path.as_os_str().as_bytes(), root.identity],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .ok_or(StoreError::RootNotAuthorized)?;
        Ok(IndexRefreshJob {
            space,
            root: root.clone(),
            root_id,
            request,
        })
    }

    /// Read outstanding requests in this space, including those left by a
    /// cancelled worker or a previous process.
    pub fn pending_index_refreshes(&self, space: SpaceId) -> Result<Vec<IndexRefreshJob>> {
        let mut query = self.0.prepare(
            "SELECT r.id,r.path,r.identity,j.request FROM index_refresh_jobs j
             JOIN space_roots sr ON sr.space_id=j.space_id AND sr.root_id=j.root_id
             JOIN roots r ON r.id=sr.root_id WHERE sr.space_id=? ORDER BY r.path",
        )?;
        let rows = query.query_map([space.0], |row| {
            Ok(IndexRefreshJob {
                space,
                root_id: row.get(0)?,
                root: Root {
                    path: decode_path(row.get(1)?),
                    identity: row.get(2)?,
                },
                request: row.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Keep a pending reconciliation selected by a user or another worker.
    pub(crate) fn ensure_index_refresh(&self, space: SpaceId, root: &Root) -> Result<()> {
        self.0.execute(
            "INSERT INTO index_refresh_jobs (space_id,root_id,request)
             SELECT sr.space_id,r.id,lower(hex(randomblob(16))) FROM space_roots sr
             JOIN roots r ON r.id=sr.root_id WHERE sr.space_id=? AND r.path=? AND r.identity=?
             ON CONFLICT(space_id,root_id) DO NOTHING",
            params![space.0, root.path.as_os_str().as_bytes(), root.identity],
        )?;
        Ok(())
    }

    pub(crate) fn has_index_refresh(&self, space: SpaceId, root: &Root) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM index_refresh_jobs j JOIN roots r ON r.id=j.root_id
             WHERE j.space_id=? AND r.path=? AND r.identity=?)",
            params![space.0, root.path.as_os_str().as_bytes(), root.identity],
            |row| row.get(0),
        )?)
    }

    /// Hold the attachment stable for a bounded derived-index write. Callers
    /// acquire this guard before opening the catalog's write transaction.
    pub(crate) fn guard_index_attachment(
        &self,
        space: SpaceId,
        root: &Root,
    ) -> Result<Transaction<'_>> {
        let guard = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        let authorized = guard.query_row(
            "SELECT EXISTS(SELECT 1 FROM space_roots sr JOIN roots r ON r.id=sr.root_id
             WHERE sr.space_id=? AND r.path=? AND r.identity=?)",
            params![space.0, root.path.as_os_str().as_bytes(), root.identity],
            |row| row.get::<_, bool>(0),
        )?;
        if !authorized {
            return Err(StoreError::RootNotAuthorized);
        }
        Ok(guard)
    }

    pub(crate) fn index_refresh_is_current(&self, job: &IndexRefreshJob) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM index_refresh_jobs WHERE space_id=? AND root_id=? AND request=?)",
            params![job.space.0, job.root_id, job.request],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn finish_index_refresh(&self, job: &IndexRefreshJob) -> Result<bool> {
        Ok(self.0.execute(
            "DELETE FROM index_refresh_jobs WHERE space_id=? AND root_id=? AND request=?",
            params![job.space.0, job.root_id, job.request],
        )? == 1)
    }
}
