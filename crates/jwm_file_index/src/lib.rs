#![cfg(target_os = "linux")]

mod delta;
mod filter;
mod query;

pub use delta::DirectoryDelta;
use delta::{INSERT_ENTRY, advance_generation, insert_entry};
pub use filter::SearchFilter;
pub use query::{SearchKind, SearchOrder};

use jwm_file_core::{
    Cancellation, FileIdentity, FileKind, IndexEntry, IndexWatchSet, ListError, WalkOptions,
    WalkSummary, visit_local_index, visit_watched_local_index,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SCHEMA: &str = include_str!("schema.sql");
const INSERT_TRIGGER: &str = include_str!("entries_insert_trigger.sql");
const DELETE_TRIGGER: &str = include_str!("entries_delete_trigger.sql");
const PAGE_SIZE: usize = 50;
const MAX_QUERY_BYTES: usize = jwm_file_core::NameQuery::MAX_BYTES;
const MAX_INDEXED_PATH_BYTES: usize = 32 * 1024 * 1024;
const MAX_REGISTERED_ROOTS: i64 = 8;
const REBUILD_FTS_BATCH: i64 = 4096;

// Drive selective filename searches from FTS, not one FTS probe per candidate
// path. The raw-key bound otherwise favors the entries covering index first.
const TRIGRAM_PAGE_SQL: &str =
    "SELECT e.raw_key,e.item_identity,e.parent_identity,e.regular,e.directory,e.bytes,e.mtime_sec,e.mtime_nsec FROM names
    CROSS JOIN entries e ON e.id=names.rowid JOIN roots r ON r.id=e.root_id
    WHERE r.id=?1 AND r.enabled AND names MATCH ?2 AND e.raw_key>?3
    ORDER BY e.raw_key LIMIT ?4";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IndexScope {
    incarnation: [u8; 16],
    generation: i64,
}

#[derive(Debug)]
pub enum IndexError {
    Sql(rusqlite::Error),
    Walk(ListError),
    StaleScope,
    Incomplete,
    ByteBudget,
    InvalidRoot,
    RootBudget,
}

impl From<rusqlite::Error> for IndexError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Sql(value)
    }
}

/// Metadata observed during a complete index walk. It is not a live handle or
/// authorization to operate on the current pathname.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IndexedItem {
    pub identity: FileIdentity,
    pub parent_identity: FileIdentity,
    pub regular: bool,
    pub directory: bool,
    pub bytes: Option<u64>,
    pub modified: Option<SystemTime>,
}

impl From<IndexEntry<'_>> for IndexedItem {
    fn from(entry: IndexEntry<'_>) -> Self {
        Self {
            identity: entry.identity,
            parent_identity: entry.parent_identity,
            regular: entry.kind == FileKind::Regular,
            directory: entry.kind == FileKind::Directory,
            bytes: entry.bytes,
            modified: entry.modified,
        }
    }
}

impl IndexedItem {
    pub fn reveal_kind(self) -> Option<FileKind> {
        match (self.regular, self.directory) {
            (true, false) => Some(FileKind::Regular),
            (false, true) => Some(FileKind::Directory),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct SearchCursor {
    root_id: i64,
    scope: IndexScope,
    literal: String,
    after: Vec<u8>,
    order: SearchOrder,
    filter: SearchFilter,
    tier: i64,
    depth: i64,
}

#[derive(Debug, Default)]
pub struct SearchPage {
    pub paths: Vec<Vec<u8>>,
    /// Identity observations in the same order as paths.
    pub items: Vec<IndexedItem>,
    pub scope: Option<IndexScope>,
    pub next: Option<SearchCursor>,
}

pub struct NameIndex {
    connection: Connection,
    characters: query::CharacterSet,
    root_budget: i64,
    trigrams_ready: bool,
}

impl NameIndex {
    /// A process-local index; this entry point never creates a database file.
    pub fn memory() -> Result<Self, IndexError> {
        Self::memory_with_trigrams(true, MAX_REGISTERED_ROOTS)
    }

    /// A single-root index with exact scans until explicitly materialized.
    /// The base generation, watcher discipline, and query cursors are unchanged.
    pub fn memory_deferred_trigrams() -> Result<Self, IndexError> {
        Self::memory_with_trigrams(false, 1)
    }

    fn memory_with_trigrams(trigrams_ready: bool, root_budget: i64) -> Result<Self, IndexError> {
        let connection = Connection::open_in_memory()?;
        query::register_display_predicate(&connection)?;
        connection.execute_batch(SCHEMA)?;
        if trigrams_ready {
            connection.execute_batch(INSERT_TRIGGER)?;
            connection.execute_batch(DELETE_TRIGGER)?;
        }
        Ok(Self {
            connection,
            characters: query::CharacterSet::default(),
            root_budget,
            trigrams_ready,
        })
    }

    pub fn trigrams_ready(&self) -> bool {
        self.trigrams_ready
    }

    /// Materialize a completed single-root generation on the owning thread.
    /// Cancellation or SQL failure leaves exact scans and the same scope usable.
    pub fn materialize_trigrams(
        &mut self,
        id: i64,
        scope: IndexScope,
        cancel: &Cancellation,
    ) -> Result<(), IndexError> {
        cancel.check().map_err(IndexError::Walk)?;
        self.completed_root(id, scope)?;
        if self.trigrams_ready {
            return Ok(());
        }
        let active = cancel.clone();
        self.connection
            .progress_handler(1000, Some(move || active.check().is_err()))?;
        let result =
            self.materialize_trigrams_checked(id, || cancel.check().map_err(IndexError::Walk));
        self.connection.progress_handler(0, None::<fn() -> bool>)?;
        if result.is_err() {
            cancel.check().map_err(IndexError::Walk)?;
        }
        result
    }

    fn materialize_trigrams_checked(
        &mut self,
        id: i64,
        mut check: impl FnMut() -> Result<(), IndexError>,
    ) -> Result<(), IndexError> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        write_rebuild_trigrams(&tx, id, &mut check)?;
        tx.execute_batch(DELETE_TRIGGER)?;
        check()?;
        tx.commit()?;
        self.trigrams_ready = true;
        Ok(())
    }

    pub fn register(
        &self,
        id: i64,
        root: &Path,
        identity: FileIdentity,
    ) -> Result<IndexScope, IndexError> {
        let raw = root.as_os_str().as_bytes();
        if !root.is_absolute()
            || raw.len() > 4096
            || raw.contains(&0)
            || root.components().any(|part| part == Component::ParentDir)
        {
            return Err(IndexError::InvalidRoot);
        }
        let roots: i64 = self
            .connection
            .query_row("SELECT count(*) FROM roots", [], |row| row.get(0))?;
        if roots >= self.root_budget {
            return Err(IndexError::RootBudget);
        }
        let encoded = encode_identity(identity);
        let incarnation = self
            .connection
            .query_row(
                "INSERT INTO roots(id,incarnation,raw_root,root_identity,enabled,generation)
             VALUES (?1,randomblob(16),?2,?3,1,0) RETURNING incarnation",
                params![id, raw, encoded.as_slice()],
                |row| row.get::<_, Vec<u8>>(0),
            )?
            .try_into()
            .map_err(|_| IndexError::InvalidRoot)?;
        Ok(IndexScope {
            incarnation,
            generation: 0,
        })
    }

    pub fn revoke(&mut self, id: i64, scope: IndexScope) -> Result<(), IndexError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let n = transaction.execute(
            "DELETE FROM roots WHERE id=?1 AND enabled AND incarnation=?2 AND generation=?3",
            params![id, scope.incarnation.as_slice(), scope.generation],
        )?;
        if n != 1 {
            return Err(IndexError::StaleScope);
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn rebuild(
        &mut self,
        id: i64,
        scope: IndexScope,
        options: WalkOptions,
        cancel: &Cancellation,
    ) -> Result<(IndexScope, WalkSummary), IndexError> {
        self.rebuild_inner(id, scope, options, cancel, None)
    }

    /// Arm directory watches before reading their children in the initial walk.
    pub fn rebuild_watched(
        &mut self,
        id: i64,
        scope: IndexScope,
        options: WalkOptions,
        cancel: &Cancellation,
        watch: &mut IndexWatchSet,
    ) -> Result<(IndexScope, WalkSummary), IndexError> {
        self.rebuild_inner(id, scope, options, cancel, Some(watch))
    }

    fn rebuild_inner(
        &mut self,
        id: i64,
        scope: IndexScope,
        options: WalkOptions,
        cancel: &Cancellation,
        watch: Option<&mut IndexWatchSet>,
    ) -> Result<(IndexScope, WalkSummary), IndexError> {
        let (root, identity) = self.root_for(id, scope)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let fresh = advance_generation(&tx, id, scope)?;
        tx.execute("DELETE FROM entries WHERE root_id=?1", [id])?;
        // The delete trigger retires the previous names above. Batch new
        // trigrams only during this full rebuild; incremental updates keep
        // both triggers. SQLite rolls back schema and data together.
        if self.trigrams_ready {
            tx.execute_batch("DROP TRIGGER entries_insert")?;
        }
        let mut count = 0usize;
        let mut bytes = 0usize;
        let mut insert = tx.prepare(INSERT_ENTRY)?;
        let mut written = Ok(());
        let mut visit = |entry: IndexEntry<'_>| {
            if written.is_err() {
                return;
            }
            count += 1;
            bytes = bytes.saturating_add(entry.relative.as_os_str().len());
            if bytes > MAX_INDEXED_PATH_BYTES {
                written = Err(IndexError::ByteBudget);
                return;
            }
            let item = IndexedItem::from(entry);
            written = insert_entry(&mut insert, &mut self.characters, id, entry.relative, item);
        };
        let summary = match watch {
            Some(watch) => {
                visit_watched_local_index(&root, identity, options, cancel, watch, &mut visit)
            }
            None => visit_local_index(&root, identity, options, cancel, &mut visit),
        }
        .map_err(IndexError::Walk)?;
        written?;
        drop(insert);
        if summary.incomplete {
            return Err(IndexError::Incomplete);
        }
        cancel.check().map_err(IndexError::Walk)?;
        if self.trigrams_ready {
            write_rebuild_trigrams(&tx, id, || cancel.check().map_err(IndexError::Walk))?;
        }
        tx.execute(
            "UPDATE roots SET entry_count=?1,path_bytes=?2,max_entries=?4,max_dirs=?5,max_depth=?6,
             show_hidden=?7 WHERE id=?3",
            params![
                count as i64,
                bytes as i64,
                id,
                options.entries as i64,
                options.directories as i64,
                options.depth as i64,
                options.show_hidden
            ],
        )?;
        tx.commit()?;
        Ok((fresh, summary))
    }

    pub fn search(
        &self,
        id: i64,
        scope: IndexScope,
        literal: &str,
    ) -> Result<Vec<Vec<u8>>, IndexError> {
        Ok(self.search_page(id, scope, literal, None)?.paths)
    }

    /// Return at most one bounded page from the same completed search scope.
    pub fn search_page(
        &self,
        id: i64,
        scope: IndexScope,
        literal: &str,
        cursor: Option<&SearchCursor>,
    ) -> Result<SearchPage, IndexError> {
        self.ordered_page(
            id,
            scope,
            literal,
            cursor,
            SearchOrder::Path,
            &SearchFilter::default(),
        )
    }

    pub fn observed_regular(
        &self,
        id: i64,
        scope: IndexScope,
        raw_key: &[u8],
    ) -> Result<Option<IndexedItem>, IndexError> {
        Ok(self
            .observed_revealable(id, scope, raw_key)?
            .filter(|item| item.regular))
    }

    /// Lookup a file or directory by its exact native relative key in the current complete
    /// generation. Callers must revalidate live ancestry and the item before showing a reveal.
    pub fn observed_revealable(
        &self,
        id: i64,
        scope: IndexScope,
        raw_key: &[u8],
    ) -> Result<Option<IndexedItem>, IndexError> {
        self.completed_root(id, scope)?;
        if raw_key.is_empty() || raw_key.len() > 4096 || raw_key.contains(&0) {
            return Ok(None);
        }
        let saved = self
            .connection
            .query_row(
                "SELECT raw_key,item_identity,parent_identity,regular,directory,bytes,mtime_sec,mtime_nsec FROM entries
                 WHERE root_id=?1 AND raw_key=?2",
                params![id, raw_key],
                read_item,
            )
            .optional()?;
        Ok(saved.filter(|item| item.reveal_kind().is_some()))
    }

    fn completed_root(
        &self,
        id: i64,
        scope: IndexScope,
    ) -> Result<(PathBuf, FileIdentity), IndexError> {
        let root = self.root_for(id, scope)?;
        if scope.generation == 0 {
            return Err(IndexError::Incomplete);
        }
        Ok(root)
    }

    fn root_for(&self, id: i64, scope: IndexScope) -> Result<(PathBuf, FileIdentity), IndexError> {
        let (raw, encoded) = self
            .connection
            .query_row(
                "SELECT raw_root,root_identity FROM roots
             WHERE id=?1 AND enabled AND incarnation=?2 AND generation=?3",
                params![id, scope.incarnation.as_slice(), scope.generation],
                |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?)),
            )
            .optional()?
            .ok_or(IndexError::StaleScope)?;
        let identity = decode_identity(&encoded).ok_or(IndexError::InvalidRoot)?;
        Ok((PathBuf::from(OsString::from_vec(raw)), identity))
    }
}

