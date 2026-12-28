//! All filesystem and database work for a root happens on its owning thread.
mod mount_table;

use super::{OPTIONS, ROOT_SLOT};
use jwm_file_core::{
    Cancellation, FileIdentity, IndexChanges, IndexWatchSet, ListError, WalkOptions, WalkSummary,
    WatchedDirectory, check_index_root, validate_indexed_entry,
};
use jwm_file_index::{
    DirectoryDelta, IndexError, IndexScope, IndexedItem, NameIndex, SearchCursor, SearchFilter,
    SearchOrder, SearchPage,
};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

// Observed names include directories. This isolated candidate keeps small
// trees and limited-monitoring roots on the synchronous readiness path.
const DEFER_AT_NAMES: usize = 50_000;

pub(super) struct RootIndex {
    root: PathBuf,
    identity: FileIdentity,
    options: WalkOptions,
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
    expansion_failed: bool,
}

impl RootIndex {
    pub fn new(
        root: PathBuf,
        identity: FileIdentity,
        show_hidden: bool,
    ) -> Result<Self, IndexError> {
        let db = NameIndex::memory()?;
        let scope = db.register(ROOT_SLOT, &root, identity)?;
        Ok(Self {
            root,
            identity,
            options: WalkOptions {
                show_hidden,
                ..OPTIONS
            },
            db,
            scope,
            summary: WalkSummary::default(),
            watches: None,
            rebuild_due: true,
            built_at: Instant::now(),
            next_retry: Instant::now(),
            mounts: None,
            next_mount_check: Instant::now(),
            expansion_failed: false,
        })
    }

