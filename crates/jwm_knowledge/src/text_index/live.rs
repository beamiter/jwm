//! Reconcile opted-in knowledge sources from bounded inotify hints.

use super::{Result, TextIndex, TextIndexError, check_active, observe_root, require_attachment};
use crate::store::{Root, SpaceId, Store, StoreError};
use jwm_content_index::{
    RESEARCH_WALK_OPTIONS, ResearchWork, Root as CatalogRoot, Store as Catalog,
};
use jwm_file_core::{
    Cancellation, IndexContentChanges, IndexWatchSet, ScopedFlock, visit_watched_local_index,
};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read},
    time::{Duration, Instant, SystemTime},
};

const RECONCILE_INTERVAL: Duration = Duration::from_secs(30);
const MOUNT_TABLE_BYTES: u64 = 2 * 1024 * 1024;

pub struct LiveIndexWatch {
    root: Root,
    space: SpaceId,
    kernel: Option<IndexWatchSet>,
    mounts: [u8; 32],
    last_poll: SystemTime,
    next_rearm: Instant,
    reconcile: Reconcile,
    _owner: ScopedFlock<File>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Reconcile {
    Startup,
    Needed,
    Queued,
    Current,
}

impl LiveIndexWatch {
    pub fn root(&self) -> &Root {
        &self.root
    }

    fn rearm(&mut self, mounts: [u8; 32], cancel: &Cancellation) -> Result<()> {
        self.reconcile = Reconcile::Needed;
        self.kernel = arm_kernel(&self.root, cancel)?;
        self.mounts = mounts;
        self.next_rearm = Instant::now() + RECONCILE_INTERVAL;
        self.last_poll = SystemTime::now();
        Ok(())
    }

