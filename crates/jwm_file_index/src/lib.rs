#![cfg(target_os = "linux")]

use jwm_file_core::{
    Cancellation, FileIdentity, FileKind, ListError, WalkOptions, WalkSummary, visit_local_index,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};

const SCHEMA: &str = include_str!("schema.sql");
const PAGE_SIZE: usize = 50;
const MAX_QUERY_BYTES: usize = 512;
const MAX_QUERY_CHARS: usize = 128;
const MAX_STAGED_PATH_BYTES: usize = 32 * 1024 * 1024;
const MAX_REGISTERED_ROOTS: i64 = 8;

// Drive selective filename searches from FTS, not one FTS probe per candidate
// path. The raw-key bound otherwise favors the entries covering index first.
const TRIGRAM_PAGE_SQL: &str = "SELECT e.raw_key FROM names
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
}

#[derive(Clone, Debug)]
pub struct SearchCursor {
    root_id: i64,
    scope: IndexScope,
    literal: String,
    after: Vec<u8>,
}

#[derive(Debug, Default)]
pub struct SearchPage {
    pub paths: Vec<Vec<u8>>,
    pub next: Option<SearchCursor>,
}

pub struct NameIndex {
    connection: Connection,
}

impl NameIndex {
    /// A process-local index; this entry point never creates a database file.
    pub fn memory() -> Result<Self, IndexError> {
        let connection = Connection::open_in_memory()?;
        connection.execute_batch(SCHEMA)?;
        Ok(Self { connection })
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
        let (root, identity) = self.root_for(id, scope)?;
        let mut names = Vec::new();
        let mut byte_count = 0usize;
        let summary = visit_local_index(&root, identity, options, cancel, |entry| {
            byte_count = byte_count.saturating_add(entry.relative.as_os_str().as_bytes().len());
            if byte_count <= MAX_STAGED_PATH_BYTES {
                names.push((
                    entry.relative.to_path_buf(),
                    IndexedItem {
                        identity: entry.identity,
                        parent_identity: entry.parent_identity,
                        regular: entry.kind == FileKind::Regular,
                    },
                ));
            }
        })
        .map_err(IndexError::Walk)?;
        if summary.incomplete {
            return Err(IndexError::Incomplete);
        }
        if byte_count > MAX_STAGED_PATH_BYTES {
            return Err(IndexError::ByteBudget);
        }
        let scope = self.replace_complete(id, scope, &names, cancel)?;
        Ok((scope, summary))
    }

    fn replace_complete(
        &mut self,
        id: i64,
        scope: IndexScope,
        names: &[(PathBuf, IndexedItem)],
        cancel: &Cancellation,
    ) -> Result<IndexScope, IndexError> {
        cancel.check().map_err(IndexError::Walk)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let next = scope
            .generation
            .checked_add(1)
            .ok_or(IndexError::StaleScope)?;
        let n = transaction.execute(
            "UPDATE roots SET generation=?4 WHERE id=?1 AND enabled AND incarnation=?2 AND generation=?3",
            params![id, scope.incarnation.as_slice(), scope.generation, next],
        )?;
        if n != 1 {
            return Err(IndexError::StaleScope);
        }
        transaction.execute("DELETE FROM entries WHERE root_id=?1", [id])?;
        {
            let mut insert = transaction.prepare(
                "INSERT INTO entries(root_id,raw_key,folded,item_identity,parent_identity,regular)
                 VALUES (?1,?2,?3,?4,?5,?6)",
            )?;
            for (path, item) in names {
                cancel.check().map_err(IndexError::Walk)?;
                let label = path
                    .file_name()
                    .ok_or(IndexError::Incomplete)?
                    .to_string_lossy();
                insert.execute(params![
                    id,
                    path.as_os_str().as_bytes(),
                    label.to_lowercase(),
                    encode_identity(item.identity).as_slice(),
                    encode_identity(item.parent_identity).as_slice(),
                    item.regular,
                ])?;
            }
        }
        cancel.check().map_err(IndexError::Walk)?;
        transaction.commit()?;
        Ok(IndexScope {
            generation: next,
            ..scope
        })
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
        self.root_for(id, scope)?;
        if cursor.is_some_and(|cursor| {
            cursor.root_id != id || cursor.scope != scope || cursor.literal != literal
        }) {
            return Err(IndexError::StaleScope);
        }
        if literal.is_empty() || literal.len() > MAX_QUERY_BYTES || literal.contains('\0') {
            return Ok(SearchPage::default());
        }
        let folded = literal.to_lowercase();
        let size = folded.chars().count();
        if size > MAX_QUERY_CHARS {
            return Ok(SearchPage::default());
        }
        let (sql, parameter) = if size < 3 {
            (
                "SELECT e.raw_key FROM entries e JOIN roots r ON r.id=e.root_id
                 WHERE r.id=?1 AND r.enabled AND instr(e.folded,?2)>0 AND e.raw_key>?3
                 ORDER BY e.raw_key LIMIT ?4",
                folded,
            )
        } else {
            let phrase = format!("\"{}\"", folded.replace('"', "\"\""));
            (TRIGRAM_PAGE_SQL, phrase)
        };
        let after = cursor.map_or(&[][..], |cursor| cursor.after.as_slice());
        let mut stmt = self.connection.prepare(sql)?;
        let mut paths = stmt
            .query_map(
                params![id, parameter, after, (PAGE_SIZE + 1) as i64],
                |row| row.get::<_, Vec<u8>>(0),
            )?
            .collect::<Result<Vec<_>, _>>()?;
        let next = if paths.len() > PAGE_SIZE {
            paths.truncate(PAGE_SIZE);
            paths.last().cloned().map(|after| SearchCursor {
                root_id: id,
                scope,
                literal: literal.to_owned(),
                after,
            })
        } else {
            None
        };
        Ok(SearchPage { paths, next })
    }

    /// Lookup by the exact native relative key, in the current complete generation.
    /// Callers must revalidate live ancestry and the item before showing a reveal.
    pub fn observed_regular(
        &self,
        id: i64,
        scope: IndexScope,
        raw_key: &[u8],
    ) -> Result<Option<IndexedItem>, IndexError> {
        self.root_for(id, scope)?;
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
                })
            })
            .transpose()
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