    fn rebuild(&mut self, cancel: &Cancellation) -> Result<(), IndexError> {
        self.rebuild_due = true;
        // A full rebuild publishes a new registered instance in a single swap.
        // Drop the old watch set first to avoid double-consuming the kernel's
        // quota; rebuild_due prevents the old snapshot being presented as fresh.
        self.watches = None;
        let before = mount_table::read(&self.root);
        let mut db = NameIndex::memory_deferred_trigrams()?;
        let base = db.register(ROOT_SLOT, &self.root, self.identity)?;
        let mut watches = IndexWatchSet::new_metadata().ok();
        let mut result = if let Some(watch) = &mut watches {
            db.rebuild_watched(ROOT_SLOT, base, self.options, cancel, watch)
        } else {
            db.rebuild(ROOT_SLOT, base, self.options, cancel)
        };
        // A per-user watch limit can be below the Files directory budget.
        // Keep one complete unmonitored surface and rewalk it on the next attach.
        if result.is_err() && watches.as_ref().is_some_and(IndexWatchSet::unavailable) {
            watches = None;
            result = db.rebuild(ROOT_SLOT, base, self.options, cancel);
        }
        let (scope, summary) = result?;
        if summary.observed_names < DEFER_AT_NAMES || watches.is_none() || before.is_none() {
            db.materialize_trigrams(ROOT_SLOT, scope, cancel)?;
        }
        let after = mount_table::read(&self.root);
        if before != after {
            return Err(IndexError::Incomplete);
        }
        self.expansion_failed = false;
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
        for dir in dirty.iter().filter(|dir| !dir.metadata_only()) {
            total.observed_names -= dir.observed_names;
            total.excluded_mounts -= dir.excluded_mounts;
        }
        for dir in dirty {
            let mut entries = Vec::new();
            let counts = dir
                .visit_changes(&self.root, self.identity, self.options, cancel, |entry| {
                    path_bytes = path_bytes.saturating_add(entry.relative.as_os_str().len());
                    if path_bytes <= 32 * 1024 * 1024 {
                        entries.push((entry.relative.to_owned(), IndexedItem::from(entry)));
                    }
                })
                .map_err(IndexError::Walk)?;
            if path_bytes > 32 * 1024 * 1024 {
                return Err(IndexError::ByteBudget);
            }
            if !dir.metadata_only() {
                total.observed_names += counts.observed_names;
                total.excluded_mounts += counts.excluded_mounts;
                summaries.push((dir.descriptor, counts));
            }
            if counts.incomplete || total.observed_names > self.options.entries {
                return Err(IndexError::Incomplete);
            }
            deltas.push(DirectoryDelta {
                metadata_only: dir.metadata_only(),
                modified: counts.directory_modified,
                parent: dir.relative,
                identity: dir.identity,
                entries,
                namespace_changed: dir.namespace_changed,
            });
        }
        self.scope =
            self.db
                .update_directories(ROOT_SLOT, self.scope, &deltas, self.options, cancel)?;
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
        let observed = mount_table::read(&self.root);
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

    #[cfg(test)]
    pub fn trigrams_ready_for_test(&self) -> bool {
        self.db.trigrams_ready()
    }

    pub fn can_expand_trigrams(&self) -> bool {
        !self.rebuild_due
            && !self.limited_monitoring()
            && !self.expansion_failed
            && !self.db.trigrams_ready()
    }

    pub fn expand_trigrams(&mut self, cancel: &Cancellation) {
        if self.can_expand_trigrams() {
            match self.db.materialize_trigrams(ROOT_SLOT, self.scope, cancel) {
                Ok(()) | Err(IndexError::Walk(ListError::Cancelled)) => {}
                Err(_) => self.expansion_failed = true,
            }
        }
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

    #[cfg(test)]
    pub fn query(
        &mut self,
        literal: &str,
        after: Option<&SearchCursor>,
        order: SearchOrder,
        cancel: &Cancellation,
    ) -> Result<SearchPage, IndexError> {
        self.query_filtered(literal, after, order, SearchFilter::default(), cancel)
    }

    pub fn query_filtered(
        &mut self,
        literal: &str,
        after: Option<&SearchCursor>,
        order: SearchOrder,
        filter: SearchFilter,
        cancel: &Cancellation,
    ) -> Result<SearchPage, IndexError> {
        self.sync(false, false, cancel)?;
        self.db
            .query_page_filtered(ROOT_SLOT, self.scope, literal, after, order, filter, cancel)
    }

    pub fn reveal(
        &mut self,
        raw: &[u8],
        shown_scope: IndexScope,
        cancel: &Cancellation,
    ) -> Result<Option<IndexedItem>, IndexError> {
        self.sync(false, false, cancel)?;
        let Some(item) = self.db.observed_revealable(ROOT_SLOT, shown_scope, raw)? else {
            return Ok(None);
        };
        let kind = item.reveal_kind().ok_or(IndexError::Incomplete)?;
        validate_indexed_entry(
            &self.root,
            self.identity,
            Path::new(OsStr::from_bytes(raw)),
            item.parent_identity,
            item.identity,
            kind,
            cancel,
        )
        .map_err(IndexError::Walk)?;
        Ok(Some(item))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn metadata_deltas_refresh_writes_hard_links_and_parent_times_without_rebuilding() {
        use std::{fs, io::Write};

        let root = std::env::temp_dir().join(format!(
            "jwm-metadata-delta-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let folder = root.join("sub");
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join("needle");
        fs::write(&file, b"abc").unwrap();
        fs::hard_link(&file, root.join("alias")).unwrap();
        fs::write(folder.join("other"), b"other").unwrap();
        fs::write(folder.join(".hidden"), b"hidden").unwrap();
        let meta = fs::metadata(&root).unwrap();
        let mut index = RootIndex::new(
            root.clone(),
            FileIdentity {
                device: meta.dev(),
                inode: meta.ino(),
            },
            false,
        )
        .unwrap();
        let cancel = Cancellation::default();
        let initial = index.sync(false, true, &cancel).unwrap();
        let observed = |cache: &RootIndex, key: &[u8]| {
            cache
                .db
                .observed_revealable(ROOT_SLOT, cache.scope, key)
                .unwrap()
                .unwrap()
        };
        let original = observed(&index, b"sub/needle");
        assert_eq!(original.bytes, Some(3));
        assert_eq!(
            original.modified,
            fs::metadata(&file).unwrap().modified().ok()
        );
        assert_eq!(observed(&index, b"sub").bytes, None);
        let scope = index.scope;
        let mut writer = fs::OpenOptions::new().append(true).open(&file).unwrap();
        writer.write_all(b"defg").unwrap();
        let IndexChanges::Directories(dirs) = index.watches.as_mut().unwrap().changes().unwrap()
        else {
            panic!("write required a full scan");
        };
        assert_eq!(dirs.len(), 1);
        assert!(dirs[0].metadata_only());
        let delta = dirs[0]
            .visit_changes(&root, index.identity, index.options, &cancel, |_| {})
            .unwrap();
        assert_eq!(delta.observed_names, 1);
        index.apply_changes(dirs, &cancel).unwrap();
        assert_ne!(scope, index.scope);
        assert_eq!(index.summary, initial);
        assert_eq!(observed(&index, b"sub/needle").bytes, Some(7));
        assert_eq!(observed(&index, b"alias").bytes, Some(7));
        assert_eq!(observed(&index, b"sub/other").bytes, Some(5));

        // The close alone must not invalidate cursors a second time.
        let scope = index.scope;
        drop(writer);
        // IN_CLOSE_WRITE is delivered on the final close. A concurrent
        // process launch can briefly retain the descriptor until exec.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !index.reconcile_once(&cancel).unwrap() {
            assert!(
                Instant::now() < deadline,
                "missing close-write notification"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(scope, index.scope);
        let past = UNIX_EPOCH + Duration::new(1_234_567_890, 123_456_789);
        for (path, key) in [(&file, b"sub/needle".as_slice()), (&folder, b"sub")] {
            let scope = index.scope;
            fs::File::open(path).unwrap().set_modified(past).unwrap();
            assert!(index.reconcile_once(&cancel).unwrap());
            assert_ne!(scope, index.scope);
            assert_eq!(
                observed(&index, key).modified,
                fs::metadata(path).unwrap().modified().ok()
            );
            assert_eq!(index.summary, initial);
        }
        assert_eq!(
            observed(&index, b"alias").modified,
            observed(&index, b"sub/needle").modified
        );

        // Creating a child updates the folder's timestamp without a separate
        // metadata notification for the folder in its parent.
        fs::write(folder.join("created"), b"yes").unwrap();
        assert!(index.reconcile_once(&cancel).unwrap());
        assert_eq!(index.summary.observed_names, initial.observed_names + 1);
        let changed = observed(&index, b"sub");
        assert_eq!(
            changed.modified,
            fs::metadata(&folder).unwrap().modified().ok()
        );
        let new_item = observed(&index, b"sub/created");
        let edited = observed(&index, b"sub/needle");
        index.sync(true, false, &cancel).unwrap();
        assert_eq!(changed, observed(&index, b"sub"));
        assert_eq!(new_item, observed(&index, b"sub/created"));
        assert_eq!(edited, observed(&index, b"sub/needle"));
        fs::remove_dir_all(root).unwrap();
    }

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
            false,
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

    #[test]
    fn hidden_mode_is_retained_in_dirty_directory_deltas_and_forced_rebuilds() {
        let root = std::env::temp_dir().join(format!(
            "jwm-hidden-delta-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("needle-visible"), b"visible").unwrap();
        std::fs::write(root.join(".needle-initial"), b"hidden").unwrap();
        let metadata = std::fs::metadata(&root).unwrap();
        let identity = FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        let mut index = RootIndex::new(root.clone(), identity, true).unwrap();
        let cancel = Cancellation::default();
        index.sync(false, true, &cancel).unwrap();
        std::fs::write(root.join(".needle-added"), b"new hidden").unwrap();
        if let Some(watches) = &mut index.watches {
            let deadline = Instant::now() + Duration::from_secs(5);
            let dirty = loop {
                match watches.changes().unwrap() {
                    IndexChanges::Directories(dirty) if !dirty.is_empty() => break dirty,
                    IndexChanges::Directories(_) => {
                        assert!(Instant::now() < deadline);
                        std::thread::yield_now();
                    }
                    IndexChanges::Full => {
                        panic!("one file creation should permit an incremental delta")
                    }
                }
            };
            index.apply_changes(dirty, &cancel).unwrap();
            let page = index
                .query("needle", None, SearchOrder::Path, &cancel)
                .unwrap();
            assert_eq!(
                page.paths,
                [
                    b".needle-added".to_vec(),
                    b".needle-initial".to_vec(),
                    b"needle-visible".to_vec()
                ]
            );
        }
        index.sync(true, false, &cancel).unwrap();
        let page = index
            .query("needle", None, SearchOrder::Path, &cancel)
            .unwrap();
        assert_eq!(
            page.paths,
            [
                b".needle-added".to_vec(),
                b".needle-initial".to_vec(),
                b"needle-visible".to_vec()
            ]
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