    fn queue_reconciliation(&mut self, store: &Store) -> Result<LiveIndexUpdate> {
        self.reconcile = Reconcile::Needed;
        let grant = store.guard_index_attachment(self.space, &self.root)?;
        store.ensure_index_refresh(self.space, &self.root)?;
        grant.commit().map_err(StoreError::Sql)?;
        self.reconcile = Reconcile::Queued;
        Ok(LiveIndexUpdate::Reconcile)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LiveIndexUpdate {
    Idle,
    Changed,
    /// Full reconciliation has been queued in the Knowledge store.
    Reconcile,
}

impl TextIndex {
    /// Arm one watcher per already published root in the derived profile.
    /// The first step queues a catch-up scan for the time before installation.
    pub fn watch_index_source(
        &self,
        store: &Store,
        space: SpaceId,
        root: &Root,
        cancel: &Cancellation,
    ) -> Result<Option<LiveIndexWatch>> {
        check_active(cancel)?;
        require_attachment(store, space, root)?;
        let (_observed, indexed_root) = observe_root(root)?;
        let Some(catalog) = self.existing_catalog(root)? else {
            return Ok(None);
        };
        if !catalog.indexed(&indexed_root)? {
            return Ok(None);
        }
        let Some(owner) =
            super::refresh::worker_lock(&self.catalog_directory(root).join("watch.lock"))?
        else {
            return Ok(None);
        };
        let mounts = mount_table_stamp()?;
        let kernel = arm_kernel(root, cancel)?;
        require_attachment(store, space, root)?;
        observe_root(root)?;
        Ok(Some(LiveIndexWatch {
            root: root.clone(),
            space,
            kernel,
            mounts,
            last_poll: SystemTime::now(),
            next_rearm: Instant::now() + RECONCILE_INTERVAL,
            reconcile: Reconcile::Startup,
            _owner: owner,
        }))
    }

    /// Consume one bounded event batch, checkpoint work, then publish verified
    /// files under the current Knowledge authorization. Call on a worker.
    pub fn step_index_source(
        &self,
        store: &Store,
        space: SpaceId,
        watch: &mut LiveIndexWatch,
        cancel: &Cancellation,
    ) -> Result<LiveIndexUpdate> {
        check_active(cancel)?;
        if watch.space != space {
            return Err(TextIndexError::RootNotAuthorized);
        }
        let root = watch.root.clone();
        require_attachment(store, space, &root)?;
        let now = SystemTime::now();
        let paused = now
            .duration_since(std::mem::replace(&mut watch.last_poll, now))
            .map_or(true, |elapsed| elapsed >= RECONCILE_INTERVAL);
        let Some(_writer) = self.refresh_writer()? else {
            if paused {
                watch.reconcile = Reconcile::Needed;
            }
            return Ok(LiveIndexUpdate::Idle);
        };
        if watch.reconcile == Reconcile::Needed {
            return watch.queue_reconciliation(store);
        }
        if store.has_index_refresh(space, &root)? {
            if watch.reconcile != Reconcile::Queued {
                watch.reconcile = Reconcile::Queued;
                return Ok(LiveIndexUpdate::Reconcile);
            }
            return Ok(LiveIndexUpdate::Idle);
        }
        if watch.reconcile == Reconcile::Queued {
            watch.reconcile = Reconcile::Current;
        }
        let (_observed, indexed_root) = observe_root(&root)?;
        let mounts = mount_table_stamp()?;
        if mounts != watch.mounts
            || paused
            || (watch.kernel.is_none() && Instant::now() >= watch.next_rearm)
        {
            watch.rearm(mounts, cancel)?;
            return watch.queue_reconciliation(store);
        }
        let Some(mut catalog) = self.existing_catalog(&root)? else {
            return watch.queue_reconciliation(store);
        };
        if watch.reconcile == Reconcile::Startup {
            // Ready checkpoints retain extraction work across a process gap.
            // Publish them first so the subsequent complete scan can reuse
            // those newly published versions while looking for missed edits.
            return if !catalog.research_pending(&indexed_root)? {
                watch.queue_reconciliation(store)
            } else {
                match advance_files(store, space, &root, &indexed_root, &mut catalog, cancel)? {
                    ResearchWork::Advanced => Ok(LiveIndexUpdate::Changed),
                    ResearchWork::Reconcile => watch.queue_reconciliation(store),
                    ResearchWork::Idle => Ok(LiveIndexUpdate::Idle),
                }
            };
        }
        let mut changed = false;
        if let Some(kernel) = watch.kernel.as_mut() {
            match kernel.content_changes() {
                Ok(IndexContentChanges::Files(changes)) if changes.is_empty() => {}
                Ok(IndexContentChanges::Files(changes)) => {
                    // Set this before writing: an error after draining the
                    // kernel must leave a route to reconcile the lost hints.
                    watch.reconcile = Reconcile::Needed;
                    let _grant = store.guard_index_attachment(space, &root)?;
                    changed = catalog.enqueue_research_files(&indexed_root, &changes, cancel)? != 0;
                    watch.reconcile = Reconcile::Current;
                }
                Ok(IndexContentChanges::Full) | Err(_) => {
                    watch.rearm(mounts, cancel)?;
                    return watch.queue_reconciliation(store);
                }
            }
        }
        if catalog.research_pending(&indexed_root)? {
            match advance_files(store, space, &root, &indexed_root, &mut catalog, cancel)? {
                ResearchWork::Advanced => changed = true,
                ResearchWork::Reconcile => return watch.queue_reconciliation(store),
                ResearchWork::Idle => {}
            }
        }
        Ok(if changed {
            LiveIndexUpdate::Changed
        } else {
            LiveIndexUpdate::Idle
        })
    }
}

fn advance_files(
    store: &Store,
    space: SpaceId,
    root: &Root,
    indexed_root: &CatalogRoot,
    catalog: &mut Catalog,
    cancel: &Cancellation,
) -> Result<ResearchWork> {
    if catalog.checkpoint_research_files(indexed_root, cancel)? == ResearchWork::Reconcile {
        return Ok(ResearchWork::Reconcile);
    }
    let _grant = store.guard_index_attachment(space, root)?;
    if store.has_index_refresh(space, root)? {
        return Ok(ResearchWork::Idle);
    }
    Ok(catalog.publish_research_files(indexed_root, cancel, || {
        observe_root(root)?;
        Ok(())
    })?)
}

fn arm_kernel(root: &Root, cancel: &Cancellation) -> Result<Option<IndexWatchSet>> {
    let (_held, index_root) = observe_root(root)?;
    let Ok(mut kernel) = IndexWatchSet::new_content() else {
        return Ok(None);
    };
    let scan = visit_watched_local_index(
        &root.path,
        index_root.identity,
        RESEARCH_WALK_OPTIONS,
        cancel,
        &mut kernel,
        |_| {},
    );
    check_active(cancel)?;
    Ok((!kernel.unavailable() && scan.is_ok_and(|scan| !scan.incomplete)).then_some(kernel))
}

fn mount_table_stamp() -> Result<[u8; 32]> {
    let mut information = Vec::new();
    File::open("/proc/self/mountinfo")?
        .take(MOUNT_TABLE_BYTES + 1)
        .read_to_end(&mut information)?;
    if information.len() as u64 > MOUNT_TABLE_BYTES {
        return Err(
            io::Error::other("Knowledge mount table exceeds the reconciliation budget").into(),
        );
    }
    Ok(Sha256::digest(information).into())
}
