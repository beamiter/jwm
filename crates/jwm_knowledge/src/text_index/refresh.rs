//! Run durable reconciliation requests with write locks scoped to publication.

use super::{Result, TextIndex, TextIndexError, check_active};
use crate::store::{IndexRefreshJob, Store};
use jwm_content_index::Scan;
use jwm_file_core::{Cancellation, ScopedFlock};
use rustix::fs::FlockOperation;
use std::{
    fs::{File, OpenOptions},
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

#[derive(Debug)]
pub enum IndexRefreshOutcome {
    Indexed(Scan),
    /// Another worker holds the profile's writer lock. The request remains queued.
    Waiting,
    Superseded,
}

impl TextIndex {
    /// Process one committed reconciliation request. A crash or failed scan
    /// leaves the request ready for a worker to retry against the live root.
    pub fn run_index_refresh(
        &self,
        store: &Store,
        job: &IndexRefreshJob,
        cancel: &Cancellation,
    ) -> Result<IndexRefreshOutcome> {
        check_active(cancel)?;
        if !store.index_refresh_is_current(job)? {
            return Ok(IndexRefreshOutcome::Superseded);
        }
        let Some(_writer) = self.refresh_writer()? else {
            return Ok(IndexRefreshOutcome::Waiting);
        };
        if !store.index_refresh_is_current(job)? {
            return Ok(IndexRefreshOutcome::Superseded);
        }
        let rebuilt = self.rebuild_guarded(store, job.space, job.root(), cancel, || {
            if !store.index_refresh_is_current(job)? {
                return Err(TextIndexError::CursorExpired);
            }
            Ok(())
        });
        if !store.index_refresh_is_current(job)? {
            return Ok(IndexRefreshOutcome::Superseded);
        }
        let scan = rebuilt?;
        // The catalog commits before the acknowledgement. Replaying a request
        // after a crash here reconciles the already published file versions.
        if store.finish_index_refresh(job)? {
            Ok(IndexRefreshOutcome::Indexed(scan))
        } else {
            Ok(IndexRefreshOutcome::Superseded)
        }
    }

    pub(super) fn refresh_writer(&self) -> Result<Option<ScopedFlock<File>>> {
        worker_lock(&self.0.join("refresh-writer.lock"))
    }
}

pub(super) fn worker_lock(path: &Path) -> Result<Option<ScopedFlock<File>>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.mode() & 0o077 != 0
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.nlink() != 1
    {
        return Err(io::Error::other("Knowledge worker lock must be private").into());
    }
    match ScopedFlock::lock(file, FlockOperation::NonBlockingLockExclusive) {
        Ok(guard) => Ok(Some(guard)),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error.into()),
    }
}
