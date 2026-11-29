//! All filesystem and database work for a root happens on its owning thread.
use super::{OPTIONS, ROOT_SLOT};
use jwm_file_core::{
    Cancellation, FileIdentity, FileKind, IndexChanges, IndexWatchSet, ListError, WalkSummary,
    WatchedDirectory, check_index_root, validate_indexed_regular, visit_index_children,
};
use jwm_file_index::{
    DirectoryDelta, IndexError, IndexScope, IndexedItem, NameIndex, SearchCursor, SearchOrder,
    SearchPage,
};
use std::ffi::OsStr;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

// inotify does not report mounting over an existing directory. Observe the
// mount namespace on the index thread, with both a memory cap and a time gate.
fn mount_table() -> Option<Vec<u8>> {
    const LIMIT: u64 = 4 * 1024 * 1024;
    let mut table = Vec::new();
    let read = std::fs::File::open("/proc/self/mountinfo")
        .ok()?
        .take(LIMIT + 1)
        .read_to_end(&mut table)
        .ok()?;
    (read > 0 && read as u64 <= LIMIT).then_some(table)
}

pub(super) struct RootIndex {
    root: PathBuf,
    identity: FileIdentity,
    db: NameIndex,
    scope: IndexScope,
    summary: WalkSummary,
    watches: Option<IndexWatchSet>,
    // If reconciliation lost events or failed after draining them, reuse
    // requires a full walk. An unchanged last committed DB never clears this.
    rebuild_due: bool,
    built_at: Instant,
    next_retry: Instant,
    mounts: Option<Vec<u8>>,
    next_mount_check: Instant,
}

impl RootIndex {
    pub fn new(root: PathBuf, identity: FileIdentity) -> Result<Self, IndexError> {
        let db = NameIndex::memory()?;
        let scope = db.register(ROOT_SLOT, &root, identity)?;
        Ok(Self {
            root,
            identity,
            db,
            scope,
            summary: WalkSummary::default(),
            watches: None,
            rebuild_due: true,
            built_at: Instant::now(),
            next_retry: Instant::now(),
            mounts: None,
            next_mount_check: Instant::now(),
        })
    }

    fn rebuild(&mut self, cancel: &Cancellation) -> Result<(), IndexError> {
        self.rebuild_due = true;
        // A full rebuild publishes a new registered instance in a single swap.
        // Drop the old watch set first to avoid double-consuming the kernel's
        // quota; rebuild_due prevents the old snapshot being presented as fresh.
        self.watches = None;
        let before = mount_table();
        let mut db = NameIndex::memory()?;
        let base = db.register(ROOT_SLOT, &self.root, self.identity)?;
        let mut watches = IndexWatchSet::new().ok();
        let mut result = if let Some(watch) = &mut watches {
            db.rebuild_watched(ROOT_SLOT, base, OPTIONS, cancel, watch)
        } else {
            db.rebuild(ROOT_SLOT, base, OPTIONS, cancel)
        };
        // A per-user watch limit can be below the Files directory budget.
        // Keep one complete unmonitored surface and rewalk it on the next attach.
        if result.is_err() && watches.as_ref().is_some_and(IndexWatchSet::unavailable) {
            watches = None;
            result = db.rebuild(ROOT_SLOT, base, OPTIONS, cancel);
        }
        let (scope, summary) = result?;
        let after = mount_table();
        if before != after {
            return Err(IndexError::Incomplete);
        }
        self.mounts = after;
        self.next_mount_check = Instant::now() + Duration::from_secs(2);
        self.db = db;
        self.scope = scope;
        self.summary = summary;
        self.watches = watches;
        self.built_at = Instant::now();
        self.rebuild_due = false;
        Ok(())
    }

    fn apply_changes(
        &mut self,
        dirty: Vec<WatchedDirectory>,
        cancel: &Cancellation,
    ) -> Result<(), IndexError> {
        self.rebuild_due = true;
        let mut deltas = Vec::with_capacity(dirty.len());
        let mut summaries = Vec::with_capacity(dirty.len());
        let mut total = self.summary;
        let mut path_bytes = 0usize;
        // Subtract all previous counts before adding the replacements: a move
        // across two dirty parents should not spuriously exhaust the root budget.
        for dir in &dirty {
            total.observed_names -= dir.observed_names;
            total.excluded_mounts -= dir.excluded_mounts;
        }
        for dir in dirty {
            let mut entries = Vec::new();
            let counts = visit_index_children(
                &self.root,
                self.identity,
                (&dir.relative, dir.identity),
                OPTIONS,
                cancel,
                |entry| {
                    path_bytes = path_bytes.saturating_add(entry.relative.as_os_str().len());
                    if path_bytes <= 32 * 1024 * 1024 {
                        entries.push((
                            entry.relative.to_owned(),
                            IndexedItem {
                                regular: entry.kind == FileKind::Regular,
                                directory: entry.kind == FileKind::Directory,
                                identity: entry.identity,
                                parent_identity: entry.parent_identity,
                            },
                        ));
                    }
                },
            )
            .map_err(IndexError::Walk)?;
            if path_bytes > 32 * 1024 * 1024 {
                return Err(IndexError::ByteBudget);
            }
            total.observed_names += counts.observed_names;
            total.excluded_mounts += counts.excluded_mounts;
            if counts.incomplete || total.observed_names > OPTIONS.entries {
                return Err(IndexError::Incomplete);
            }
            summaries.push((dir.descriptor, counts));
            deltas.push(DirectoryDelta {
                parent: dir.relative,
                identity: dir.identity,
                entries,
                namespace_changed: dir.namespace_changed,
            });
        }
        self.scope = self
            .db
            .update_directories(ROOT_SLOT, self.scope, &deltas, OPTIONS, cancel)?;
        if let Some(watch) = &mut self.watches {
            for (wd, counts) in summaries {
                watch.record_counts(wd, counts.observed_names, counts.excluded_mounts);
            }
        }
        self.summary = total;
        self.rebuild_due = false;
        Ok(())
    }