fn read_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<IndexedItem> {
    let identity = |column: usize| {
        let bytes: [u8; 16] = row.get(column)?;
        decode_identity(&bytes).ok_or(rusqlite::Error::InvalidQuery)
    };
    Ok(IndexedItem {
        identity: identity(1)?,
        parent_identity: identity(2)?,
        regular: row.get(3)?,
        directory: row.get(4)?,
        bytes: row
            .get::<_, Option<i64>>(5)?
            .map(u64::try_from)
            .transpose()
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        modified: decode_modified(row.get(6)?, row.get(7)?),
    })
}

// Match stat's signed seconds and positive nanosecond remainder, including
// the interval just before the Unix epoch. SQLite REAL would lose precision.
fn encode_modified(time: Option<SystemTime>) -> (Option<i64>, Option<u32>) {
    let Some(time) = time else {
        return (None, None);
    };
    let nanos = match time.duration_since(UNIX_EPOCH) {
        Ok(value) => value.as_nanos() as i128,
        Err(error) => -(error.duration().as_nanos() as i128),
    };
    (
        Some(nanos.div_euclid(1_000_000_000) as i64),
        Some(nanos.rem_euclid(1_000_000_000) as u32),
    )
}

fn decode_modified(seconds: Option<i64>, nanos: Option<u32>) -> Option<SystemTime> {
    let seconds = seconds?;
    let nanos = nanos.filter(|n| *n < 1_000_000_000)?;
    if seconds < 0 {
        UNIX_EPOCH
            .checked_sub(Duration::from_secs(seconds.unsigned_abs()))?
            .checked_add(Duration::from_nanos(u64::from(nanos)))
    } else {
        UNIX_EPOCH.checked_add(Duration::new(seconds as u64, nanos))
    }
}

fn decode_identity(encoded: &[u8]) -> Option<FileIdentity> {
    let (device, inode) = encoded.split_at_checked(8)?;
    Some(FileIdentity {
        device: u64::from_le_bytes(device.try_into().ok()?),
        inode: u64::from_le_bytes(inode.try_into().ok()?),
    })
}

fn encode_identity(identity: FileIdentity) -> [u8; 16] {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&identity.device.to_le_bytes());
    bytes[8..].copy_from_slice(&identity.inode.to_le_bytes());
    bytes
}

