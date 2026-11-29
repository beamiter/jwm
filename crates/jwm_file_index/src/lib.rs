#![cfg(target_os = "linux")]

mod delta;
mod query;

pub use delta::DirectoryDelta;
use delta::{INSERT_ENTRY, advance_generation, insert_entry};
pub use query::SearchOrder;

use jwm_file_core::{
    Cancellation, FileIdentity, FileKind, IndexEntry, IndexWatchSet, ListError, WalkOptions,
    WalkSummary, visit_local_index, visit_watched_local_index,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};

const SCHEMA: &str = include_str!("schema.sql");
const PAGE_SIZE: usize = 50;
const MAX_QUERY_BYTES: usize = 512;
const MAX_QUERY_CHARS: usize = 128;
const MAX_INDEXED_PATH_BYTES: usize = 32 * 1024 * 1024;
const MAX_REGISTERED_ROOTS: i64 = 8;

// Drive selective filename searches from FTS, not one FTS probe per candidate
// path. The raw-key bound otherwise favors the entries covering index first.
const TRIGRAM_PAGE_SQL: &str =
    "SELECT e.raw_key,e.item_identity,e.parent_identity,e.regular,e.directory FROM names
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
}

#[derive(Clone, Debug)]
pub struct SearchCursor {
    root_id: i64,
    scope: IndexScope,
    literal: String,
    after: Vec<u8>,
    order: SearchOrder,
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
}

impl NameIndex {
    /// A process-local index; this entry point never creates a database file.
    pub fn memory() -> Result<Self, IndexError> {
        let connection = Connection::open_in_memory()?;
        connection.execute_batch(SCHEMA)?;
        Ok(Self {
            connection,
            characters: query::CharacterSet::default(),
        })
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
        if roots >= MAX_REGISTERED_ROOTS {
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
            let item = IndexedItem {
                identity: entry.identity,
                parent_identity: entry.parent_identity,
                regular: entry.kind == FileKind::Regular,
                directory: entry.kind == FileKind::Directory,
            };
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
        self.ordered_page(id, scope, literal, cursor, SearchOrder::Path)
    }

    /// Lookup by the exact native relative key, in the current complete generation.
    /// Callers must revalidate live ancestry and the item before showing a reveal.
    pub fn observed_regular(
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
                "SELECT item_identity,parent_identity FROM entries
                 WHERE root_id=?1 AND raw_key=?2 AND regular=1",
                params![id, raw_key],
                |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?)),
            )
            .optional()?;
        saved
            .map(|(item, parent)| {
                Ok(IndexedItem {
                    identity: decode_identity(&item).ok_or(IndexError::Incomplete)?,
                    parent_identity: decode_identity(&parent).ok_or(IndexError::Incomplete)?,
                    regular: true,
                    directory: false,
                })
            })
            .transpose()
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
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_file_core::DirectoryHandle;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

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
        assert!(matches!(
            index.observed_regular(1, start, b"alpha/note.txt"),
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
        f.file("İ".as_bytes());
        let mut index = NameIndex::memory().unwrap();
        let initial = index.register(1, &f.0, f.identity()).unwrap();
        let cancel = Cancellation::default();
        let (scope, _) = index.rebuild(1, initial, options(), &cancel).unwrap();
        assert_eq!(
            index.search(1, scope, "�").unwrap(),
            [b"bad-\x80-name".to_vec()]
        );
        assert_eq!(index.search(1, scope, "İ").unwrap(), ["İ".as_bytes()]);
        assert!(index.search(1, scope, "龘").unwrap().is_empty());
        let items = ["İ", "�"]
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