    pub fn sync(
        &mut self,
        force: bool,
        attaching: bool,
        cancel: &Cancellation,
    ) -> Result<WalkSummary, IndexError> {
        cancel.check().map_err(IndexError::Walk)?;
        if let Err(error) = check_index_root(&self.root, self.identity) {
            self.rebuild_due = true;
            return Err(IndexError::Walk(error));
        }
        self.check_mounts();
        if force || self.rebuild_due || (attaching && self.watches.is_none()) {
            self.rebuild(cancel)?;
        }
        // Recheck after initial enumeration and mutations. A continuously
        // changing tree must not be advertised as reconciled after the cap.
        for _ in 0..4 {
            match self.reconcile_once(cancel) {
                Ok(false) => return Ok(self.summary),
                Ok(true) => {}
                Err(IndexError::Walk(ListError::Cancelled)) => {
                    return Err(IndexError::Walk(ListError::Cancelled));
                }
                Err(_) => self.rebuild(cancel)?,
            }
        }
        self.rebuild_due = true;
        Err(IndexError::Incomplete)
    }

    // Consume a bounded batch. Once drained, any error must be remembered
    // until a full walk replaces the generation and its watch set.
    fn reconcile_once(&mut self, cancel: &Cancellation) -> Result<bool, IndexError> {
        let Some(watches) = &mut self.watches else {
            return Ok(false);
        };
        match watches.changes() {
            Ok(IndexChanges::Directories(dirs)) if dirs.is_empty() => Ok(false),
            Ok(IndexChanges::Directories(dirs)) => self.apply_changes(dirs, cancel).map(|()| true),
            Ok(IndexChanges::Full) | Err(_) => {
                self.rebuild_due = true;
                Err(IndexError::Incomplete)
            }
        }
    }

    fn check_mounts(&mut self) {
        let now = Instant::now();
        if now < self.next_mount_check {
            return;
        }
        self.next_mount_check = now + Duration::from_secs(2);
        let observed = mount_table();
        if observed != self.mounts
            || (self.limited_monitoring() && self.built_at.elapsed() >= Duration::from_secs(120))
        {
            self.rebuild_due = true;
        }
    }

    pub fn limited_monitoring(&self) -> bool {
        self.watches.is_none() || self.mounts.is_none()
    }

    pub fn published_scope(&self) -> Option<IndexScope> {
        (!self.rebuild_due).then_some(self.scope)
    }

    pub fn maintain(&mut self) {
        self.check_mounts();
        if self.rebuild_due {
            if Instant::now() >= self.next_retry {
                // Avoid spinning on unsupported/over-budget roots or churn.
                self.next_retry = Instant::now() + Duration::from_secs(10);
                let _ = self.sync(false, false, &Cancellation::default());
            }
        } else {
            let _ = self.reconcile_once(&Cancellation::default());
        }
    }

    pub fn query(
        &mut self,
        literal: &str,
        after: Option<&SearchCursor>,
        order: SearchOrder,
        cancel: &Cancellation,
    ) -> Result<SearchPage, IndexError> {
        self.sync(false, false, cancel)?;
        self.db
            .query_page(ROOT_SLOT, self.scope, literal, after, order, cancel)
    }

    pub fn reveal(
        &mut self,
        raw: &[u8],
        shown_scope: IndexScope,
        cancel: &Cancellation,
    ) -> Result<Option<IndexedItem>, IndexError> {
        self.sync(false, false, cancel)?;
        let observed = self.db.observed_regular(ROOT_SLOT, shown_scope, raw)?;
        if let Some(item) = observed {
            validate_indexed_regular(
                &self.root,
                self.identity,
                Path::new(OsStr::from_bytes(raw)),
                item.parent_identity,
                item.identity,
                cancel,
            )
            .map_err(IndexError::Walk)?;
        }
        Ok(observed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn monitored_index_age_alone_does_not_reset_pagination() {
        let root = std::env::temp_dir().join(format!(
            "jwm-mount-table-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let meta = std::fs::metadata(&root).unwrap();
        let mut index = RootIndex::new(
            root.clone(),
            FileIdentity {
                device: meta.dev(),
                inode: meta.ino(),
            },
        )
        .unwrap();
        let cancel = Cancellation::default();
        index.sync(false, true, &cancel).unwrap();
        let scope = index.scope;
        if !index.limited_monitoring() {
            index.built_at = Instant::now() - Duration::from_secs(121);
            index.next_mount_check = Instant::now();
            index.sync(false, true, &cancel).unwrap();
            assert_eq!(scope, index.scope);
            // Simulate a changed namespace observation; the next lookup must
            // obtain a new complete generation with fresh directory watches.
            index.mounts = Some(b"old mount table".to_vec());
            index.next_mount_check = Instant::now();
            index.sync(false, false, &cancel).unwrap();
            assert_ne!(scope, index.scope);
        }
        std::fs::remove_dir(root).unwrap();
    }
}