fn write_rebuild_trigrams(
    tx: &Transaction<'_>,
    root: i64,
    mut check: impl FnMut() -> Result<(), IndexError>,
) -> Result<(), IndexError> {
    // Each write is bounded so cancellation can be observed between batches.
    // All implicit entry row IDs are positive.
    let mut previous = 0;
    loop {
        check()?;
        let next: Option<i64> = tx.query_row(
            "SELECT max(id) FROM (
                SELECT id FROM entries NOT INDEXED WHERE id>?1 AND root_id=?2
                ORDER BY id LIMIT ?3
            )",
            params![previous, root, REBUILD_FTS_BATCH],
            |row| row.get(0),
        )?;
        let Some(next) = next else { break };
        tx.execute(
            "INSERT INTO names(rowid, folded)
             SELECT id, folded FROM entries NOT INDEXED
             WHERE id>?1 AND id<=?2 AND root_id=?3 ORDER BY id",
            params![previous, next, root],
        )?;
        previous = next;
    }
    check()?;
    tx.execute_batch(INSERT_TRIGGER)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_file_core::DirectoryHandle;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let time = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let next = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "jwm-file-index-{}-{time}-{next}",
                std::process::id()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn identity(&self) -> FileIdentity {
            DirectoryHandle::open(&self.0).unwrap().identity()
        }

        fn file(&self, name: &[u8]) {
            fs::write(self.0.join(OsString::from_vec(name.to_vec())), b"data").unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn options() -> WalkOptions {
        WalkOptions {
            entries: 32,
            directories: 8,
            depth: 3,
            show_hidden: false,
        }
    }

    #[test]
    fn deferred_materialization_needs_a_completed_single_root_and_keeps_empty_scope_stable() {
        let f = Fixture::new();
        let other = Fixture::new();
        let mut index = NameIndex::memory_deferred_trigrams().unwrap();
        let initial = index.register(1, &f.0, f.identity()).unwrap();
        let cancel = Cancellation::default();
        assert!(matches!(
            index.register(2, &other.0, other.identity()),
            Err(IndexError::RootBudget)
        ));
        assert!(matches!(
            index.materialize_trigrams(1, initial, &cancel),
            Err(IndexError::Incomplete)
        ));
        let (scope, _) = index.rebuild(1, initial, options(), &cancel).unwrap();
        assert!(matches!(
            index.materialize_trigrams(1, initial, &cancel),
            Err(IndexError::StaleScope)
        ));
        assert!(!index.trigrams_ready());
        index.materialize_trigrams(1, scope, &cancel).unwrap();
        index.materialize_trigrams(1, scope, &cancel).unwrap();
        assert!(index.trigrams_ready());
        let page = index.search_page(1, scope, "absent", None).unwrap();
        assert_eq!(page.scope, Some(scope));
        assert!(page.paths.is_empty());
    }

    #[test]
    fn deferred_materialization_preserves_cursors_and_rolls_back_cancelled_postings_and_triggers() {
        let f = Fixture::new();
        for i in 0..80 {
            f.file(format!("same-note-{i:03}").as_bytes());
        }
        let mut index = NameIndex::memory_deferred_trigrams().unwrap();
        let cancel = Cancellation::default();
        let initial = index.register(1, &f.0, f.identity()).unwrap();
        let opts = WalkOptions {
            entries: 90,
            ..options()
        };
        let (scope, _) = index.rebuild(1, initial, opts, &cancel).unwrap();
        let first = index.search_page(1, scope, "same", None).unwrap();
        let cursor = first.next.as_ref().unwrap();
        let tail = index.search_page(1, scope, "same", Some(cursor)).unwrap();
        assert_eq!(tail.paths.len(), 30);
        let mut checks = 0;
        let err = index.materialize_trigrams_checked(1, || {
            checks += 1;
            if checks == 4 {
                Err(IndexError::Walk(ListError::Cancelled))
            } else {
                Ok(())
            }
        });
        assert!(matches!(err, Err(IndexError::Walk(ListError::Cancelled))));
        assert!(!index.trigrams_ready());
        let count = |index: &NameIndex, sql| {
            index
                .connection
                .query_row(sql, [], |row| row.get::<_, i64>(0))
                .unwrap()
        };
        assert_eq!(
            count(
                &index,
                "SELECT count(*) FROM names WHERE names MATCH 'same'"
            ),
            0
        );
        assert_eq!(
            count(
                &index,
                "SELECT count(*) FROM sqlite_schema WHERE type='trigger' AND tbl_name='entries'"
            ),
            0
        );
        let cancelled = Cancellation::default();
        cancelled.cancel();
        assert!(matches!(
            index.materialize_trigrams(1, scope, &cancelled),
            Err(IndexError::Walk(ListError::Cancelled))
        ));
        index.materialize_trigrams(1, scope, &cancel).unwrap();
        assert!(index.trigrams_ready());
        assert_eq!(
            count(
                &index,
                "SELECT count(*) FROM names WHERE names MATCH 'same'"
            ),
            80
        );
        assert_eq!(
            count(
                &index,
                "SELECT count(*) FROM sqlite_schema WHERE type='trigger' AND tbl_name='entries'"
            ),
            2
        );
        let transitioned = index.search_page(1, scope, "same", Some(cursor)).unwrap();
        assert_eq!(transitioned.scope, Some(scope));
        assert_eq!(transitioned.paths, tail.paths);
        assert_eq!(transitioned.items, tail.items);
        assert!(transitioned.next.is_none());
    }

    #[test]
    fn deferred_directory_delta_before_and_after_materialization_stays_exact() {
        let f = Fixture::new();
        f.file(b"original-name");
        let mut index = NameIndex::memory_deferred_trigrams().unwrap();
        let cancel = Cancellation::default();
        let initial = index.register(1, &f.0, f.identity()).unwrap();
        let (scope, _) = index.rebuild(1, initial, options(), &cancel).unwrap();
        let item = index
            .observed_regular(1, scope, b"original-name")
            .unwrap()
            .unwrap();
        let delta = |key: &str| DirectoryDelta {
            namespace_changed: true,
            metadata_only: false,
            modified: None,
            parent: PathBuf::new(),
            identity: f.identity(),
            entries: vec![(PathBuf::from(key), item)],
        };
        fs::rename(f.0.join("original-name"), f.0.join("before-name")).unwrap();
        let before = index
            .update_directories(1, scope, &[delta("before-name")], options(), &cancel)
            .unwrap();
        assert!(index.search(1, before, "original").unwrap().is_empty());
        assert_eq!(
            index.search(1, before, "before").unwrap(),
            [b"before-name".to_vec()]
        );
        index.materialize_trigrams(1, before, &cancel).unwrap();
        fs::rename(f.0.join("before-name"), f.0.join("after-name")).unwrap();
        let after = index
            .update_directories(1, before, &[delta("after-name")], options(), &cancel)
            .unwrap();
        assert!(index.search(1, after, "before").unwrap().is_empty());
        assert_eq!(
            index.search(1, after, "after").unwrap(),
            [b"after-name".to_vec()]
        );
        assert_eq!(
            index.observed_regular(1, after, b"after-name").unwrap(),
            Some(item)
        );
    }

    #[test]
    fn literal_queries_keep_exact_byte_keys_and_root_scope() {
        let f = Fixture::new();
        let other = Fixture::new();
        f.file(b"ALPHA-%20-\x80");
        f.file(b"ALPHA-%20-\x81");
        f.file("合同三版".as_bytes());
        f.file(b"some\" OR \"literal");
        other.file(b"alpha-foreign");
        let mut index = NameIndex::memory().unwrap();
        let root = index.register(1, &f.0, f.identity()).unwrap();
        let other_root = index.register(2, &other.0, other.identity()).unwrap();
        let cancel = Cancellation::default();
        let (root, _) = index.rebuild(1, root, options(), &cancel).unwrap();
        let (other_root, _) = index.rebuild(2, other_root, options(), &cancel).unwrap();
        assert_eq!(
            index.search(1, root, "alpha").unwrap(),
            [b"ALPHA-%20-\x80".to_vec(), b"ALPHA-%20-\x81".to_vec()]
        );
        assert_eq!(
            index.search(1, root, "合同").unwrap(),
            ["合同三版".as_bytes()]
        );
        assert_eq!(
            index.search(1, root, "合同三").unwrap(),
            ["合同三版".as_bytes()]
        );
        assert_eq!(
            index.search(1, root, "some\" OR \"literal").unwrap(),
            [b"some\" OR \"literal".as_slice()]
        );
        assert_eq!(
            index.search(2, other_root, "alpha").unwrap(),
            [b"alpha-foreign".as_slice()]
        );
        assert!(matches!(
            index.search(2, root, "alpha"),
            Err(IndexError::StaleScope)
        ));
    }

    #[test]
    fn incomplete_cancelled_and_stale_rebuilds_preserve_previous_generation() {
        let f = Fixture::new();
        f.file(b"first");
        let mut index = NameIndex::memory().unwrap();
        let root = index.register(1, &f.0, f.identity()).unwrap();
        let (complete, _) = index
            .rebuild(1, root, options(), &Cancellation::default())
            .unwrap();
        f.file(b"second");
        let short = WalkOptions {
            entries: 1,
            ..options()
        };
        assert!(matches!(
            index.rebuild(1, complete, short, &Cancellation::default()),
            Err(IndexError::Incomplete)
        ));
        let cancelled = Cancellation::default();
        cancelled.cancel();
        assert!(matches!(
            index.rebuild(1, complete, options(), &cancelled),
            Err(IndexError::Walk(ListError::Cancelled))
        ));
        assert!(matches!(
            index.rebuild(1, root, options(), &Cancellation::default()),
            Err(IndexError::StaleScope)
        ));
        assert_eq!(
            index.search(1, complete, "first").unwrap(),
            [b"first".as_slice()]
        );
        assert!(index.search(1, complete, "second").unwrap().is_empty());
    }

    #[test]
    fn cancelled_trigram_batch_rolls_back_schema_and_leaves_other_root_unchanged() {
        let first = Fixture::new();
        let other = Fixture::new();
        first.file(b"original.txt");
        other.file(b"foreign.txt");
        let mut index = NameIndex::memory().unwrap();
        let a = index.register(1, &first.0, first.identity()).unwrap();
        let b = index.register(2, &other.0, other.identity()).unwrap();
        let cancel = Cancellation::default();
        let (a, _) = index.rebuild(1, a, options(), &cancel).unwrap();
        let (b, _) = index.rebuild(2, b, options(), &cancel).unwrap();
        let saved = index
            .observed_regular(1, a, b"original.txt")
            .unwrap()
            .unwrap();

        {
            let tx = index
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            advance_generation(&tx, 1, a).unwrap();
            tx.execute("DELETE FROM entries WHERE root_id=1", [])
                .unwrap();
            tx.execute_batch("DROP TRIGGER entries_insert").unwrap();
            {
                let mut insert = tx.prepare(INSERT_ENTRY).unwrap();
                for n in 0..=REBUILD_FTS_BATCH {
                    let name = format!("bulk-{n}.txt");
                    insert_entry(
                        &mut insert,
                        &mut index.characters,
                        1,
                        Path::new(&name),
                        saved,
                    )
                    .unwrap();
                }
            }
            let mut checks = 0;
            let update = write_rebuild_trigrams(&tx, 1, || {
                checks += 1;
                if checks == 2 {
                    cancel.cancel();
                }
                cancel.check().map_err(IndexError::Walk)
            });
            assert!(matches!(
                update,
                Err(IndexError::Walk(ListError::Cancelled))
            ));
            let count: i64 = tx
                .query_row(
                    "SELECT count(*) FROM names WHERE names MATCH 'bulk'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, REBUILD_FTS_BATCH);
            // Deliberately drop the uncommitted transaction after the first chunk.
        }

        assert_eq!(
            index.search(1, a, "original").unwrap(),
            [b"original.txt".as_slice()]
        );
        assert!(index.search(1, a, "bulk").unwrap().is_empty());
        assert_eq!(
            index.search(2, b, "foreign").unwrap(),
            [b"foreign.txt".as_slice()]
        );
        let trigger: bool = index
            .connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='entries_insert')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(trigger);
        index
            .connection
            .execute_batch("INSERT INTO names(names,rank) VALUES('integrity-check',1)")
            .unwrap();
    }

    #[test]
    fn duplicate_exact_keys_keep_distinct_item_and_parent_witnesses() {
        use std::os::unix::fs::MetadataExt;

        let f = Fixture::new();
        for dir in ["alpha", "beta"] {
            fs::create_dir(f.0.join(dir)).unwrap();
            fs::write(f.0.join(dir).join("note.txt"), dir).unwrap();
        }
        std::os::unix::fs::symlink("alpha/note.txt", f.0.join("link.txt")).unwrap();
        let mut index = NameIndex::memory().unwrap();
        let start = index.register(1, &f.0, f.identity()).unwrap();
        let (scope, _) = index
            .rebuild(1, start, options(), &Cancellation::default())
            .unwrap();
        let get = |key: &[u8]| index.observed_regular(1, scope, key).unwrap();
        let a = get(b"alpha/note.txt").unwrap();
        let b = get(b"beta/note.txt").unwrap();
        let meta = fs::metadata(f.0.join("alpha/note.txt")).unwrap();
        assert_eq!(a.identity.device, meta.dev());
        assert_eq!(a.identity.inode, meta.ino());
        assert_eq!(
            a.parent_identity,
            DirectoryHandle::open(&f.0.join("alpha"))
                .unwrap()
                .identity()
        );
        assert_ne!(a.identity, b.identity);
        assert_ne!(a.parent_identity, b.parent_identity);
        assert!(get(b"link.txt").is_none());
        assert!(get(b"beta").is_none());
        assert!(get(b"missing").is_none());
        let get = |key: &[u8]| index.observed_revealable(1, scope, key).unwrap();
        assert_eq!(get(b"alpha/note.txt"), Some(a));
        let folder = get(b"alpha").unwrap();
        assert_eq!(folder.reveal_kind(), Some(FileKind::Directory));
        assert_eq!(folder.identity, a.parent_identity);
        assert_eq!(folder.parent_identity, f.identity());
        assert!(get(b"link.txt").is_none());
        assert!(matches!(
            index.observed_revealable(1, start, b"alpha"),
            Err(IndexError::StaleScope)
        ));
    }

    #[test]
    fn trigram_pagination_drives_from_fts_before_the_exact_path_lookup() {
        let index = NameIndex::memory().unwrap();
        let sql = format!("EXPLAIN QUERY PLAN {TRIGRAM_PAGE_SQL}");
        let mut stmt = index.connection.prepare(&sql).unwrap();
        let binds = params![1, "\"机房交接\"", &b"project/a"[..], 51];
        let plan = stmt
            .query_map(binds, |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let fts = plan
            .iter()
            .position(|detail| detail.contains("names VIRTUAL TABLE INDEX"));
        let item = plan
            .iter()
            .position(|detail| detail.contains("e USING INTEGER PRIMARY KEY"));
        assert!(
            matches!((fts, item), (Some(fts), Some(item)) if fts < item),
            "{plan:?}"
        );
    }

    #[test]
    fn bounded_pages_reach_the_last_duplicate_and_reject_stale_cursors() {
        let f = Fixture::new();
        for n in 0..51 {
            let dir = f.0.join(format!("proj-{n:03}"));
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("巡检报告.txt"), format!("payload {n}")).unwrap();
        }
        let mut index = NameIndex::memory().unwrap();
        let start = index.register(1, &f.0, f.identity()).unwrap();
        let options = WalkOptions {
            directories: 60,
            entries: 120,
            ..options()
        };
        let cancel = Cancellation::default();
        let (scope, _) = index.rebuild(1, start, options, &cancel).unwrap();
        let mut short_cursor = None;
        for literal in ["报告", "巡检报告"] {
            let first = index.search_page(1, scope, literal, None).unwrap();
            assert_eq!(first.paths.len(), 50);
            assert_eq!(first.paths[49], "proj-049/巡检报告.txt".as_bytes());
            let second = index
                .search_page(1, scope, literal, first.next.as_ref())
                .unwrap();
            assert_eq!(second.paths, ["proj-050/巡检报告.txt".as_bytes()]);
            assert!(second.next.is_none());
            assert!(matches!(
                index.search_page(1, scope, "no match", first.next.as_ref()),
                Err(IndexError::StaleScope)
            ));
            if literal == "报告" {
                short_cursor = first.next;
            }
        }
        fs::remove_file(f.0.join("proj-050/巡检报告.txt")).unwrap();
        let (fresh, _) = index.rebuild(1, scope, options, &cancel).unwrap();
        assert!(matches!(
            index.search_page(1, fresh, "报告", short_cursor.as_ref()),
            Err(IndexError::StaleScope)
        ));
        let exactly = index.search_page(1, fresh, "报告", None).unwrap();
        assert_eq!(exactly.paths.len(), 50);
        assert!(exactly.next.is_none());
    }

    #[test]
    fn short_queries_keep_unicode_results_after_build_and_directory_update() {
        let f = Fixture::new();
        f.file(b"bad-\x80-name");
        f.file("genuine-�-name".as_bytes());
        f.file("İ".as_bytes());
        let mut index = NameIndex::memory().unwrap();
        let initial = index.register(1, &f.0, f.identity()).unwrap();
        let cancel = Cancellation::default();
        let (scope, _) = index.rebuild(1, initial, options(), &cancel).unwrap();
        assert_eq!(
            index.search(1, scope, "�").unwrap(),
            ["genuine-�-name".as_bytes()]
        );
        assert_eq!(
            index.search(1, scope, r"\x80").unwrap(),
            [b"bad-\x80-name".to_vec()]
        );
        assert_eq!(index.search(1, scope, "İ").unwrap(), ["İ".as_bytes()]);
        assert!(index.search(1, scope, "龘").unwrap().is_empty());
        let items = ["İ", "�", r"\x80"]
            .iter()
            .map(|literal| {
                let page = index.search_page(1, scope, literal, None).unwrap();
                (
                    PathBuf::from(OsString::from_vec(page.paths[0].clone())),
                    page.items[0],
                )
            })
            .collect::<Vec<_>>();
        let witness = items[0].1;
        let mut delta = DirectoryDelta {
            identity: f.identity(),
            parent: PathBuf::new(),
            entries: items,
            namespace_changed: true,
            metadata_only: false,
            modified: None,
        };
        delta.entries.push((PathBuf::from("甲龘"), witness));
        let scope = index
            .update_directories(1, scope, &[delta], options(), &cancel)
            .unwrap();
        for order in [SearchOrder::Path, SearchOrder::Relevance] {
            let after = index
                .query_page(1, scope, "龘", None, order, &cancel)
                .unwrap();
            assert_eq!(after.paths, ["甲龘".as_bytes()]);
            assert_eq!(
                index
                    .query_page(1, scope, "甲龘", None, order, &cancel)
                    .unwrap()
                    .paths,
                after.paths
            );
            assert!(
                index
                    .query_page(1, scope, "龘乙", None, order, &cancel)
                    .unwrap()
                    .paths
                    .is_empty()
            );
        }
    }

    #[test]
    fn incomplete_root_and_malformed_parent_refresh_cannot_publish_results() {
        let f = Fixture::new();
        f.file(b"original");
        let mut index = NameIndex::memory().unwrap();
        let initial = index.register(1, &f.0, f.identity()).unwrap();
        let cancel = Cancellation::default();
        assert!(matches!(
            index.search(1, initial, "original"),
            Err(IndexError::Incomplete)
        ));
        assert!(matches!(
            index.observed_regular(1, initial, b"original"),
            Err(IndexError::Incomplete)
        ));
        let (scope, _) = index.rebuild(1, initial, options(), &cancel).unwrap();
        let original = index.search_page(1, scope, "original", None).unwrap();
        let witness = original.items[0];
        let delta = |path: &str| DirectoryDelta {
            parent: PathBuf::new(),
            identity: f.identity(),
            namespace_changed: false,
            metadata_only: false,
            modified: None,
            entries: vec![(PathBuf::from(path), witness)],
        };
        for path in [
            "",
            "/outside",
            "other/file",
            "./injected",
            "dir/../escape",
            ".secret",
            "trailing/",
        ] {
            assert!(matches!(
                index.update_directories(1, scope, &[delta(path)], options(), &cancel),
                Err(IndexError::Incomplete)
            ));
        }
        let changed_policy = WalkOptions {
            show_hidden: true,
            ..options()
        };
        assert!(matches!(
            index.update_directories(1, scope, &[delta(".secret")], changed_policy, &cancel),
            Err(IndexError::Incomplete)
        ));
        assert_eq!(
            index.observed_regular(1, scope, b"original").unwrap(),
            Some(witness)
        );
        let mut namespace = delta("original");
        namespace.namespace_changed = true;
        let fresh = index
            .update_directories(1, scope, &[namespace], options(), &cancel)
            .unwrap();
        assert_ne!(fresh, scope);
        assert_eq!(
            index.observed_regular(1, fresh, b"original").unwrap(),
            Some(witness)
        );
    }

    #[test]
    fn ranked_cursor_preserves_whole_result_order_and_binds_sort_mode() {
        let f = Fixture::new();
        fs::create_dir(f.0.join("z")).unwrap();
        fs::create_dir_all(f.0.join("nested/deep")).unwrap();
        for path in [
            "nested/deep/report",
            "z/report",
            "z/report-tail",
            "00-report",
        ] {
            fs::write(f.0.join(path), "").unwrap();
        }
        for i in 0..110 {
            fs::write(f.0.join(format!("report-{i:03}")), "").unwrap();
        }
        let mut index = NameIndex::memory().unwrap();
        let initial = index.register(1, &f.0, f.identity()).unwrap();
        let cancel = Cancellation::default();
        let opts = WalkOptions {
            entries: 500,
            ..options()
        };
        let (scope, _) = index.rebuild(1, initial, opts, &cancel).unwrap();
        for literal in ["re", "report"] {
            let mut ordered = Vec::new();
            let mut after = None;
            loop {
                let page = index
                    .query_page(
                        1,
                        scope,
                        literal,
                        after.as_ref(),
                        SearchOrder::Relevance,
                        &cancel,
                    )
                    .unwrap();
                assert_eq!(page.scope, Some(scope));
                ordered.extend(page.paths);
                after = page.next;
                if after.is_none() {
                    break;
                }
                assert!(matches!(
                    index.search_page(1, scope, literal, after.as_ref()),
                    Err(IndexError::StaleScope)
                ));
            }
            assert_eq!(ordered.len(), 114);
            let mut golden: Vec<_> = (0..110)
                .map(|i| format!("report-{i:03}").into_bytes())
                .collect();
            if literal == "report" {
                golden.splice(0..0, [b"z/report".to_vec(), b"nested/deep/report".to_vec()]);
                golden.push(b"z/report-tail".to_vec());
            } else {
                golden.extend([
                    b"z/report".to_vec(),
                    b"z/report-tail".to_vec(),
                    b"nested/deep/report".to_vec(),
                ]);
            }
            golden.push(b"00-report".to_vec());
            assert_eq!(ordered, golden);
        }
    }

    #[test]
    fn dense_probe_falls_back_from_original_key_when_matches_are_sparse() {
        let f = Fixture::new();
        for i in 0..600 {
            let suffix = if i % 10 == 0 { "needle" } else { "other" };
            fs::write(f.0.join(format!("item-{i:03}-{suffix}")), "").unwrap();
        }
        let mut index = NameIndex::memory().unwrap();
        let initial = index.register(1, &f.0, f.identity()).unwrap();
        let opts = WalkOptions {
            entries: 700,
            ..options()
        };
        let (scope, _) = index
            .rebuild(1, initial, opts, &Cancellation::default())
            .unwrap();
        for (term, expected) in [("item", 600), ("needle", 60)] {
            let mut all = Vec::new();
            let mut cursor = None;
            loop {
                let page = index.search_page(1, scope, term, cursor.as_ref()).unwrap();
                all.extend(page.paths);
                cursor = page.next;
                if cursor.is_none() {
                    break;
                }
            }
            let mut oracle: Vec<_> = fs::read_dir(&f.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_vec())
                .filter(|raw| std::str::from_utf8(raw).unwrap().contains(term))
                .collect();
            oracle.sort();
            assert_eq!(oracle.len(), expected);
            assert_eq!(all, oracle);
        }
    }

    #[test]
    fn signed_epoch_timestamps_round_trip_to_the_nanosecond() {
        for value in [
            None,
            Some(UNIX_EPOCH),
            Some(UNIX_EPOCH - Duration::from_nanos(1)),
            Some(UNIX_EPOCH - Duration::new(1_000_000_000, 123_456_789)),
            Some(UNIX_EPOCH + Duration::new(4_000_000_000, 987_654_321)),
        ] {
            let (seconds, nanos) = encode_modified(value);
            assert_eq!(decode_modified(seconds, nanos), value);
        }
        assert_eq!(
            encode_modified(Some(UNIX_EPOCH - Duration::from_nanos(1))),
            (Some(-1), Some(999_999_999))
        );
        assert_eq!(decode_modified(Some(0), Some(1_000_000_000)), None);
        assert_eq!(decode_modified(Some(1), None), None);
    }

    #[test]
    fn partial_metadata_delta_checks_witnesses_and_rolls_back_invalid_batches() {
        let f = Fixture::new();
        f.file(b"needle");
        f.file(b"sibling");
        let mut index = NameIndex::memory().unwrap();
        let initial = index.register(1, &f.0, f.identity()).unwrap();
        let cancel = Cancellation::default();
        let (scope, _) = index.rebuild(1, initial, options(), &cancel).unwrap();
        let get = |db: &NameIndex, scope, key: &[u8]| {
            db.observed_regular(1, scope, key).unwrap().unwrap()
        };
        let original = get(&index, scope, b"needle");
        let sibling = get(&index, scope, b"sibling");
        let edited = IndexedItem {
            modified: Some(UNIX_EPOCH - Duration::from_nanos(1)),
            bytes: Some(i64::MAX as u64),
            ..original
        };
        let mut delta = DirectoryDelta {
            namespace_changed: false,
            metadata_only: true,
            modified: None,
            parent: PathBuf::new(),
            identity: f.identity(),
            entries: vec![("needle".into(), edited), ("sibling".into(), original)],
        };
        let apply = |db: &mut NameIndex, scope, delta: &DirectoryDelta| {
            db.update_directories(1, scope, std::slice::from_ref(delta), options(), &cancel)
        };
        assert!(matches!(
            apply(&mut index, scope, &delta),
            Err(IndexError::Incomplete)
        ));
        assert_eq!(get(&index, scope, b"needle"), original);
        delta.entries[1].1 = IndexedItem {
            bytes: Some(u64::MAX),
            ..sibling
        };
        assert!(matches!(
            apply(&mut index, scope, &delta),
            Err(IndexError::Incomplete)
        ));
        assert_eq!(get(&index, scope, b"needle"), original);

        delta.entries.pop();
        let fresh = apply(&mut index, scope, &delta).unwrap();
        assert_ne!(fresh, scope);
        assert_eq!(get(&index, fresh, b"needle"), edited);
        assert_eq!(get(&index, fresh, b"sibling"), sibling);
        assert_eq!(apply(&mut index, fresh, &delta).unwrap(), fresh);
        assert_eq!(
            index.search(1, fresh, "needle").unwrap(),
            [b"needle".to_vec()]
        );
    }

    #[test]
    fn directory_deltas_change_fts_atomically_and_preserve_unmodified_generations() {
        let f = Fixture::new();
        f.file(b"oldwood.txt");
        let mut index = NameIndex::memory().unwrap();
        let initial = index.register(1, &f.0, f.identity()).unwrap();
        let cancel = Cancellation::default();
        let (scope, _) = index.rebuild(1, initial, options(), &cancel).unwrap();
        let saved = index
            .observed_regular(1, scope, b"oldwood.txt")
            .unwrap()
            .unwrap();
        let delta = |key: &str| DirectoryDelta {
            namespace_changed: false,
            metadata_only: false,
            modified: None,
            parent: PathBuf::new(),
            identity: f.identity(),
            entries: vec![(PathBuf::from(key), saved)],
        };
        let stable = index
            .update_directories(1, scope, &[delta("oldwood.txt")], options(), &cancel)
            .unwrap();
        assert_eq!(scope, stable);
        let invalid = DirectoryDelta {
            namespace_changed: false,
            metadata_only: false,
            modified: None,
            parent: PathBuf::from("missing"),
            identity: f.identity(),
            entries: vec![],
        };
        assert!(
            index
                .update_directories(
                    1,
                    scope,
                    &[delta("newmaple.txt"), invalid],
                    options(),
                    &cancel
                )
                .is_err()
        );
        assert_eq!(
            index.search(1, scope, "oldwood").unwrap(),
            [b"oldwood.txt".to_vec()]
        );
        assert!(index.search(1, scope, "newmaple").unwrap().is_empty());
        fs::rename(f.0.join("oldwood.txt"), f.0.join("newmaple.txt")).unwrap();
        let fresh = index
            .update_directories(1, scope, &[delta("newmaple.txt")], options(), &cancel)
            .unwrap();
        assert_ne!(fresh, scope);
        assert!(matches!(
            index.observed_regular(1, scope, b"oldwood.txt"),
            Err(IndexError::StaleScope)
        ));
        assert!(index.search(1, fresh, "oldwood").unwrap().is_empty());
        assert_eq!(
            index.search(1, fresh, "newmaple").unwrap(),
            [b"newmaple.txt".to_vec()]
        );
        index
            .connection
            .execute_batch("INSERT INTO names(names,rank) VALUES('integrity-check',1)")
            .unwrap();
    }

    #[test]
    fn native_display_queries_distinguish_raw_bytes_real_glyphs_and_literal_escapes() {
        let fixture = Fixture::new();
        for name in [
            b"raw-\x80.txt".as_slice(),
            "raw-�.txt".as_bytes(),
            br"raw-\x80.txt",
            br"raw-\\x80.txt",
            b"line\n.txt",
            br"line\n.txt",
            b"quo'te\".txt",
        ] {
            fixture.file(name);
        }
        let mut index = NameIndex::memory().unwrap();
        let initial = index.register(1, &fixture.0, fixture.identity()).unwrap();
        let cancel = Cancellation::default();
        let (scope, _) = index.rebuild(1, initial, options(), &cancel).unwrap();
        let cases = [
            (r"\x80", vec![b"raw-\x80.txt".to_vec()]),
            (r"raw-\\x80.txt", vec![br"raw-\x80.txt".to_vec()]),
            (r"raw-\\\\x80.txt", vec![br"raw-\\x80.txt".to_vec()]),
            ("�", vec!["raw-�.txt".as_bytes().to_vec()]),
            (r"\n.txt", vec![b"line\n.txt".to_vec()]),
            ("\n.txt", vec![b"line\n.txt".to_vec()]),
            (r"\\n.txt", vec![br"line\n.txt".to_vec()]),
            ("quo'te\".txt", vec![b"quo'te\".txt".to_vec()]),
        ];
        for order in [SearchOrder::Path, SearchOrder::Relevance] {
            for (literal, expected) in &cases {
                assert_eq!(
                    index
                        .query_page(1, scope, literal, None, order, &cancel)
                        .unwrap()
                        .paths,
                    *expected,
                    "{order:?} {literal:?}"
                );
            }
        }
    }

    #[test]
    fn escaped_query_pages_skip_a_rejected_prefix_before_limiting_short_and_fts_results() {
        for (literal, raw_byte, visible_escape) in [(r"\x80", 0x80, r"\x80"), (r"\n", b'\n', r"\n")]
        {
            let fixture = Fixture::new();
            for index in 0..300 {
                fixture.file(format!("a-{index:03}-{visible_escape}.txt").as_bytes());
            }
            let mut expected = Vec::new();
            for index in 0..61 {
                let mut raw = format!("z-{index:03}-").into_bytes();
                raw.push(raw_byte);
                raw.extend_from_slice(b".txt");
                fixture.file(&raw);
                expected.push(raw);
            }
            let mut index = NameIndex::memory().unwrap();
            let initial = index.register(1, &fixture.0, fixture.identity()).unwrap();
            let cancel = Cancellation::default();
            let (scope, _) = index
                .rebuild(
                    1,
                    initial,
                    WalkOptions {
                        entries: 500,
                        ..options()
                    },
                    &cancel,
                )
                .unwrap();
            for order in [SearchOrder::Path, SearchOrder::Relevance] {
                let first = index
                    .query_page(1, scope, literal, None, order, &cancel)
                    .unwrap();
                assert_eq!(first.paths, expected[..50], "{order:?} {literal}");
                assert!(first.next.is_some());
                let second = index
                    .query_page(1, scope, literal, first.next.as_ref(), order, &cancel)
                    .unwrap();
                assert_eq!(second.paths, expected[50..], "{order:?} {literal}");
                assert!(second.next.is_none());
            }
        }
    }

    #[test]
    fn incremental_rename_rebuilds_display_and_fts_witnesses_from_the_same_native_key() {
        let fixture = Fixture::new();
        for name in [
            b"raw-\x80.txt".as_slice(),
            br"literal-\x80.txt",
            "genuine-�.txt".as_bytes(),
        ] {
            fixture.file(name);
        }
        let mut index = NameIndex::memory().unwrap();
        let initial = index.register(1, &fixture.0, fixture.identity()).unwrap();
        let cancel = Cancellation::default();
        let (scope, _) = index.rebuild(1, initial, options(), &cancel).unwrap();
        let keys = [
            b"raw-\x80.txt".as_slice(),
            br"literal-\x80.txt",
            "genuine-�.txt".as_bytes(),
        ];
        let mut entries = keys
            .iter()
            .map(|key| {
                (
                    PathBuf::from(OsString::from_vec(key.to_vec())),
                    index.observed_regular(1, scope, key).unwrap().unwrap(),
                )
            })
            .collect::<Vec<_>>();
        let next = b"raw-\x81.txt";
        fs::rename(
            fixture.0.join(&entries[0].0),
            fixture.0.join(OsString::from_vec(next.to_vec())),
        )
        .unwrap();
        entries[0].0 = PathBuf::from(OsString::from_vec(next.to_vec()));
        let fresh = index
            .update_directories(
                1,
                scope,
                &[DirectoryDelta {
                    parent: PathBuf::new(),
                    identity: fixture.identity(),
                    namespace_changed: true,
                    metadata_only: false,
                    modified: None,
                    entries,
                }],
                options(),
                &cancel,
            )
            .unwrap();
        for order in [SearchOrder::Path, SearchOrder::Relevance] {
            assert!(
                index
                    .query_page(1, fresh, r"\x80", None, order, &cancel)
                    .unwrap()
                    .paths
                    .is_empty()
            );
            assert_eq!(
                index
                    .query_page(1, fresh, r"\x81", None, order, &cancel)
                    .unwrap()
                    .paths,
                [next.to_vec()]
            );
            assert_eq!(
                index
                    .query_page(1, fresh, r"\\x80", None, order, &cancel)
                    .unwrap()
                    .paths,
                [br"literal-\x80.txt".to_vec()]
            );
            assert_eq!(
                index
                    .query_page(1, fresh, "�", None, order, &cancel)
                    .unwrap()
                    .paths,
                ["genuine-�.txt".as_bytes()]
            );
        }
        index
            .connection
            .execute_batch("INSERT INTO names(names,rank) VALUES('integrity-check',1)")
            .unwrap();
    }

    #[test]
    fn complete_escaped_basename_queries_accept_the_native_query_byte_budget() {
        let fixture = Fixture::new();
        let raw = vec![0x80; 255];
        fixture.file(&raw);
        let mut index = NameIndex::memory().unwrap();
        let initial = index.register(1, &fixture.0, fixture.identity()).unwrap();
        let cancel = Cancellation::default();
        let (scope, _) = index.rebuild(1, initial, options(), &cancel).unwrap();
        let literal = jwm_file_core::display_native_name(std::ffi::OsStr::from_bytes(&raw));
        assert_eq!(literal.len(), 1020);
        for order in [SearchOrder::Path, SearchOrder::Relevance] {
            assert_eq!(
                index
                    .query_page(1, scope, &literal, None, order, &cancel)
                    .unwrap()
                    .paths
                    .as_slice(),
                std::slice::from_ref(&raw)
            );
        }
        assert!(
            index
                .query_page(
                    1,
                    scope,
                    &"x".repeat(MAX_QUERY_BYTES + 1),
                    None,
                    SearchOrder::Path,
                    &cancel
                )
                .unwrap()
                .paths
                .is_empty()
        );
    }

    #[test]
    fn combined_basename_search_filters_before_paging_and_preserves_metadata() {
        let f = Fixture::new();
        let cancel = Cancellation::default();
        fs::create_dir(f.0.join("2026")).unwrap();
        f.file(b"2026/invoice-only-in-parent");
        fs::write(f.0.join("invoice-2026-empty"), b"").unwrap();
        for n in 0..260 {
            f.file(format!("invoice-2026-draft-{n:03}").as_bytes());
        }
        let expected: Vec<_> = (0..65)
            .map(|n| {
                let name = format!("invoice-ready-2026-{n:03}");
                f.file(name.as_bytes());
                name.into_bytes()
            })
            .collect();
        let mut index = NameIndex::memory_deferred_trigrams().unwrap();
        let initial = index.register(1, &f.0, f.identity()).unwrap();
        let (scope, _) = index
            .rebuild(
                1,
                initial,
                WalkOptions {
                    entries: 400,
                    ..options()
                },
                &cancel,
            )
            .unwrap();
        let base = SearchFilter::matching(SearchKind::Regular, |_, bytes, _| bytes == Some(4));
        let (term, filter) = base.clone().with_name_search("all: 2026 INVOICE -draft");
        assert_eq!(term, "INVOICE");
        for ready in [false, true] {
            if ready {
                index.materialize_trigrams(1, scope, &cancel).unwrap();
            }
            for order in [SearchOrder::Path, SearchOrder::Relevance] {
                let mut page = |cursor, filter| {
                    index.query_page_filtered(1, scope, &term, cursor, order, filter, &cancel)
                };
                let first = page(None, filter.clone()).unwrap();
                assert_eq!(first.paths, expected[..PAGE_SIZE]);
                let cursor = first.next.as_ref().unwrap();
                let (_, edited) = base.clone().with_name_search("all: 2026 INVOICE -ready");
                assert!(matches!(
                    page(Some(cursor), edited),
                    Err(IndexError::StaleScope)
                ));
                let last = page(Some(cursor), filter.clone()).unwrap();
                assert_eq!(last.paths, expected[PAGE_SIZE..]);
                assert!(last.next.is_none());
            }
        }
    }

    #[test]
    fn metadata_filters_precede_limits_and_freeze_the_cursor_snapshot() {
        let f = Fixture::new();
        let cancel = Cancellation::default();
        for n in 0..280 {
            f.file(format!("a-invoice-{n:03}").as_bytes());
        }
        let mut expected = Vec::new();
        for n in 0..65 {
            let name = format!("z-invoice-{n:03}");
            fs::write(f.0.join(&name), b"").unwrap();
            expected.push(name.into_bytes());
        }
        f.file(b"invoice");
        fs::create_dir(f.0.join("invoice-dir")).unwrap();
        std::os::unix::fs::symlink("z-invoice-000", f.0.join("invoice-link")).unwrap();
        let mut index = NameIndex::memory_deferred_trigrams().unwrap();
        let initial = index.register(1, &f.0, f.identity()).unwrap();
        let (scope, _) = index
            .rebuild(
                1,
                initial,
                WalkOptions {
                    entries: 400,
                    ..options()
                },
                &cancel,
            )
            .unwrap();
        let snapshot = || {
            SearchFilter::matching(SearchKind::Regular, |key, bytes, modified| {
                key.extension().is_none() && bytes == Some(0) && modified.is_some()
            })
        };
        let filter = snapshot();
        for ready in [false, true] {
            if ready {
                index.materialize_trigrams(1, scope, &cancel).unwrap();
            }
            for order in [SearchOrder::Path, SearchOrder::Relevance] {
                for literal in ["", "i", "invoice"] {
                    let first = index
                        .query_page_filtered(
                            1,
                            scope,
                            literal,
                            None,
                            order,
                            filter.clone(),
                            &cancel,
                        )
                        .unwrap();
                    assert_eq!(first.paths, expected[..PAGE_SIZE]);
                    assert!(
                        first
                            .items
                            .iter()
                            .all(|i| i.regular && i.bytes == Some(0) && i.modified.is_some())
                    );
                    let cursor = first.next.as_ref().unwrap();
                    for other in [snapshot(), SearchKind::Regular.into()] {
                        assert!(matches!(
                            index.query_page_filtered(
                                1,
                                scope,
                                literal,
                                Some(cursor),
                                order,
                                other,
                                &cancel
                            ),
                            Err(IndexError::StaleScope)
                        ));
                    }
                    let last = index
                        .query_page_filtered(
                            1,
                            scope,
                            literal,
                            Some(cursor),
                            order,
                            filter.clone(),
                            &cancel,
                        )
                        .unwrap();
                    assert_eq!(last.paths, expected[PAGE_SIZE..]);
                    assert!(last.next.is_none());
                }
            }
        }
        assert!(index.search(1, scope, "").unwrap().is_empty());
        // A cancelled read must release its captured predicate immediately.
        let token = Cancellation::default();
        let witness = std::sync::Arc::new(());
        let release = std::sync::Arc::downgrade(&witness);
        let stop = token.clone();
        let filter = SearchFilter::matching(SearchKind::Any, move |_, _, _| {
            let _guard = &witness;
            stop.cancel();
            false
        });
        assert!(matches!(
            index.query_page_filtered(1, scope, "", None, SearchOrder::Path, filter, &token),
            Err(IndexError::Walk(ListError::Cancelled))
        ));
        assert!(release.upgrade().is_none());
        assert_eq!(index.search(1, scope, "invoice").unwrap().len(), PAGE_SIZE);
    }

    #[test]
    fn type_filtered_pages_preserve_ranking_history_and_reject_cross_filter_cursors() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        let mut directories = Vec::new();
        for item in 0..300 {
            let name = format!("a-needle-dir-{item:03}");
            fs::create_dir(fixture.0.join(&name)).unwrap();
            directories.push(name.into_bytes());
        }
        fs::create_dir(fixture.0.join("needle-directory")).unwrap();
        directories.push(b"needle-directory".to_vec());
        fs::create_dir(fixture.0.join("child")).unwrap();
        let mut regular = Vec::new();
        for item in 0..61 {
            let name = format!("z-needle-file-{item:03}");
            fixture.file(name.as_bytes());
            regular.push(name.into_bytes());
        }
        for name in [b"needle".as_slice(), b"needle-file", b"child/needle"] {
            fixture.file(name);
            regular.push(name.to_vec());
        }
        symlink("needle", fixture.0.join("z-needle-link")).unwrap();
        regular.sort();
        directories.sort();
        let mut index = NameIndex::memory().unwrap();
        let initial = index.register(1, &fixture.0, fixture.identity()).unwrap();
        let cancel = Cancellation::default();
        let (scope, _) = index
            .rebuild(
                1,
                initial,
                WalkOptions {
                    entries: 500,
                    directories: 400,
                    ..options()
                },
                &cancel,
            )
            .unwrap();
        for order in [SearchOrder::Path, SearchOrder::Relevance] {
            for literal in ["ne", "needle"] {
                for (kind, expected) in [
                    (SearchKind::Regular, &regular),
                    (SearchKind::Directory, &directories),
                ] {
                    let first = index
                        .query_page_filtered(1, scope, literal, None, order, kind, &cancel)
                        .unwrap();
                    assert_eq!(first.paths.len(), 50);
                    assert!(first.next.is_some());
                    if order == SearchOrder::Relevance {
                        if kind == SearchKind::Directory {
                            assert_eq!(first.paths[0], b"needle-directory");
                        } else if literal == "needle" {
                            assert_eq!(
                                first.paths[..3],
                                [
                                    b"needle".to_vec(),
                                    b"child/needle".to_vec(),
                                    b"needle-file".to_vec()
                                ]
                            );
                        } else {
                            assert_eq!(
                                first.paths[..3],
                                [
                                    b"needle".to_vec(),
                                    b"needle-file".to_vec(),
                                    b"child/needle".to_vec()
                                ]
                            );
                        }
                    }
                    let initial_page = first.paths.clone();
                    let mut paths = first.paths;
                    let mut cursor = first.next;
                    while let Some(after) = cursor {
                        for other in [SearchKind::Any, SearchKind::Regular, SearchKind::Directory] {
                            if other != kind {
                                assert!(matches!(
                                    index.query_page_filtered(
                                        1,
                                        scope,
                                        literal,
                                        Some(&after),
                                        order,
                                        other,
                                        &cancel
                                    ),
                                    Err(IndexError::StaleScope)
                                ));
                            }
                        }
                        let page = index
                            .query_page_filtered(
                                1,
                                scope,
                                literal,
                                Some(&after),
                                order,
                                kind,
                                &cancel,
                            )
                            .unwrap();
                        assert!(page.paths.len() <= PAGE_SIZE);
                        assert!(page.items.iter().all(|item| match kind {
                            SearchKind::Regular => item.regular && !item.directory,
                            SearchKind::Directory => item.directory && !item.regular,
                            SearchKind::Any => unreachable!(),
                        }));
                        paths.extend(page.paths);
                        cursor = page.next;
                    }
                    // Returning to the saved first-page bookmark reproduces
                    // the page after later pages were queried.
                    assert_eq!(
                        index
                            .query_page_filtered(1, scope, literal, None, order, kind, &cancel)
                            .unwrap()
                            .paths,
                        initial_page
                    );
                    if order == SearchOrder::Path {
                        assert_eq!(&paths, expected);
                    } else {
                        paths.sort();
                        assert_eq!(&paths, expected);
                    }
                }
            }
            let any = index
                .query_page(1, scope, "needle-link", None, order, &cancel)
                .unwrap();
            assert_eq!(any.paths, [b"z-needle-link".to_vec()]);
            assert!(!any.items[0].regular && !any.items[0].directory);
            for kind in [SearchKind::Regular, SearchKind::Directory] {
                assert!(
                    index
                        .query_page_filtered(1, scope, "needle-link", None, order, kind, &cancel)
                        .unwrap()
                        .paths
                        .is_empty()
                );
            }
        }
        let legacy = index.search_page(1, scope, "needle", None).unwrap();
        assert_eq!(
            index
                .query_page_filtered(
                    1,
                    scope,
                    "needle",
                    legacy.next.as_ref(),
                    SearchOrder::Path,
                    SearchKind::Any,
                    &cancel
                )
                .unwrap()
                .paths,
            index
                .search_page(1, scope, "needle", legacy.next.as_ref())
                .unwrap()
                .paths
        );
        assert!(matches!(
            index.query_page_filtered(
                1,
                scope,
                "needle",
                legacy.next.as_ref(),
                SearchOrder::Path,
                SearchKind::Regular,
                &cancel
            ),
            Err(IndexError::StaleScope)
        ));
    }

    #[test]
    fn escaped_type_filters_page_past_false_escape_and_wrong_kind_prefixes() {
        for (literal, byte) in [(r"\x80", 0x80), (r"\n", b'\n')] {
            let fixture = Fixture::new();
            for item in 0..300 {
                fixture.file(format!("0-literal-{item:03}-{literal}").as_bytes());
            }
            let mut regular = Vec::new();
            for item in 0..70 {
                let mut name = format!("a-{item:03}-").into_bytes();
                name.push(byte);
                fixture.file(&name);
                regular.push(name);
            }
            let mut directories = Vec::new();
            for item in 0..61 {
                let mut name = format!("z-{item:03}-").into_bytes();
                name.push(byte);
                fs::create_dir(fixture.0.join(OsString::from_vec(name.clone()))).unwrap();
                directories.push(name);
            }
            let mut index = NameIndex::memory().unwrap();
            let initial = index.register(1, &fixture.0, fixture.identity()).unwrap();
            let cancel = Cancellation::default();
            let (scope, _) = index
                .rebuild(
                    1,
                    initial,
                    WalkOptions {
                        entries: 500,
                        directories: 70,
                        ..options()
                    },
                    &cancel,
                )
                .unwrap();
            for order in [SearchOrder::Path, SearchOrder::Relevance] {
                for (kind, expected) in [
                    (SearchKind::Regular, &regular),
                    (SearchKind::Directory, &directories),
                ] {
                    let first = index
                        .query_page_filtered(1, scope, literal, None, order, kind, &cancel)
                        .unwrap();
                    assert_eq!(first.paths, expected[..50], "{literal} {order:?} {kind:?}");
                    assert!(first.next.is_some());
                    let second = index
                        .query_page_filtered(
                            1,
                            scope,
                            literal,
                            first.next.as_ref(),
                            order,
                            kind,
                            &cancel,
                        )
                        .unwrap();
                    assert_eq!(second.paths, expected[50..], "{literal} {order:?} {kind:?}");
                    assert!(second.next.is_none());
                }
            }
        }
    }

    #[test]
    fn revoked_numeric_id_cannot_replay_when_rebound_to_a_different_root() {
        let f = Fixture::new();
        let other = Fixture::new();
        f.file(b"first");
        other.file(b"second");
        let mut index = NameIndex::memory().unwrap();
        let stale = index.register(1, &f.0, f.identity()).unwrap();
        index.revoke(1, stale).unwrap();
        let fresh = index.register(1, &other.0, other.identity()).unwrap();
        assert_ne!(stale, fresh);
        assert!(matches!(
            index.rebuild(1, stale, options(), &Cancellation::default()),
            Err(IndexError::StaleScope)
        ));
        let (fresh, _) = index
            .rebuild(1, fresh, options(), &Cancellation::default())
            .unwrap();
        assert_eq!(
            index.search(1, fresh, "second").unwrap(),
            [b"second".as_slice()]
        );
        assert!(index.search(1, fresh, "first").unwrap().is_empty());
    }
}
