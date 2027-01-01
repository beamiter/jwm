#[cfg(feature = "audio")]
pub mod audio;
#[cfg(feature = "audio")]
pub mod effects;
// Persistent, explicitly scoped local Music catalog. Index rows are observations,
// never authority to modify or play a file without checking its current path.
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use std::{cell::RefCell, collections::VecDeque};

pub mod gapless;
pub mod lyrics;
mod probe_budget;
mod probe_pipeline;
use probe_pipeline::Pipeline;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const MAX_ROOTS: i64 = 8;
const DEFAULT_ENTRIES: usize = 100_000;
// Entries include subdirectories and sidecars. Retain the original default.
const MAX_ENTRIES: usize = 1_250_000;

fn entry_budget(value: Option<&str>) -> Result<usize> {
    match value {
        None => Ok(DEFAULT_ENTRIES),
        Some(value) => value
            .parse::<usize>()
            .ok()
            .filter(|n| (1..=MAX_ENTRIES).contains(n))
            .ok_or_else(|| "JWM_MUSIC_SCAN_ENTRIES must be in 1..=1250000".into()),
    }
}
const MAX_DEPTH: usize = 64;
const MAX_QUERY: usize = 4096;
const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS roots(id INTEGER PRIMARY KEY,path TEXT NOT NULL UNIQUE);
CREATE TABLE IF NOT EXISTS tracks(id INTEGER PRIMARY KEY,root_id INTEGER NOT NULL REFERENCES roots(id) ON DELETE CASCADE,
path TEXT NOT NULL UNIQUE,identity TEXT NOT NULL,title TEXT NOT NULL,artist TEXT NOT NULL,album TEXT NOT NULL,duration REAL);
CREATE VIRTUAL TABLE IF NOT EXISTS search USING fts5(title,artist,album,path,content='tracks',content_rowid='id');
CREATE TRIGGER IF NOT EXISTS tracks_ai AFTER INSERT ON tracks BEGIN
INSERT INTO search(rowid,title,artist,album,path) VALUES(new.id,new.title,new.artist,new.album,new.path); END;
CREATE TRIGGER IF NOT EXISTS tracks_ad AFTER DELETE ON tracks BEGIN
INSERT INTO search(search,rowid,title,artist,album,path) VALUES('delete',old.id,old.title,old.artist,old.album,old.path); END;
CREATE TRIGGER IF NOT EXISTS tracks_au AFTER UPDATE ON tracks
WHEN old.id IS NOT new.id OR old.title IS NOT new.title OR old.artist IS NOT new.artist
OR old.album IS NOT new.album OR old.path IS NOT new.path BEGIN
INSERT INTO search(search,rowid,title,artist,album,path) VALUES('delete',old.id,old.title,old.artist,old.album,old.path);
INSERT INTO search(rowid,title,artist,album,path) VALUES(new.id,new.title,new.artist,new.album,new.path); END;
CREATE TABLE IF NOT EXISTS queue_items(id INTEGER PRIMARY KEY AUTOINCREMENT,track_id INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,identity TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS queue_state(singleton INTEGER PRIMARY KEY CHECK(singleton=1),cursor INTEGER REFERENCES queue_items(id) ON DELETE SET NULL);
INSERT OR IGNORE INTO queue_state(singleton,cursor) VALUES(1,NULL);
PRAGMA user_version=2;
"#;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Track {
    pub path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_seconds: Option<f64>,
}
#[derive(Debug, Serialize)]
pub struct QueueEntry {
    pub id: i64,
    pub path: String,
    pub title: String,
    pub artist: String,
    pub current: bool,
    pub unchanged: bool,
}
#[derive(Clone, Debug, Serialize)]
pub struct QueuePlayback {
    pub queue_id: i64,
    pub session_epoch: i64,
    pub position_us: i64,
    pub state: String,
}
pub struct QueuedSource {
    pub id: i64,
    pub session_epoch: i64,
    pub path: PathBuf,
    pub file: std::fs::File,
}
#[derive(Default, Debug, Serialize)]
pub struct ScanSummary {
    pub visited: usize,
    pub unchanged: usize,
    pub indexed: usize,
    pub rejected: usize,
    pub removed: usize,
    pub diagnostics: Vec<String>,
}
/// Comparable only between observations on the same live Library connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchRevision(i64, u64);

pub struct SearchRows {
    pub tracks: Vec<Track>,
    pub revision: Option<SearchRevision>,
}
const SEARCH_CACHE_SLOTS: usize = 4;
const SEARCH_CACHE_ENTRY_BYTES: usize = 128 * 1024;
const SEARCH_PROGRESS_OPS: std::ffi::c_int = 10_000;

#[derive(Default)]
struct SearchCache {
    revision: Option<SearchRevision>,
    rows: VecDeque<(String, i64, Vec<Track>)>,
}

impl SearchCache {
    fn at(&mut self, revision: SearchRevision) {
        if self.revision != Some(revision) {
            self.rows.clear();
            self.revision = Some(revision);
        }
    }

    fn remember(&mut self, terms: String, limit: i64, rows: &[Track]) {
        let bytes = rows.iter().fold(
            std::mem::size_of_val(rows).saturating_add(terms.capacity()),
            |n, row| {
                n.saturating_add(row.path.capacity())
                    .saturating_add(row.title.capacity())
                    .saturating_add(row.artist.capacity())
                    .saturating_add(row.album.capacity())
            },
        );
        if bytes > SEARCH_CACHE_ENTRY_BYTES {
            return;
        }
        if self.rows.len() == SEARCH_CACHE_SLOTS {
            self.rows.pop_back();
        }
        self.rows.push_front((terms, limit, rows.to_vec()));
    }
}

/// UI-owned cancellation tokens for accepted or pending scan jobs.
/// The worker owns each strong reference; starting a new scan cannot
/// clear an older scan's cancellation, even when the bounded FIFO is full.
#[derive(Default)]
pub struct ScanCancellationSet {
    scans: Vec<std::sync::Weak<AtomicBool>>,
}

impl ScanCancellationSet {
    pub fn new_scan(&mut self) -> Arc<AtomicBool> {
        self.scans.retain(|flag| flag.strong_count() != 0);
        let flag = Arc::new(AtomicBool::new(false));
        self.scans.push(Arc::downgrade(&flag));
        flag
    }

    pub fn cancel_all(&mut self) {
        self.scans.retain(|flag| {
            if let Some(flag) = flag.upgrade() {
                flag.store(true, Ordering::Relaxed);
                true
            } else {
                false
            }
        });
    }
}

#[cfg(test)]
#[test]
fn scan_cancellation_flags_are_independent_and_expired_requests_are_pruned() {
    let mut scans = ScanCancellationSet::default();
    let active = scans.new_scan();
    let pending = scans.new_scan();
    scans.cancel_all();
    for _ in 0..1000 {
        // A rejected request drops its only strong reference.
        let rejected = scans.new_scan();
        assert!(!rejected.load(Ordering::Relaxed));
        assert_eq!(scans.scans.len(), 3);
        assert!(active.load(Ordering::Relaxed));
        assert!(pending.load(Ordering::Relaxed));
    }
    let next = scans.new_scan();
    assert!(!next.load(Ordering::Relaxed));
    drop(active);
    drop(pending);
    scans.cancel_all();
    assert!(next.load(Ordering::Relaxed));
    assert_eq!(scans.scans.len(), 1);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PriorStamp {
    revision: SearchRevision,
    main_schema: i64,
    temp_schema: i64,
}

#[derive(Clone, Copy)]
struct PriorSnapshot {
    root_id: i64,
    count: usize,
    stamp: PriorStamp,
}

pub struct Library {
    connection: Connection,
    search_cache: RefCell<SearchCache>,
    // The exact existing private scan_prior table already survives a scan.
    // This is only a one-root proof that it may be reused, not another cache.
    prior_snapshot: Option<PriorSnapshot>,
}
impl Library {
    pub fn open(path: &Path) -> Result<Self> {
        // The catalog and playback workers can initialize a new WAL database
        // together. SQLite may reject that lock upgrade before busy_timeout.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match Self::open_once(path) {
                Err(error)
                    if error
                        .downcast_ref::<rusqlite::Error>()
                        .and_then(rusqlite::Error::sqlite_error_code)
                        .is_some_and(|code| {
                            matches!(
                                code,
                                rusqlite::ErrorCode::DatabaseBusy
                                    | rusqlite::ErrorCode::DatabaseLocked
                            )
                        })
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                result => return result,
            }
        }
    }
    fn open_once(path: &Path) -> Result<Self> {
        let mut connection = Connection::open(path)?;
        connection.busy_timeout(Duration::from_millis(250))?;
        let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > 4 {
            return Err("Music library was created by a newer version".into());
        }
        connection.execute_batch("PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL;")?;
        let extension = playback_extension_version(&connection)?;
        if extension > 1 {
            return Err("Playback state was created by a newer version".into());
        }
        if version != 2 || extension != 1 {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let version: i64 =
                transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
            let extension = playback_extension_version(&transaction)?;
            if version > 4 || extension > 1 {
                return Err("Music library was created by a newer version".into());
            }
            if version < 2 {
                // Only build this index while the tracks table is new and empty.
                // Creating it on a populated legacy catalog at open would hold
                // the writer lock while playback and queue workers need it.
                let fresh_tracks = version == 0 && !table_exists(&transaction, "tracks")?;
                transaction.execute_batch(SCHEMA)?;
                if fresh_tracks {
                    transaction.execute_batch(
                        "CREATE INDEX IF NOT EXISTS tracks_by_root ON tracks(root_id);
                         CREATE INDEX IF NOT EXISTS queue_items_by_track ON queue_items(track_id);",
                    )?;
                }
            }
            if version >= 3 && !table_exists(&transaction, "queue_playback")? {
                return Err("Unrecognized development playback schema".into());
            }
            if version == 4 && !table_exists(&transaction, "queue_session")? {
                return Err("Development playback session data is missing".into());
            }
            transaction.execute_batch("CREATE TABLE IF NOT EXISTS queue_playback(singleton INTEGER PRIMARY KEY CHECK(singleton=1),queue_id INTEGER NOT NULL REFERENCES queue_items(id) ON DELETE CASCADE,position_us INTEGER NOT NULL CHECK(position_us>=0),state TEXT NOT NULL CHECK(state IN ('Playing','Paused','Stopped')));
                CREATE TABLE IF NOT EXISTS queue_session(singleton INTEGER PRIMARY KEY CHECK(singleton=1),epoch INTEGER NOT NULL CHECK(epoch>=0 AND typeof(epoch)='integer'));
                INSERT OR IGNORE INTO queue_session VALUES(1,0);")?;
            let has_epoch = {
                let mut columns = transaction.prepare("PRAGMA table_info(queue_playback)")?;
                let columns = columns
                    .query_map([], |row| row.get::<_, String>(1))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                columns.iter().any(|column| column == "session_epoch")
            };
            if !has_epoch {
                transaction.execute_batch("ALTER TABLE queue_playback ADD COLUMN session_epoch INTEGER NOT NULL DEFAULT 0;")?;
            }
            transaction.execute_batch("CREATE TABLE IF NOT EXISTS jwm_music_extensions(name TEXT PRIMARY KEY,version INTEGER NOT NULL);
                INSERT INTO jwm_music_extensions(name,version) VALUES('playback',1) ON CONFLICT(name) DO UPDATE SET version=excluded.version;
                CREATE TRIGGER IF NOT EXISTS jwm_music_playback_cursor AFTER UPDATE OF cursor ON queue_state BEGIN
                    SELECT CASE WHEN (SELECT epoch FROM queue_session WHERE singleton=1)>=9223372036854775807 THEN RAISE(ABORT,'Queue session limit reached') END;
                    UPDATE queue_session SET epoch=epoch+1 WHERE singleton=1;
                    DELETE FROM queue_playback;
                END;
                PRAGMA user_version=2;")?;
            transaction.commit()?;
        }
        connection.busy_timeout(Duration::from_secs(5))?;
        Ok(Self {
            connection,
            search_cache: RefCell::default(),
            prior_snapshot: None,
        })
    }
    pub fn open_default() -> Result<Self> {
        let root = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state"))
            })
            .ok_or("HOME or an absolute XDG_STATE_HOME is required")?;
        let directory = root.join("jwm/music");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)?;
        let metadata = std::fs::symlink_metadata(&directory)?;
        if !metadata.is_dir()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
        {
            return Err(
                "Music state directory must be private and owned by the current user".into(),
            );
        }
        Self::open(&directory.join("library.sqlite3"))
    }
    pub fn roots(&self) -> Result<Vec<PathBuf>> {
        let mut statement = self
            .connection
            .prepare("SELECT path FROM roots ORDER BY path")?;
        let paths = statement.query_map([], |row| row.get::<_, String>(0).map(PathBuf::from))?;
        Ok(paths.collect::<std::result::Result<Vec<_>, _>>()?)
    }
    /// Explicit opt-in only. No home-directory or mount scanning is implicit.
    pub fn add_root(&mut self, root: &Path) -> Result<()> {
        let root = std::fs::canonicalize(root)?;
        if !root.is_dir() {
            return Err("Music root must be a directory".into());
        }
        let root_text = root.to_str().ok_or("Music roots require UTF-8 paths")?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut statement = transaction.prepare("SELECT path FROM roots")?;
        let existing = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(statement);
        if existing.iter().any(|path| Path::new(path) == root) {
            return Ok(());
        }
        if existing.len() as i64 >= MAX_ROOTS {
            return Err("Music root limit is eight".into());
        }
        if existing
            .iter()
            .any(|path| root.starts_with(path) || Path::new(path).starts_with(&root))
        {
            return Err("Music roots must not overlap".into());
        }
        transaction.execute("INSERT INTO roots(path) VALUES(?1)", [root_text])?;
        transaction.commit()?;
        Ok(())
    }
    pub fn remove_root(&mut self, root: &Path) -> Result<bool> {
        self.remove_root_inner(root, true)
    }

    fn remove_root_inner(&mut self, root: &Path, allow_rebuild: bool) -> Result<bool> {
        // Keep removal possible after the original directory has disappeared.
        let root = absolute_path(root)?;
        let path = root.to_str().ok_or("Root must be UTF-8")?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(id) = transaction
            .query_row("SELECT id FROM roots WHERE path=?1", [path], |row| {
                row.get::<_, i64>(0)
            })
            .optional()?
        else {
            return Ok(false);
        };
        ensure_queue_track_index(&transaction)?;
        // A near-empty remainder is cheaper to index from scratch. The
        // trigger, catalog, queue cascade and new FTS segments commit as one.
        // Never disable foreign keys or expose an intermediate generation.
        let rebuild = allow_rebuild && rebuild_after_removal(&transaction, id)?;
        if rebuild {
            transaction.execute_batch("DROP TRIGGER main.tracks_ad")?;
        }
        let removed = transaction.execute("DELETE FROM roots WHERE path=?1", [path])? > 0;
        if rebuild {
            if !removed {
                return Err("Music root was not removed".into());
            }
            transaction.execute_batch("INSERT INTO search(search) VALUES('rebuild')")?;
            transaction.execute_batch(DELETE_TRIGGER)?;
        }
        transaction.commit()?;
        Ok(removed)
    }
    /// Open only the exact regular file version currently present in the catalog.
    pub fn open_track(&self, path: &Path) -> Result<std::fs::File> {
        let expected: String = self.connection.query_row(
            "SELECT identity FROM tracks WHERE path=?1",
            [path.to_str().ok_or("Track path must be UTF-8")?],
            |row| row.get(0),
        )?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || identity(&metadata) != expected {
            return Err("Track changed since indexing; scan the library again".into());
        }
        Ok(file)
    }
    pub fn queue(&self) -> Result<Vec<QueueEntry>> {
        let mut statement = self.connection.prepare("SELECT q.id,t.path,t.title,t.artist,coalesce(q.id=s.cursor,0),q.identity=t.identity FROM queue_items q JOIN tracks t ON t.id=q.track_id CROSS JOIN queue_state s ORDER BY q.id LIMIT 512")?;
        Ok(statement
            .query_map([], |row| {
                Ok(QueueEntry {
                    id: row.get(0)?,
                    path: row.get(1)?,
                    title: row.get(2)?,
                    artist: row.get(3)?,
                    current: row.get(4)?,
                    unchanged: row.get(5)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?)
    }
    pub fn enqueue(&mut self, path: &Path) -> Result<i64> {
        let file = self.open_track(path)?;
        let observed = identity(&file.metadata()?);
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let count: i64 =
            transaction.query_row("SELECT count(*) FROM queue_items", [], |row| row.get(0))?;
        if count >= 512 {
            return Err("Music queue is limited to 512 entries".into());
        }
        let (track, expected): (i64, String) = transaction.query_row(
            "SELECT id,identity FROM tracks WHERE path=?1",
            [path.to_str().ok_or("Track path must be UTF-8")?],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if observed != expected {
            return Err("Track changed before it could be queued; scan again".into());
        }
        transaction.execute(
            "INSERT INTO queue_items(track_id,identity) VALUES(?1,?2)",
            params![track, expected],
        )?;
        let id = transaction.last_insert_rowid();
        transaction.commit()?;
        Ok(id)
    }
    pub fn remove_queued(&mut self, id: i64) -> Result<()> {
        self.connection
            .execute("DELETE FROM queue_items WHERE id=?1", [id])?;
        Ok(())
    }
    pub fn clear_queue(&mut self) -> Result<()> {
        self.connection.execute("DELETE FROM queue_items", [])?;
        Ok(())
    }
    /// Returns an opened, version-checked queue source and records its cursor.
    /// None selects the persisted cursor, falling back to the first queued item.
    pub fn open_queued(&mut self, selected: Option<i64>) -> Result<(i64, PathBuf, std::fs::File)> {
        let source = self.open_queued_session(selected)?;
        Ok((source.id, source.path, source.file))
    }
    pub fn open_queued_session(&mut self, selected: Option<i64>) -> Result<QueuedSource> {
        let selected = match selected {
            Some(id) => id,
            None => self
                .connection
                .query_row(
                    "SELECT coalesce(cursor,(SELECT min(id) FROM queue_items)) FROM queue_state",
                    [],
                    |row| row.get::<_, Option<i64>>(0),
                )?
                .ok_or("Music queue is empty")?,
        };
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (path, file) = queued_source(&transaction, selected)?;
        transaction.execute(
            "UPDATE queue_state SET cursor=?1 WHERE singleton=1",
            [selected],
        )?;
        let epoch = transaction.query_row(
            "SELECT epoch FROM queue_session WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        transaction.commit()?;
        Ok(QueuedSource {
            id: selected,
            session_epoch: epoch,
            path,
            file,
        })
    }
    /// A periodic sample may be superseded on the next tick. Never park
    /// transport and handover requests behind a busy catalog writer for it.
    /// Final saves still use save_queue_playback with the full wait budget.
    pub fn try_save_queue_playback(&mut self, playback: &QueuePlayback) -> Result<bool> {
        let budget = busy_budget(&self.connection)?;
        self.connection.busy_timeout(Duration::ZERO)?;
        let result = self.save_queue_playback(playback);
        self.connection.busy_timeout(budget)?;
        result
    }

    pub fn save_queue_playback(&mut self, playback: &QueuePlayback) -> Result<bool> {
        if playback.position_us < 0
            || !matches!(playback.state.as_str(), "Playing" | "Paused" | "Stopped")
        {
            return Err("Invalid queued playback checkpoint".into());
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let cursor: Option<i64> = transaction.query_row(
            "SELECT cursor FROM queue_state WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        let epoch: i64 = transaction.query_row(
            "SELECT epoch FROM queue_session WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        if cursor != Some(playback.queue_id) || epoch != playback.session_epoch {
            return Ok(false);
        }
        let _ = queued_source(&transaction, playback.queue_id)?;
        let position = if playback.state == "Stopped" {
            0
        } else {
            playback.position_us
        };
        // An identical paused/stopped heartbeat must not invalidate the
        // query worker's data_version. Always revalidate the session and file.
        transaction.execute(
            "INSERT INTO queue_playback(singleton,queue_id,position_us,state,session_epoch)
             VALUES(1,?1,?2,?3,?4) ON CONFLICT(singleton) DO UPDATE SET
             queue_id=excluded.queue_id,position_us=excluded.position_us,
             state=excluded.state,session_epoch=excluded.session_epoch
             WHERE queue_id IS NOT excluded.queue_id OR position_us IS NOT excluded.position_us
             OR state IS NOT excluded.state OR session_epoch IS NOT excluded.session_epoch",
            params![
                playback.queue_id,
                position,
                playback.state,
                playback.session_epoch
            ],
        )?;
        transaction.commit()?;
        Ok(true)
    }
    pub fn restore_queue_playback(
        &self,
    ) -> Result<Option<(QueuePlayback, PathBuf, std::fs::File)>> {
        let transaction = self.connection.unchecked_transaction()?;
        let saved=transaction.query_row("SELECT p.queue_id,p.position_us,p.state,p.session_epoch FROM queue_playback p JOIN queue_state s ON s.cursor=p.queue_id JOIN queue_session e ON e.epoch=p.session_epoch WHERE p.singleton=1",[],|row|Ok(QueuePlayback {queue_id:row.get(0)?,position_us:row.get(1)?,state:row.get(2)?,session_epoch:row.get(3)?})).optional()?;
        let Some(saved) = saved else {
            return Ok(None);
        };
        if saved.position_us < 0
            || !matches!(saved.state.as_str(), "Playing" | "Paused" | "Stopped")
        {
            return Err("Invalid stored playback state".into());
        }
        let (path, file) = queued_source(&transaction, saved.queue_id)?;
        transaction.commit()?;
        Ok(Some((saved, path, file)))
    }
    pub fn queued_available(&self, id: i64) -> bool {
        queued_source(&self.connection, id).is_ok()
    }
    pub fn previous_queued(&self, before: i64) -> Result<Option<i64>> {
        Ok(self
            .connection
            .query_row(
                "SELECT id FROM queue_items WHERE id<?1 ORDER BY id DESC LIMIT 1",
                [before],
                |row| row.get(0),
            )
            .optional()?)
    }
    pub fn next_queued(&self, after: i64) -> Result<Option<i64>> {
        Ok(self
            .connection
            .query_row(
                "SELECT id FROM queue_items WHERE id>?1 ORDER BY id LIMIT 1",
                [after],
                |row| row.get(0),
            )
            .optional()?)
    }
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<Track>> {
        if query.len() > MAX_QUERY {
            return Err("Music query exceeds 4096 bytes".into());
        }
        let limit = limit.clamp(1, 200) as i64;
        // Treat user input as literal words, never raw FTS operators.
        let terms = query
            .split_whitespace()
            .map(|word| format!("\"{}\"", word.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" AND ");
        if terms.is_empty() || !self.connection.is_autocommit() {
            return self.search_sql(&terms, limit);
        }
        let revision = self.search_revision()?;
        {
            let mut cache = self.search_cache.borrow_mut();
            cache.at(revision);
            if let Some(index) = cache
                .rows
                .iter()
                .position(|(key, cap, _)| *key == terms && *cap == limit)
            {
                let item = cache
                    .rows
                    .remove(index)
                    .expect("cache index was just found");
                let hit = item.2.clone();
                cache.rows.push_front(item);
                return Ok(hit);
            }
        }
        let started = Instant::now();
        let rows = self.search_sql(&terms, limit)?;
        // A concurrent publication can race with a miss. Never memoize a
        // result across the boundary, even if its visible rows are unchanged.
        if started.elapsed() >= Duration::from_millis(5) && self.search_revision()? == revision {
            self.search_cache.borrow_mut().remember(terms, limit, &rows);
        }
        Ok(rows)
    }

    /// Cancel obsolete read-only queries on their owning connection. The
    /// predicate must stay false after supersession; no partial result or
    /// error from a retired generation should become actionable.
    pub fn search_while_current(
        &mut self,
        query: &str,
        limit: usize,
        current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<Option<Vec<Track>>> {
        if !current() {
            return Ok(None);
        }
        let current = Arc::new(current);
        let active = Arc::clone(&current);
        self.connection
            .progress_handler(SEARCH_PROGRESS_OPS, Some(move || !active()))?;
        let result = self.search(query, limit);
        // Remove the hook even on SQL errors/interrupts before this connection
        // is reused by the next generation.
        self.connection.progress_handler(0, None::<fn() -> bool>)?;
        if current() {
            result.map(Some)
        } else {
            Ok(None)
        }
    }

    /// Return the existing exact search result with a conservative proof that
    /// the catalog did not change during the read. A racing commit or an
    /// unavailable revision still returns the original rows, but never a
    /// proof that UI objects may be reused. Only the sole query worker may
    /// compare revisions from its own connection.
    pub fn search_while_current_snapshot(
        &mut self,
        query: &str,
        limit: usize,
        current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<Option<SearchRows>> {
        let before = self
            .connection
            .is_autocommit()
            .then(|| self.search_revision().ok())
            .flatten();
        let Some(tracks) = self.search_while_current(query, limit, current)? else {
            return Ok(None);
        };
        let revision = before.filter(|revision| {
            self.connection.is_autocommit()
                && self.search_revision().ok().as_ref() == Some(revision)
        });
        Ok(Some(SearchRows { tracks, revision }))
    }

    fn search_revision(&self) -> Result<SearchRevision> {
        // data_version observes committed changes on other connections.
        // total_changes separately covers this connection, including triggers.
        Ok(SearchRevision(
            self.connection
                .pragma_query_value(None, "data_version", |row| row.get(0))?,
            self.connection.total_changes(),
        ))
    }

    // A proof belongs only to this library connection. Both schemas are
    // included because same-connection DDL need not change total_changes.
    fn prior_stamp(&self) -> Result<PriorStamp> {
        let revision = self.search_revision()?;
        let main_schema = self
            .connection
            .query_row("PRAGMA main.schema_version", [], |r| r.get(0))?;
        let temp_schema = self
            .connection
            .query_row("PRAGMA temp.schema_version", [], |r| r.get(0))?;
        if self.search_revision()? != revision {
            return Err("Music scan revision changed during proof".into());
        }
        Ok(PriorStamp {
            revision,
            main_schema,
            temp_schema,
        })
    }

    fn search_sql(&self, terms: &str, limit: i64) -> Result<Vec<Track>> {
        let columns = "t.path,t.title,t.artist,t.album,t.duration";
        let sql = if terms.is_empty() {
            format!("SELECT {columns} FROM tracks t ORDER BY t.path LIMIT ?2")
        } else {
            format!(
                "SELECT {columns} FROM search JOIN tracks t ON t.id=search.rowid WHERE search MATCH ?1 ORDER BY rank,t.path LIMIT ?2"
            )
        };
        let mut statement = self.connection.prepare(&sql)?;
        let rows = statement.query_map(params![terms, limit], |row| {
            Ok(Track {
                path: row.get(0)?,
                title: row.get(1)?,
                artist: row.get(2)?,
                album: row.get(3)?,
                duration_seconds: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }
    /// Complete scans commit atomically. Cancellation, inaccessible directories,
    /// identity changes and budget exhaustion leave the previous catalog intact.
    pub fn scan(&mut self, root: &Path, cancelled: &AtomicBool) -> Result<ScanSummary> {
        self.scan_with_playback(root, cancelled, &AtomicBool::new(false))
    }

    fn scan_with_playback(
        &mut self,
        root: &Path,
        cancelled: &AtomicBool,
        playing: &AtomicBool,
    ) -> Result<ScanSummary> {
        let mut budget = probe_budget::ProbeBudget::new();
        let mut width = || budget.width(playing.load(Ordering::Relaxed));
        self.scan_with_extractor(
            root,
            cancelled,
            || preflight(cancelled),
            ScanExtractor::Parallel(&probe, &mut width),
        )
    }

    /// Live playback intent belongs to this window, never to a persisted
    /// queue checkpoint. It is sampled by the worker, without querying GTK.
    pub fn scan_during_playback(
        &mut self,
        root: &Path,
        cancelled: Arc<AtomicBool>,
        playing: &AtomicBool,
    ) -> Result<ScanSummary> {
        self.with_scan_cancellation(cancelled, |library, flag| {
            library.scan_with_playback(root, flag, playing)
        })
    }

    /// Desktop worker scans can interrupt long SQLite statements, not just
    /// observe cancellation between statements. Keep the borrowed API for
    /// synchronous callers; the owned flag lives for the SQLite callback.
    pub fn scan_cancellable(
        &mut self,
        root: &Path,
        cancelled: Arc<AtomicBool>,
    ) -> Result<ScanSummary> {
        self.with_scan_cancellation(cancelled, |library, flag| library.scan(root, flag))
    }

    fn with_scan_cancellation<T>(
        &mut self,
        cancelled: Arc<AtomicBool>,
        scan: impl FnOnce(&mut Self, &AtomicBool) -> Result<T>,
    ) -> Result<T> {
        // The worker owns this connection, and scan starts its own
        // transactions. Never install a callback inside a caller's transaction.
        if !self.connection.is_autocommit() {
            self.prior_snapshot = None;
            return Err("Music scan requires an independent transaction".into());
        }
        let flag = Arc::clone(&cancelled);
        if let Err(error) = self.connection.progress_handler(
            SEARCH_PROGRESS_OPS,
            Some(move || flag.load(Ordering::Relaxed)),
        ) {
            self.prior_snapshot = None;
            return Err(error.into());
        }
        let result = scan(self, &cancelled);
        if result.is_err() {
            self.prior_snapshot = None;
        }
        // SQLite may already have rolled back an interrupted write. Clear
        // the callback before any remaining rollback or the next worker job.
        if let Err(error) = self.connection.progress_handler(0, None::<fn() -> bool>) {
            self.prior_snapshot = None;
            return Err(error.into());
        }
        if !self.connection.is_autocommit() {
            self.prior_snapshot = None;
            self.connection.execute_batch("ROLLBACK")?;
            return Err("Music scan left an unfinished transaction; rolled back".into());
        }
        match result {
            Err(error)
                if cancelled.load(Ordering::Relaxed)
                    && error
                        .downcast_ref::<rusqlite::Error>()
                        .and_then(rusqlite::Error::sqlite_error_code)
                        == Some(rusqlite::ErrorCode::OperationInterrupted) =>
            {
                Err("Music scan cancelled".into())
            }
            other => other,
        }
    }

    #[cfg(test)]
    fn scan_with_probe(
        &mut self,
        root: &Path,
        cancelled: &AtomicBool,
        preflight: impl FnOnce() -> Result<()>,
        mut extract: impl FnMut(&Path, &std::fs::File, &AtomicBool) -> Result<Track>,
    ) -> Result<ScanSummary> {
        self.scan_with_extractor(
            root,
            cancelled,
            preflight,
            ScanExtractor::Serial(&mut extract),
        )
    }

    fn scan_with_extractor<'a>(
        &mut self,
        root: &Path,
        cancelled: &'a AtomicBool,
        preflight: impl FnOnce() -> Result<()>,
        extract: ScanExtractor<'a>,
    ) -> Result<ScanSummary> {
        let previous_prior = self.prior_snapshot.take();
        let root = std::fs::canonicalize(root)?;
        let root_text = root.to_str().ok_or("Root must be UTF-8")?;
        let root_metadata = std::fs::metadata(&root)?;
        let root_id: i64 = self
            .connection
            .query_row("SELECT id FROM roots WHERE path=?1", [root_text], |row| {
                row.get(0)
            })
            .optional()?
            .ok_or("Music root has not been explicitly added")?;
        if cancelled.load(Ordering::Relaxed) {
            return Err("Music scan cancelled".into());
        }
        let entries = std::env::var_os("JWM_MUSIC_SCAN_ENTRIES");
        let entry_limit = entry_budget(entries.as_ref().map(|s| s.to_str().unwrap_or_default()))?;
        preflight()?;
        // The temporary snapshot and staging tables are private to this
        // connection. Preserve the unique path lookup used during traversal
        // and record the original track ID as an integer lookup hint for the
        // publication comparison. The ID is not part of catalog equality.
        // Keep changed/new scan_seen rows in their original visit order.
        // Confirm prior paths by their private snapshot ID, never by a
        // current catalog rowid. Materialize the original seen paths only
        // when the existing full-removal fallback needs them.
        // Walk and probe without keeping the main writer locked.
        let start_stamp = self
            .connection
            .is_autocommit()
            .then(|| self.prior_stamp().ok())
            .flatten();
        let reusable = previous_prior.filter(|prior| {
            prior.root_id == root_id && Some(prior.stamp) == start_stamp && reuse_prior_enabled()
        });
        let original_tracks = if let Some(prior) = reusable {
            // The prior table and its unique lookup index are unchanged;
            // clear only the other private, per-scan work tables. The
            // ordinary filesystem walk and exact last catalog comparison
            // below are still required.
            self.connection.execute_batch(
                "DELETE FROM scan_seen; DELETE FROM scan_confirmed; DELETE FROM scan_keep_paths;",
            )?;
            #[cfg(test)]
            PRIOR_REUSE_HITS.set(PRIOR_REUSE_HITS.get() + 1);
            #[cfg(debug_assertions)]
            if std::env::var_os("JWM_MUSIC_TRACE_PRIOR_REUSE").is_some() {
                eprintln!("JWM_MUSIC_PRIOR_REUSE count={}", prior.count);
            }
            prior.count
        } else {
            stage_prior_snapshot(&self.connection, root_id)?
        };
        let directory = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(&root)?;
        if !same_identity(&directory.metadata()?, &root_metadata) {
            return Err("Music root changed before scanning".into());
        }
        // Only TEMP tables are accessed during this deferred transaction.
        // Batch their private journal work without starting a main-catalog
        // transaction or holding its writer lock during metadata extraction.
        // Keep the original rowid insertion order and publication checks.
        let staging = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Deferred)?;
        let (mut summary, replaced, prepared_sparse) = {
            let mut scan = Scan {
                prior_identity: staging
                    .prepare("SELECT track_id,identity FROM scan_prior WHERE path=?1")?,
                confirm_prior: ConfirmedPrior::new(&staging, original_tracks)?,
                stage_changed: staging.prepare(
                    "INSERT INTO scan_seen(path,identity,title,artist,album,duration)
                         VALUES(?1,?2,?3,?4,?5,?6)",
                )?,
                entry_limit,
                device: root_metadata.dev(),
                cancelled,
                summary: ScanSummary::default(),
                replaced: 0,
            };
            // Drop every input sender and join all scoped workers even on
            // traversal error, cancellation or failed thread creation.
            std::thread::scope(|scope| -> Result<()> {
                let mut pipeline = Pipeline::new(scope, cancelled, extract);
                scan.visit(directory, &root, 0, &mut pipeline)?;
                pipeline.drain(&mut scan)
            })?;
            let prepared_sparse = scan.confirm_prior.finish(
                &staging,
                original_tracks.saturating_sub(scan.summary.unchanged + scan.replaced),
                cancelled,
            )?;
            (scan.summary, scan.replaced, prepared_sparse)
        };
        if cancelled.load(Ordering::Relaxed) {
            return Err("Music scan cancelled".into());
        }
        // Compute a small missing-path set on the private TEMP transaction,
        // before taking the catalog writer. Do not retain original rowids:
        // an equivalent path/identity can acquire a different rowid.
        let covered = summary.unchanged + replaced;
        let sparse_removals =
            prepared_sparse || stage_sparse_removals(&staging, original_tracks, covered)?;
        if cancelled.load(Ordering::Relaxed) {
            return Err("Music scan cancelled".into());
        }
        if covered != original_tracks && !sparse_removals {
            // Preserve the existing broad-removal SQL and writer critical
            // section: recover its exact seen path set in the private TEMP
            // transaction, while the prior snapshot IDs are still local.
            materialize_confirmed_paths(&staging)?;
        }
        if cancelled.load(Ordering::Relaxed) {
            return Err("Music scan cancelled".into());
        }
        if summary.indexed != 0 {
            validate_staged_sources(&staging, cancelled)?;
        }
        staging.commit()?;
        // Debug-only, opt-in witness for the owned native scan fixture.
        // Emitted outside the main writer; never changes admission.
        #[cfg(debug_assertions)]
        if sparse_removals && std::env::var_os("JWM_MUSIC_TRACE_SPARSE_REMOVAL").is_some() {
            eprintln!(
                "JWM_MUSIC_SPARSE staged={}",
                original_tracks.saturating_sub(summary.unchanged + replaced)
            );
        }
        #[cfg(debug_assertions)]
        if !sparse_removals
            && covered != original_tracks
            && std::env::var_os("JWM_MUSIC_TRACE_BROAD_REMOVAL").is_some()
        {
            eprintln!(
                "JWM_MUSIC_BROAD staged={}",
                original_tracks.saturating_sub(covered)
            );
        }
        if cancelled.load(Ordering::Relaxed) {
            return Err("Music scan cancelled".into());
        }
        if !same_identity(&std::fs::metadata(&root)?, &root_metadata) {
            return Err("Music root changed during scan; retry".into());
        }
        // A fully unchanged scan has nothing to publish. Validate its
        // original catalog against a single read snapshot instead of
        // holding the WAL writer lock while comparing every track. Its
        // result describes that snapshot; all changed or removed tracks
        // still require the original immediate publication transaction.
        let unchanged = summary.indexed == 0 && summary.unchanged == original_tracks;
        let transaction = if unchanged {
            self.connection.transaction()?
        } else {
            begin_scan_write(&self.connection, cancelled)?
        };
        if cancelled.load(Ordering::Relaxed) {
            return Err("Music scan cancelled".into());
        }
        if !same_identity(&std::fs::metadata(&root)?, &root_metadata) {
            return Err("Music root changed before publication; retry".into());
        }
        let current_root = transaction
            .query_row("SELECT id FROM roots WHERE path=?1", [root_text], |row| {
                row.get::<_, i64>(0)
            })
            .optional()?;
        if current_root != Some(root_id) || scan_catalog_changed_by_id(&transaction, root_id)? {
            return Err("Music catalog changed during scan; retry".into());
        }
        if summary.indexed != 0 {
            // The scan already owns the root publication transaction.
            // Never acquire a writer lock just to upgrade a search trigger.
            upgrade_search_update_trigger(&transaction)?;
            transaction.execute(
                "INSERT INTO tracks(root_id,path,identity,title,artist,album,duration)
                  SELECT ?1,path,identity,title,artist,album,duration
                  FROM scan_seen WHERE title IS NOT NULL ORDER BY rowid
                  ON CONFLICT(path) DO UPDATE SET identity=excluded.identity,title=excluded.title,
                      artist=excluded.artist,album=excluded.album,duration=excluded.duration",
                [root_id],
            )?;
        }
        // Unique staged paths cover the prior set if every original was
        // unchanged or successfully re-probed. New and rejected paths do
        // not count. Avoid a full anti-join under the writer for tag edits.
        if summary.unchanged + replaced != original_tracks {
            ensure_queue_track_index(&transaction)?;
            summary.removed = if sparse_removals {
                // Resolve current IDs by unique path inside the same writer
                // transaction, after today's exact catalog equality proof.
                delete_sparse_removals(&transaction, root_id)?
            } else {
                transaction.execute(
                    "DELETE FROM tracks WHERE root_id=?1 AND path NOT IN (SELECT path FROM scan_keep_paths)",
                    [root_id],
                )?
            };
        }
        if cancelled.load(Ordering::Relaxed) {
            return Err("Music scan cancelled".into());
        }
        transaction.commit()?;
        // Only successful, entirely unchanged scans can certify the exact
        // prior table for a future scan. Temp work changes total_changes, so
        // compare the external main revision and main schema with the start,
        // and retain the full final stamp for the next admission. Changed,
        // cancelled or ambiguous scans leave the consumed proof empty.
        if unchanged
            && summary.rejected == 0
            && original_tracks >= 4096
            && let (Some(before), Ok(after)) = (start_stamp, self.prior_stamp())
            && before.revision.0 == after.revision.0
            && before.main_schema == after.main_schema
        {
            self.prior_snapshot = Some(PriorSnapshot {
                root_id,
                count: original_tracks,
                stamp: after,
            });
        }
        #[cfg(debug_assertions)]
        if sparse_removals && std::env::var_os("JWM_MUSIC_TRACE_SPARSE_REMOVAL").is_some() {
            eprintln!("JWM_MUSIC_SPARSE committed={}", summary.removed);
        }
        #[cfg(debug_assertions)]
        if !sparse_removals
            && covered != original_tracks
            && std::env::var_os("JWM_MUSIC_TRACE_BROAD_REMOVAL").is_some()
        {
            eprintln!("JWM_MUSIC_BROAD committed={}", summary.removed);
        }
        Ok(summary)
    }
}
#[cfg(test)]
thread_local! {
    static PRIOR_REUSE_HITS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static PRIOR_REUSE_DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
#[inline]
fn reuse_prior_enabled() -> bool {
    #[cfg(test)]
    {
        !PRIOR_REUSE_DISABLED.get()
    }
    #[cfg(not(test))]
    {
        true
    }
}

// Bulk-building the private unique path index can avoid random B-tree
// inserts when track row IDs bear little relationship to path order.
// Admit it only on the shipped root index and a bounded sample from a
// nontrivial root. The sample is a performance hint, never a catalog
// equality proof. Sorted, reverse-sorted and small roots keep incremental
// indexing; legacy databases do not acquire a new main-catalog index.
fn bulk_prior_index(db: &Connection, root_id: i64) -> rusqlite::Result<bool> {
    let shipped: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index'
          AND name='tracks_by_root' AND tbl_name='tracks'
          AND sql='CREATE INDEX tracks_by_root ON tracks(root_id)')",
        [],
        |row| row.get(0),
    )?;
    if !shipped {
        return Ok(false);
    }
    let mut query = db.prepare(
        "SELECT path FROM tracks INDEXED BY tracks_by_root
         WHERE root_id=?1 ORDER BY id LIMIT 64 OFFSET 4032",
    )?;
    let mut rows = query.query([root_id])?;
    let mut previous = String::new();
    let (mut count, mut ascending, mut descending) = (0, 0, 0);
    while let Some(row) = rows.next()? {
        // A non-text or malformed path is not a performance hint. Retain
        // the original scan path and its existing validation/error behavior.
        let Ok(path) = row.get_ref(0)?.as_str() else {
            return Ok(false);
        };
        if path.len() > 16_384 {
            return Ok(false);
        }
        if count != 0 {
            ascending += usize::from(previous.as_str() < path);
            descending += usize::from(previous.as_str() > path);
        }
        previous.clear();
        previous.push_str(path);
        count += 1;
    }
    Ok(count == 64 && ascending >= 16 && descending >= 16)
}

fn stage_prior_snapshot(db: &Connection, root_id: i64) -> rusqlite::Result<usize> {
    let bulk = bulk_prior_index(db, root_id)?;
    db.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS scan_prior(track_id INTEGER PRIMARY KEY, path TEXT NOT NULL, identity TEXT NOT NULL);
         CREATE TEMP TABLE IF NOT EXISTS scan_seen(path TEXT PRIMARY KEY, identity TEXT NOT NULL,
             title TEXT, artist TEXT, album TEXT, duration REAL);
         CREATE TEMP TABLE IF NOT EXISTS scan_confirmed(track_id INTEGER PRIMARY KEY);
         CREATE TEMP TABLE IF NOT EXISTS scan_keep_paths(path TEXT PRIMARY KEY) WITHOUT ROWID;
         DELETE FROM scan_prior;
         DELETE FROM scan_seen;
         DELETE FROM scan_confirmed;
         DELETE FROM scan_keep_paths;",
    )?;
    if bulk {
        db.execute_batch("DROP INDEX IF EXISTS temp.scan_prior_path;")?;
    } else {
        // Also repairs the private index after an interrupted bulk build.
        db.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS temp.scan_prior_path ON scan_prior(path);",
        )?;
    }
    let count = db.execute(
        "INSERT INTO scan_prior(track_id,path,identity) SELECT id,path,identity FROM tracks WHERE root_id=?1",
        [root_id],
    )?;
    if bulk {
        // Complete and validate uniqueness before any walker lookup. The
        // main read snapshot was the same single INSERT SELECT as before;
        // index construction only reads and writes private TEMP pages.
        db.execute_batch("CREATE UNIQUE INDEX temp.scan_prior_path ON scan_prior(path);")?;
    }
    Ok(count)
}

// Only a small deletion set on a large root can amortize this additional
// private work by shortening the catalog writer critical section.
fn stage_sparse_removals(
    connection: &Connection,
    original_tracks: usize,
    covered_tracks: usize,
) -> rusqlite::Result<bool> {
    let missing = original_tracks.saturating_sub(covered_tracks);
    if original_tracks < 4096 || !(1..=256).contains(&missing) {
        return Ok(false);
    }
    connection.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS scan_removed(path TEXT PRIMARY KEY) WITHOUT ROWID;
         DELETE FROM scan_removed;",
    )?;
    let staged = connection.execute(
        "INSERT INTO scan_removed SELECT path FROM scan_prior
         WHERE track_id NOT IN (SELECT track_id FROM scan_confirmed)",
        [],
    )?;
    // The count is only an admission proof. Unexpected sets use the existing
    // deletion path; they do not change the scan's validity or success gate.
    Ok(staged == missing)
}

// Changed/new rows already occupy scan_seen in their original relative
// visit order. Broad removal needs only a unique, exact path set, not an
// extra copy of the prior identity or changed metadata. Materialize that
// set privately so the main writer uses the original path membership
// predicate, never a prior rowid.
fn materialize_confirmed_paths(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO scan_keep_paths
         SELECT p.path FROM scan_prior p
         JOIN scan_confirmed c ON c.track_id=p.track_id
         ORDER BY p.path",
        [],
    )?;
    connection.execute(
        "INSERT INTO scan_keep_paths
         SELECT s.path FROM scan_seen s
         WHERE NOT EXISTS(SELECT 1 FROM scan_keep_paths k WHERE k.path=s.path)",
        [],
    )?;
    Ok(())
}

fn delete_sparse_removals(connection: &Connection, root_id: i64) -> rusqlite::Result<usize> {
    connection.execute(
        "DELETE FROM tracks WHERE id IN (
            SELECT t.id FROM scan_removed r CROSS JOIN tracks t
            ON t.path=r.path WHERE t.root_id=?1)",
        [root_id],
    )
}

fn busy_budget(db: &Connection) -> rusqlite::Result<Duration> {
    // SQLite's busy timeout is a nonnegative signed 32-bit millisecond
    // value. rusqlite implements checked FromSql for u32, not u64.
    let millis: u32 = db.pragma_query_value(None, "busy_timeout", |r| r.get(0))?;
    Ok(Duration::from_millis(u64::from(millis)))
}

// SQLite's VM progress hook cannot interrupt a busy-handler sleep. Only
// retry BEGIN (no statements have run) and preserve shorter caller budgets.
fn begin_scan_write<'a>(
    db: &'a Connection,
    cancelled: &AtomicBool,
) -> Result<rusqlite::Transaction<'a>> {
    let budget = busy_budget(db)?;
    let busy = Some(rusqlite::ErrorCode::DatabaseBusy);
    let deadline = Instant::now() + budget;
    let result = loop {
        if cancelled.load(Ordering::Relaxed) {
            break Err("Music scan cancelled".into());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if let Err(error) = db.busy_timeout(remaining.min(Duration::from_millis(25))) {
            break Err(error.into());
        }
        match rusqlite::Transaction::new_unchecked(db, TransactionBehavior::Immediate) {
            Err(error) if error.sqlite_error_code() == busy => {
                if cancelled.load(Ordering::Relaxed) {
                    break Err("Music scan cancelled".into());
                }
                if Instant::now() >= deadline {
                    break Err(error.into());
                }
            }
            other => break other.map_err(Into::into),
        }
    };
    db.busy_timeout(budget)?;
    result
}

const DELETE_TRIGGER: &str = r#"CREATE TRIGGER tracks_ad AFTER DELETE ON tracks BEGIN
INSERT INTO search(search,rowid,title,artist,album,path) VALUES('delete',old.id,old.title,old.artist,old.album,old.path); END"#;

fn rebuild_after_removal(tx: &rusqlite::Transaction<'_>, id: i64) -> rusqlite::Result<bool> {
    let schema = include_str!("rebuild_schema.sql");
    let stock: bool = tx.query_row(schema, [DELETE_TRIGGER], |r| r.get(0))?;
    if !stock {
        return Ok(false);
    }
    tx.query_row(include_str!("rebuild_budget.sql"), [id], |r| r.get(0))
}

// SQLite stores the historical trigger without IF NOT EXISTS or the final
// semicolon. Only the exact shipped predecessor may be replaced.
const LEGACY_SEARCH_UPDATE_TRIGGER: &str = r#"CREATE TRIGGER tracks_au AFTER UPDATE ON tracks BEGIN
INSERT INTO search(search,rowid,title,artist,album,path) VALUES('delete',old.id,old.title,old.artist,old.album,old.path);
INSERT INTO search(rowid,title,artist,album,path) VALUES(new.id,new.title,new.artist,new.album,new.path); END"#;
const GUARDED_SEARCH_UPDATE_TRIGGER: &str = r#"CREATE TRIGGER tracks_au AFTER UPDATE ON tracks
WHEN old.id IS NOT new.id OR old.title IS NOT new.title OR old.artist IS NOT new.artist
OR old.album IS NOT new.album OR old.path IS NOT new.path BEGIN
INSERT INTO search(search,rowid,title,artist,album,path) VALUES('delete',old.id,old.title,old.artist,old.album,old.path);
INSERT INTO search(rowid,title,artist,album,path) VALUES(new.id,new.title,new.artist,new.album,new.path); END;"#;

fn search_update_trigger(connection: &Connection) -> rusqlite::Result<Option<String>> {
    connection
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE type='trigger' AND name='tracks_au'",
            [],
            |row| row.get(0),
        )
        .optional()
}

fn upgrade_search_update_trigger(transaction: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    if search_update_trigger(transaction)?.as_deref() == Some(LEGACY_SEARCH_UPDATE_TRIGGER) {
        transaction.execute("DROP TRIGGER tracks_au", [])?;
        transaction.execute(GUARDED_SEARCH_UPDATE_TRIGGER, [])?;
    }
    Ok(())
}

// SQLite's foreign-key actions otherwise scan the complete queue for
// each deleted track. Normal queues are capped at 512 entries, so the
// index is cheap to create in the existing catalog deletion
// transaction. Do not upgrade populated databases during open, and
// leave empty and oversized externally edited queues on the original path.
fn ensure_queue_track_index(connection: &Connection) -> rusqlite::Result<()> {
    let bounded_nonempty: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM queue_items)
          AND NOT EXISTS(SELECT 1 FROM queue_items LIMIT 1 OFFSET 512)",
        [],
        |row| row.get(0),
    )?;
    if bounded_nonempty {
        connection.execute_batch(
            "CREATE INDEX IF NOT EXISTS queue_items_by_track ON queue_items(track_id);",
        )?;
    }
    Ok(())
}

// Both path sets are unique and contain only non-null paths copied from
// tracks. Equal counts and an exact lookup of every current identity prove
// equality in both directions without building EXCEPT temp trees under the
// main writer lock. The caller holds its read or write transaction.
fn scan_catalog_changed(connection: &Connection, root_id: i64) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT
            (SELECT count(*) FROM tracks WHERE root_id=?1) != (SELECT count(*) FROM scan_prior)
            OR EXISTS(SELECT 1 FROM tracks t LEFT JOIN scan_prior p ON p.path=t.path
              WHERE t.root_id=?1 AND (p.path IS NULL OR p.identity != t.identity))",
        [root_id],
        |row| row.get(0),
    )
}

// The rowid join proves equality when equal-count rows match by ID.
// A mismatching row with the same unique path and a different identity
// proves a conflict immediately. An ID/path mismatch alone is ambiguous:
// IDs are not catalog identity. Use the original path comparison for that
// case in the same read/write transaction; never accept an ambiguous result.
fn scan_catalog_changed_by_id(connection: &Connection, root_id: i64) -> rusqlite::Result<bool> {
    let proof: i64 = connection.query_row(
        "SELECT CASE
            WHEN (SELECT count(*) FROM tracks WHERE root_id=?1) != (SELECT count(*) FROM scan_prior) THEN 1
            ELSE COALESCE((SELECT CASE WHEN p.path=t.path THEN 1 ELSE 2 END
              FROM tracks t LEFT JOIN scan_prior p ON p.track_id=t.id
              WHERE t.root_id=?1 AND (p.path IS NULL OR p.path != t.path OR p.identity != t.identity)
              LIMIT 1), 0) END",
        [root_id],
        |row| row.get(0),
    )?;
    match proof {
        0 => Ok(false),
        1 => Ok(true),
        _ => scan_catalog_changed(connection, root_id),
    }
}

// Long scans may finish hours after the earliest probe. Recheck changed
// observations in streaming order, before competing for the main writer.
// Playback still reopens and verifies the source independently.
fn validate_staged_sources(db: &Connection, cancelled: &AtomicBool) -> Result<()> {
    let mut query = db.prepare("SELECT path,identity FROM scan_seen WHERE title IS NOT NULL")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        if cancelled.load(Ordering::Relaxed) {
            return Err("Music scan cancelled".into());
        }
        let path: String = row.get(0)?;
        let expected: String = row.get(1)?;
        let actual = std::fs::symlink_metadata(path)?;
        if !actual.is_file() || identity(&actual) != expected {
            return Err("Audio file changed before publication; retry".into());
        }
    }
    Ok(())
}

#[cfg(test)]
type ExtractTrack<'a> = dyn FnMut(&Path, &std::fs::File, &AtomicBool) -> Result<Track> + 'a;
type SharedExtractTrack<'a> =
    dyn Fn(&Path, &std::fs::File, &AtomicBool) -> Result<Track> + Sync + 'a;

enum ScanExtractor<'a> {
    #[cfg(test)]
    Serial(&'a mut ExtractTrack<'a>),
    Parallel(&'a SharedExtractTrack<'a>, &'a mut dyn FnMut() -> usize),
}

struct PendingProbe {
    path: PathBuf,
    file: std::fs::File,
    metadata: std::fs::Metadata,
    observed: String,
    prior_id: Option<i64>,
}

impl PendingProbe {
    fn validate(&self) -> Result<()> {
        if !same_identity(&self.file.metadata()?, &self.metadata)
            || !same_identity(&std::fs::symlink_metadata(&self.path)?, &self.metadata)
        {
            return Err("Audio file changed during metadata extraction; scan rolled back".into());
        }
        Ok(())
    }
}

// A dense, nontrivial prior rowid interval is an exact membership proof:
// count == max - min + 1 and INTEGER PRIMARY KEY is unique. Record its
// confirmations in a bounded bitset instead of touching a private SQLite
// B-tree for every unchanged path. Only removal processing needs the
// original SQL membership set; reconstruct it before either removal path.
struct ConfirmedPrior<'db> {
    insert: rusqlite::Statement<'db>,
    dense: Option<(i64, usize, Vec<u64>)>,
}

impl<'db> ConfirmedPrior<'db> {
    fn new(db: &'db Connection, count: usize) -> rusqlite::Result<Self> {
        let insert = db.prepare("INSERT INTO scan_confirmed(track_id) VALUES(?1)")?;
        let dense = if (4096..=MAX_ENTRIES).contains(&count) {
            let (min, max): (Option<i64>, Option<i64>) = db.query_row(
                "SELECT (SELECT min(track_id) FROM scan_prior),
                        (SELECT max(track_id) FROM scan_prior)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            min.zip(max).and_then(|(min, max)| {
                let span = max.checked_sub(min)?.checked_add(1)?;
                if usize::try_from(span).ok()? != count {
                    return None;
                }
                let len = count.div_ceil(64);
                let mut bits = Vec::new();
                bits.try_reserve_exact(len).ok()?;
                bits.resize(len, 0);
                Some((min, count, bits))
            })
        } else {
            None
        };
        Ok(Self { insert, dense })
    }

    fn mark(&mut self, id: i64) -> rusqlite::Result<()> {
        let Some((min, count, bits)) = &mut self.dense else {
            self.insert.execute([id])?;
            return Ok(());
        };
        let offset = id.checked_sub(*min).and_then(|n| usize::try_from(n).ok());
        let Some(offset) = offset.filter(|n| *n < *count) else {
            return Err(rusqlite::Error::InvalidQuery);
        };
        let mask = 1 << (offset % 64);
        let slot = &mut bits[offset / 64];
        if *slot & mask != 0 {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY),
                Some("UNIQUE constraint failed: scan_confirmed.track_id".into()),
            ));
        }
        *slot |= mask;
        Ok(())
    }

    // True only when the existing sparse-removal path set is complete.
    // For a dense interval every unset bit names one actual prior row,
    // so a small omission set can be staged by primary key directly.
    fn finish(&mut self, db: &Connection, missing: usize, cancelled: &AtomicBool) -> Result<bool> {
        let Some((min, count, bits)) = &self.dense else {
            return Ok(false);
        };
        if missing == 0 {
            return Ok(false);
        }
        if (1..=256).contains(&missing) {
            db.execute_batch(
                "CREATE TEMP TABLE IF NOT EXISTS scan_removed(path TEXT PRIMARY KEY) WITHOUT ROWID;
                 DELETE FROM scan_removed;",
            )?;
            let mut insert = db.prepare(
                "INSERT INTO scan_removed SELECT path FROM scan_prior WHERE track_id=?1",
            )?;
            let mut staged = 0;
            for offset in 0..*count {
                if cancelled.load(Ordering::Relaxed) {
                    return Err("Music scan cancelled".into());
                }
                if bits[offset / 64] & (1 << (offset % 64)) == 0 {
                    staged += insert.execute([*min + offset as i64])?;
                }
            }
            if staged == missing {
                return Ok(true);
            }
            // Unexpected count: reconstruct the original membership set;
            // the existing sparse admission will independently recompute it.
        }
        // Reconstruct in increasing primary-key order. A bounded multi-row
        // statement reduces VM/reset overhead; if preparation is unavailable
        // (for example a lower SQLite parameter limit), use the original
        // one-row statement. The partial tail is also inserted one at a time.
        const BATCH: usize = 256;
        let sql = format!(
            "INSERT INTO scan_confirmed(track_id) VALUES {}",
            std::iter::repeat_n("(?)", BATCH)
                .collect::<Vec<_>>()
                .join(",")
        );
        let mut batch = db.prepare(&sql).ok();
        let mut pending = Vec::with_capacity(BATCH);
        for offset in 0..*count {
            if cancelled.load(Ordering::Relaxed) {
                return Err("Music scan cancelled".into());
            }
            if bits[offset / 64] & (1 << (offset % 64)) == 0 {
                continue;
            }
            let id = *min + offset as i64;
            if let Some(batch) = &mut batch {
                pending.push(id);
                if pending.len() == BATCH {
                    batch.execute(rusqlite::params_from_iter(&pending))?;
                    pending.clear();
                }
            } else {
                self.insert.execute([id])?;
            }
        }
        for id in pending {
            if cancelled.load(Ordering::Relaxed) {
                return Err("Music scan cancelled".into());
            }
            self.insert.execute([id])?;
        }
        Ok(false)
    }
}

struct Scan<'db> {
    prior_identity: rusqlite::Statement<'db>,
    confirm_prior: ConfirmedPrior<'db>,
    stage_changed: rusqlite::Statement<'db>,
    entry_limit: usize,
    device: u64,
    cancelled: &'db AtomicBool,
    summary: ScanSummary,
    replaced: usize,
}
impl Scan<'_> {
    fn visit(
        &mut self,
        directory: std::fs::File,
        display: &Path,
        depth: usize,
        pipeline: &mut Pipeline<'_, '_, '_>,
    ) -> Result<()> {
        if depth > MAX_DEPTH {
            return Err("Music scan depth budget exceeded".into());
        }
        let listing = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
        for entry in std::fs::read_dir(listing)? {
            if self.cancelled.load(Ordering::Relaxed) {
                return Err("Music scan cancelled".into());
            }
            let entry = entry?;
            self.summary.visited += 1;
            if self.summary.visited > self.entry_limit {
                return Err("Music scan entry budget exceeded".into());
            }
            let kind = entry.file_type()?;
            if kind.is_symlink() || !(kind.is_dir() || kind.is_file()) {
                continue;
            }
            let name = entry.file_name();
            let c_name = std::ffi::CString::new(name.as_bytes())?;
            // Resolve each immediate child against its opened parent; never
            // follow a replaced directory pathname or a late final symlink.
            let fd = unsafe {
                libc::openat(
                    directory.as_raw_fd(),
                    c_name.as_ptr(),
                    libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
                )
            };
            if fd < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            let file = unsafe { std::fs::File::from_raw_fd(fd) };
            let metadata = file.metadata()?;
            if metadata.dev() != self.device {
                continue;
            }
            let path = display.join(name);
            if metadata.is_dir() {
                self.visit(file, &path, depth + 1, pipeline)?;
                continue;
            }
            if !metadata.is_file() || !audio_extension(&path) {
                continue;
            }
            let Some(path_text) = path.to_str() else {
                self.summary.rejected += 1;
                continue;
            };
            if path_text.len() > 16_384 {
                self.summary.rejected += 1;
                continue;
            }
            let observed = identity(&metadata);
            if !same_identity(&std::fs::symlink_metadata(&path)?, &metadata) {
                return Err("Audio pathname changed during scan; retry".into());
            }
            let prior: Option<(i64, String)> = self
                .prior_identity
                .query_row([path_text], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?;
            if let Some((id, identity)) = &prior
                && identity == &observed
            {
                self.confirm_prior.mark(*id)?;
                self.summary.unchanged += 1;
                continue;
            }
            let job = PendingProbe {
                path,
                file,
                metadata,
                observed,
                prior_id: prior.map(|(id, _)| id),
            };
            pipeline.push(self, job)?;
        }
        Ok(())
    }

    fn finish_probe(&mut self, job: PendingProbe, track: Result<Track>) -> Result<()> {
        job.validate()?;
        match track {
            // Resource failures are not evidence that a track disappeared.
            // Never cascade them into track, queue or checkpoint deletions.
            Err(error) if error.is::<std::io::Error>() => return Err(error),
            Ok(track) => {
                // Keep changed/new rows in exact original visit order.
                if let Some(id) = job.prior_id {
                    self.confirm_prior.mark(id)?;
                }
                let path_text = job.path.to_str().ok_or("Music path must be UTF-8")?;
                self.stage_changed.execute(params![
                    path_text,
                    job.observed,
                    track.title,
                    track.artist,
                    track.album,
                    track.duration_seconds
                ])?;
                self.summary.indexed += 1;
                self.replaced += usize::from(job.prior_id.is_some());
            }
            Err(error) => {
                self.summary.rejected += 1;
                if self.summary.diagnostics.len() < 32 {
                    self.summary.diagnostics.push(
                        format!("{}: {}", job.path.display(), error)
                            .chars()
                            .take(1024)
                            .collect(),
                    );
                }
            }
        }
        Ok(())
    }
}
fn table_exists(connection: &Connection, name: &str) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |row| row.get(0),
    )?)
}
fn playback_extension_version(connection: &Connection) -> Result<i64> {
    if !table_exists(connection, "jwm_music_extensions")? {
        return Ok(0);
    }
    Ok(connection
        .query_row(
            "SELECT version FROM jwm_music_extensions WHERE name='playback'",
            [],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0))
}
fn queued_source(connection: &Connection, selected: i64) -> Result<(PathBuf, std::fs::File)> {
    let (path,expected,current):(String,String,String) = connection.query_row(
        "SELECT t.path,q.identity,t.identity FROM queue_items q JOIN tracks t ON t.id=q.track_id WHERE q.id=?1",
        [selected], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)))?;
    if expected != current {
        return Err("Queued track changed since it was added; remove and add it again".into());
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || identity(&metadata) != expected {
        return Err("Queued track changed on disk; scan and add it again".into());
    }
    Ok((PathBuf::from(path), file))
}
fn absolute_path(path: &Path) -> Result<PathBuf> {
    let path = if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir()?.join(path)
    };
    if path
        .components()
        .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err("Use the registered absolute root path".into());
    }
    Ok(std::fs::canonicalize(&path).unwrap_or(path))
}
// Compare the same seven fields as the persisted decimal identity, without
// serializing either metadata witness. Do not change the database encoding
// or omit the pathname/file re-observations around extraction.
fn same_identity(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    a.dev() == b.dev()
        && a.ino() == b.ino()
        && a.len() == b.len()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
}
fn identity(m: &std::fs::Metadata) -> String {
    format!(
        "{}:{}:{}:{}:{}:{}:{}",
        m.dev(),
        m.ino(),
        m.len(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec()
    )
}
fn audio_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "mp3"
                    | "flac"
                    | "ogg"
                    | "opus"
                    | "m4a"
                    | "aac"
                    | "wav"
                    | "wma"
                    | "aiff"
                    | "aif"
                    | "alac"
                    | "wv"
                    | "ape"
                    | "mp2"
                    | "mka"
                    | "tta"
            )
        })
}
// On every early return (including pipe setup or try_wait failure) close
// the owned process and reap it before the enclosing worker can return.
struct ProbeChild(std::process::Child);

impl Drop for ProbeChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl ProbeChild {
    fn wait(
        &mut self,
        cancelled: &AtomicBool,
        timeout: Duration,
    ) -> std::io::Result<std::process::ExitStatus> {
        let start = Instant::now();
        loop {
            if cancelled.load(Ordering::Relaxed) {
                return Err(std::io::Error::other("Music scan cancelled"));
            }
            if let Some(status) = self.0.try_wait()? {
                return Ok(status);
            }
            if start.elapsed() >= timeout {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "Audio metadata extraction timed out",
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn preflight(cancelled: &AtomicBool) -> Result<()> {
    let mut child = ProbeChild(
        Command::new("ffprobe")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    );
    if !child.wait(cancelled, Duration::from_secs(35))?.success() {
        return Err("ffprobe is unavailable".into());
    }
    Ok(())
}

fn probe(path: &Path, file: &std::fs::File, cancelled: &AtomicBool) -> Result<Track> {
    let mut command = Command::new("ffprobe");
    command
        .env("OPENBLAS_NUM_THREADS", "1")
        .env("OMP_NUM_THREADS", "1")
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-show_entries",
            "format=duration:format_tags=title,artist,album:stream=codec_type",
            "-of",
            "json",
        ])
        .arg("/proc/self/fd/0")
        .stdin(Stdio::from(file.try_clone()?))
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    unsafe {
        command.pre_exec(|| {
            let memory = libc::rlimit {
                rlim_cur: 512 * 1024 * 1024,
                rlim_max: 512 * 1024 * 1024,
            };
            let cpu = libc::rlimit {
                rlim_cur: 2,
                rlim_max: 2,
            };
            if libc::setrlimit(libc::RLIMIT_AS, &memory) != 0
                || libc::setrlimit(libc::RLIMIT_CPU, &cpu) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    if cancelled.load(Ordering::Relaxed) {
        return Err(std::io::Error::other("Music scan cancelled").into());
    }
    let mut child = ProbeChild(command.spawn()?);
    let output = child
        .0
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("Missing metadata pipe"))?;
    let reader = std::thread::Builder::new().spawn(move || {
        let mut bytes = Vec::new();
        output.take(65537).read_to_end(&mut bytes).map(|_| bytes)
    })?;
    let status = child.wait(cancelled, Duration::from_secs(3));
    drop(child);
    let bytes = reader
        .join()
        .map_err(|_| std::io::Error::other("Metadata reader failed"))??;
    let status = status?;
    if status.code().is_none() {
        return Err(std::io::Error::other("Metadata process terminated by signal").into());
    }
    if !status.success() || bytes.len() > 65536 {
        return Err("Audio metadata extraction failed or exceeded its budget".into());
    }
    let value: serde_json::Value = serde_json::from_slice(&bytes)?;
    if !value["streams"]
        .as_array()
        .is_some_and(|streams| streams.iter().any(|stream| stream["codec_type"] == "audio"))
    {
        return Err("File has no audio stream".into());
    }
    let tags = &value["format"]["tags"];
    let tag = |key: &str| {
        tags.as_object()
            .and_then(|tags| tags.iter().find(|(name, _)| name.eq_ignore_ascii_case(key)))
            .and_then(|(_, value)| value.as_str())
            .unwrap_or_default()
            .chars()
            .take(4096)
            .collect::<String>()
    };
    let duration = value["format"]["duration"]
        .as_str()
        .and_then(|text| text.parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n >= 0.0);
    Ok(Track {
        path: path.to_string_lossy().into_owned(),
        title: tag("title"),
        artist: tag("artist"),
        album: tag("album"),
        duration_seconds: duration,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_busy_budget_round_trips_all_supported_timeout_boundaries() {
        let db = Connection::open_in_memory().unwrap();
        for millis in [0, 1, 24, 25, 26, 250, 5_000, i32::MAX as u64] {
            let expected = Duration::from_millis(millis);
            db.busy_timeout(expected).unwrap();
            assert_eq!(busy_budget(&db).unwrap(), expected);
        }
    }

    #[test]
    fn scan_writer_cancel_timeout_and_success_restore_the_exact_busy_budget() {
        let fixture =
            std::env::temp_dir().join(format!("jwm-music-busy-budget-{}", std::process::id()));
        std::fs::create_dir(&fixture).unwrap();
        let db_path = fixture.join("catalog.db");
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE witness(id INTEGER PRIMARY KEY);")
            .unwrap();
        let blocker = Connection::open(&db_path).unwrap();
        blocker
            .execute_batch("BEGIN IMMEDIATE; INSERT INTO witness VALUES(1);")
            .unwrap();

        // Failure with no time to wait or with a short caller budget must
        // restore the exact timeout, without starting a transaction.
        for budget in [Duration::ZERO, Duration::from_millis(35)] {
            db.busy_timeout(budget).unwrap();
            let error = begin_scan_write(&db, &AtomicBool::new(false)).unwrap_err();
            assert_eq!(
                error
                    .downcast_ref::<rusqlite::Error>()
                    .and_then(rusqlite::Error::sqlite_error_code),
                Some(rusqlite::ErrorCode::DatabaseBusy)
            );
            assert!(db.is_autocommit());
            assert_eq!(busy_budget(&db).unwrap(), budget);
        }

        let budget = Duration::from_secs(5);
        db.busy_timeout(budget).unwrap();
        let cancelled = AtomicBool::new(false);
        let start = Instant::now();
        let (error, elapsed) = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                cancelled.store(true, Ordering::Relaxed);
            });
            let error = begin_scan_write(&db, &cancelled).unwrap_err();
            (error, start.elapsed())
        });
        assert!(error.to_string().contains("Music scan cancelled"));
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
        assert!(!blocker.is_autocommit());
        assert!(db.is_autocommit());
        assert_eq!(busy_budget(&db).unwrap(), budget);
        assert_eq!(
            db.query_row("SELECT count(*) FROM witness", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        println!(
            "MUSIC_BUSY_CANCEL elapsed_ms={:.3}",
            elapsed.as_secs_f64() * 1000.
        );

        // The held writer's work remains intact; a fresh scan can acquire
        // the same database, and the old cancelled token is independent.
        blocker.execute_batch("COMMIT").unwrap();
        let tx = begin_scan_write(&db, &AtomicBool::new(false)).unwrap();
        assert_eq!(busy_budget(&tx).unwrap(), budget);
        tx.execute("INSERT INTO witness VALUES(2)", []).unwrap();
        tx.commit().unwrap();
        assert!(db.is_autocommit());
        assert_eq!(busy_budget(&db).unwrap(), budget);
        assert_eq!(
            db.query_row("SELECT sum(id) FROM witness", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            3
        );
        drop(blocker);
        drop(db);
        std::fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    #[ignore = "paired cancellation during a held SQLite writer; run explicitly"]
    fn benchmark_scan_busy_cancellation() {
        let fixture = std::env::temp_dir().join(format!(
            "jwm-music-busy-cancel-bench-{}",
            std::process::id()
        ));
        std::fs::create_dir(&fixture).unwrap();
        let db_path = fixture.join("catalog.db");
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE witness(id INTEGER PRIMARY KEY); INSERT INTO witness VALUES(1);").unwrap();
        let blocker = Connection::open(&db_path).unwrap();
        blocker
            .execute_batch("BEGIN IMMEDIATE; INSERT INTO witness VALUES(2);")
            .unwrap();
        let budget = Duration::from_millis(250);
        db.busy_timeout(budget).unwrap();

        println!("MUSIC_BUSY_PAIR control,trial,warmup,arm,elapsed_ms,cancel_to_return_ms");
        for control in [false, true] {
            for trial in 0..12 {
                for arm in [trial % 2, 1 - trial % 2] {
                    let candidate = arm == 1 && !control;
                    let cancelled = AtomicBool::new(false);
                    let (notify, elapsed, error) = std::thread::scope(|scope| {
                        let start = Instant::now();
                        let flag = &cancelled;
                        let signal = scope.spawn(move || {
                            std::thread::sleep(Duration::from_millis(50));
                            let notified = start.elapsed();
                            flag.store(true, Ordering::Relaxed);
                            notified
                        });
                        let error = if candidate {
                            begin_scan_write(&db, &cancelled).unwrap_err()
                        } else {
                            // Previous publication path: SQLite waits for the full
                            // caller budget before the scan sees the cancel flag.
                            rusqlite::Transaction::new_unchecked(
                                &db,
                                TransactionBehavior::Immediate,
                            )
                            .unwrap_err()
                            .into()
                        };
                        let elapsed = start.elapsed();
                        (signal.join().unwrap(), elapsed, error)
                    });
                    assert!(elapsed >= notify, "cancellation must occur before return");
                    if candidate {
                        assert!(error.to_string().contains("Music scan cancelled"));
                    } else {
                        assert_eq!(
                            error
                                .downcast_ref::<rusqlite::Error>()
                                .and_then(rusqlite::Error::sqlite_error_code),
                            Some(rusqlite::ErrorCode::DatabaseBusy)
                        );
                    }
                    assert!(db.is_autocommit() && !blocker.is_autocommit());
                    assert_eq!(busy_budget(&db).unwrap(), budget);
                    assert_eq!(
                        db.query_row("SELECT count(*) FROM witness", [], |r| r.get::<_, i64>(0))
                            .unwrap(),
                        1
                    );
                    println!(
                        "MUSIC_BUSY_PAIR {control},{trial},{},{arm},{:.6},{:.6}",
                        trial < 2,
                        elapsed.as_secs_f64() * 1000.,
                        (elapsed - notify).as_secs_f64() * 1000.
                    );
                }
            }
        }
        blocker.execute_batch("COMMIT").unwrap();
        assert_eq!(
            db.query_row("SELECT sum(id) FROM witness", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            3
        );
        let retry = begin_scan_write(&db, &AtomicBool::new(false)).unwrap();
        retry.execute("INSERT INTO witness VALUES(3)", []).unwrap();
        retry.commit().unwrap();
        assert_eq!(
            db.query_row("SELECT sum(id) FROM witness", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            6
        );
        drop(blocker);
        drop(db);
        std::fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    fn periodic_checkpoint_busy_refusal_does_not_erase_old_state_or_wait_budget() {
        let fixture =
            std::env::temp_dir().join(format!("jwm-music-periodic-budget-{}", std::process::id()));
        std::fs::create_dir(&fixture).unwrap();
        let root = fixture.join("music");
        std::fs::create_dir(&root).unwrap();
        let path = root.join("fixture.wav");
        std::fs::write(&path, b"synthetic indexed track").unwrap();
        let db = fixture.join("catalog.db");
        let mut library = Library::open(&db).unwrap();
        library.add_root(&root).unwrap();
        library
            .scan_with_probe(
                &root,
                &AtomicBool::new(false),
                || Ok(()),
                |path, _, _| {
                    Ok(Track {
                        path: path.to_string_lossy().into_owned(),
                        title: "Fixture".into(),
                        artist: String::new(),
                        album: String::new(),
                        duration_seconds: Some(5.),
                    })
                },
            )
            .unwrap();
        let id = library.enqueue(&path).unwrap();
        let session = library.open_queued_session(Some(id)).unwrap();
        let before = QueuePlayback {
            queue_id: id,
            session_epoch: session.session_epoch,
            position_us: 1_400_000,
            state: "Paused".into(),
        };
        assert!(library.save_queue_playback(&before).unwrap());
        let budget = Duration::from_millis(713);
        library.connection.busy_timeout(budget).unwrap();
        let blocker = Connection::open(&db).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        let next = QueuePlayback {
            position_us: 2_300_000,
            ..before.clone()
        };
        let error = library.try_save_queue_playback(&next).unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<rusqlite::Error>()
                .and_then(rusqlite::Error::sqlite_error_code),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        assert_eq!(busy_budget(&library.connection).unwrap(), budget);
        assert!(library.connection.is_autocommit());
        let (restored, restored_path, _) = library.restore_queue_playback().unwrap().unwrap();
        assert_eq!(restored_path, path);
        assert_eq!(
            (
                restored.queue_id,
                restored.session_epoch,
                restored.position_us,
                restored.state
            ),
            (
                before.queue_id,
                before.session_epoch,
                before.position_us,
                before.state.clone()
            )
        );
        blocker.execute_batch("ROLLBACK").unwrap();
        assert!(library.try_save_queue_playback(&next).unwrap());
        assert_eq!(busy_budget(&library.connection).unwrap(), budget);
        let (restored, restored_path, _) = library.restore_queue_playback().unwrap().unwrap();
        assert_eq!(restored_path, path);
        assert_eq!(
            (
                restored.queue_id,
                restored.session_epoch,
                restored.position_us,
                restored.state
            ),
            (
                next.queue_id,
                next.session_epoch,
                next.position_us,
                next.state.clone()
            )
        );
        drop(blocker);
        drop(library);
        std::fs::remove_dir_all(fixture).unwrap();
    }

    fn wave(path: &Path, title: &str) {
        assert!(
            Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=duration=0.2",
                    "-metadata",
                    &format!("title={title}"),
                    "-metadata",
                    "artist=JWM Test"
                ])
                .arg(path)
                .status()
                .unwrap()
                .success()
        );
    }
    #[test]
    fn search_snapshot_rejects_same_visible_rows_after_identity_commit() {
        let root =
            std::env::temp_dir().join(format!("jwm-music-search-snapshot-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let database = root.join("catalog.sqlite3");
        let mut reader = Library::open(&database).unwrap();
        let writer = Connection::open(&database).unwrap();
        writer
            .execute_batch(
                "INSERT INTO roots VALUES(1,'/music');
             INSERT INTO tracks VALUES(1,1,'/music/a.flac','old','Fixture','','',NULL);",
            )
            .unwrap();
        let first = reader
            .search_while_current_snapshot("Fixture", 50, || true)
            .unwrap()
            .unwrap();
        let repeat = reader
            .search_while_current_snapshot("Fixture ", 50, || true)
            .unwrap()
            .unwrap();
        assert!(first.revision.is_some());
        assert_eq!(first.revision, repeat.revision);
        assert_eq!(first.tracks, repeat.tracks);
        writer
            .execute("UPDATE tracks SET identity='replacement' WHERE id=1", [])
            .unwrap();
        let replacement = reader
            .search_while_current_snapshot("Fixture", 50, || true)
            .unwrap()
            .unwrap();
        assert!(replacement.revision.is_some());
        assert_ne!(first.revision, replacement.revision);
        assert_eq!(first.tracks, replacement.tracks);
        // A commit during the search must not create a stable proof, even when
        // its visible row is identical. The predicate runs before and after
        // this small query; changing on its final call races the revision check.
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        let path = database.clone();
        let raced = reader
            .search_while_current_snapshot("Fixture", 50, move || {
                if observed.fetch_add(1, Ordering::SeqCst) == 1 {
                    Connection::open(&path)
                        .unwrap()
                        .execute("UPDATE tracks SET identity='again' WHERE id=1", [])
                        .unwrap();
                }
                true
            })
            .unwrap()
            .unwrap();
        assert!(calls.load(Ordering::SeqCst) >= 2);
        assert_eq!(raced.revision, None);
        assert_eq!(raced.tracks, first.tracks);
        assert!(
            reader
                .search_while_current_snapshot("Fixture", 50, || false)
                .unwrap()
                .is_none()
        );
        reader.connection.execute_batch("BEGIN").unwrap();
        let transactional = reader
            .search_while_current_snapshot("Fixture", 50, || true)
            .unwrap()
            .unwrap();
        assert_eq!(transactional.revision, None);
        reader.connection.execute_batch("ROLLBACK").unwrap();
        drop(writer);
        drop(reader);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn search_trigger_upgrade_is_transactional_and_keeps_payload_and_identity() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        db.execute_batch(SCHEMA).unwrap();
        let guarded = search_update_trigger(&db).unwrap().unwrap();
        db.execute("DROP TRIGGER tracks_au", []).unwrap();
        db.execute(LEGACY_SEARCH_UPDATE_TRIGGER, []).unwrap();
        assert_eq!(
            search_update_trigger(&db).unwrap().as_deref(),
            Some(LEGACY_SEARCH_UPDATE_TRIGGER)
        );
        db.execute_batch(
            "INSERT INTO roots VALUES(1,'/music');
             INSERT INTO tracks VALUES(1,1,'/music/a','old','title','artist','album',2);
             INSERT INTO queue_items(track_id,identity) VALUES(1,'old');
             UPDATE queue_state SET cursor=last_insert_rowid();",
        )
        .unwrap();
        for commit in [false, true] {
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            upgrade_search_update_trigger(&tx).unwrap();
            assert_eq!(
                search_update_trigger(&tx).unwrap().as_deref(),
                Some(guarded.as_str())
            );
            tx.execute("UPDATE tracks SET identity='new',duration=3 WHERE id=1", [])
                .unwrap();
            tx.execute(
                "INSERT INTO search(search,rank) VALUES('integrity-check',1)",
                [],
            )
            .unwrap();
            let duration: f64 = tx.query_row(
                "SELECT t.duration FROM search JOIN tracks t ON t.id=search.rowid WHERE search MATCH 'title'",
                [],
                |row| row.get(0),
            ).unwrap();
            assert_eq!(duration, 3.);
            let unchanged: bool = tx.query_row(
                "SELECT t.identity=q.identity FROM tracks t JOIN queue_items q ON t.id=q.track_id",
                [],
                |row| row.get(0),
            ).unwrap();
            assert!(!unchanged);
            if commit {
                tx.commit().unwrap();
            } else {
                tx.rollback().unwrap();
                assert_eq!(
                    search_update_trigger(&db).unwrap().as_deref(),
                    Some(LEGACY_SEARCH_UPDATE_TRIGGER)
                );
                assert_eq!(
                    db.query_row("SELECT duration FROM tracks", [], |row| row
                        .get::<_, f64>(0))
                        .unwrap(),
                    2.
                );
            }
        }
        assert_eq!(
            search_update_trigger(&db).unwrap().as_deref(),
            Some(guarded.as_str())
        );
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        upgrade_search_update_trigger(&tx).unwrap();
        tx.execute("DELETE FROM queue_items", []).unwrap();
        tx.execute("UPDATE tracks SET id=5 WHERE id=1", []).unwrap();
        assert_eq!(
            tx.query_row(
                "SELECT rowid FROM search WHERE search MATCH 'title'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            5
        );
        tx.execute(
            "INSERT INTO search(search,rank) VALUES('integrity-check',1)",
            [],
        )
        .unwrap();
        tx.commit().unwrap();

        db.execute("DROP TRIGGER tracks_au", []).unwrap();
        let unknown =
            LEGACY_SEARCH_UPDATE_TRIGGER.replace("ON tracks BEGIN", "ON tracks WHEN 1 BEGIN");
        db.execute(&unknown, []).unwrap();
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        upgrade_search_update_trigger(&tx).unwrap();
        assert_eq!(
            search_update_trigger(&tx).unwrap().as_deref(),
            Some(unknown.as_str())
        );
        tx.rollback().unwrap();
    }

    #[test]
    fn legacy_search_trigger_upgrades_only_with_a_real_changed_scan_publication() {
        let fixture =
            std::env::temp_dir().join(format!("jwm-music-fts-upgrade-{}", std::process::id()));
        std::fs::create_dir(&fixture).unwrap();
        let music = fixture.join("music");
        std::fs::create_dir(&music).unwrap();
        let track = music.join("Stable.wav");
        std::fs::write(&track, b"old").unwrap();
        let db = fixture.join("test.db");
        let mut scanner = Library::open(&db).unwrap();
        scanner.add_root(&music).unwrap();
        let cancelled = AtomicBool::new(false);
        let extract = |path: &Path, file: &std::fs::File, _: &AtomicBool| -> Result<Track> {
            Ok(Track {
                path: path.to_string_lossy().into_owned(),
                title: "Stable title".into(),
                artist: "Artist".into(),
                album: "Album".into(),
                duration_seconds: Some(file.metadata()?.len() as f64),
            })
        };
        scanner
            .scan_with_probe(&music, &cancelled, || Ok(()), extract)
            .unwrap();
        // Model a database from the previous release, not an unrecognized trigger.
        scanner
            .connection
            .execute("DROP TRIGGER tracks_au", [])
            .unwrap();
        scanner
            .connection
            .execute(LEGACY_SEARCH_UPDATE_TRIGGER, [])
            .unwrap();
        let mut reader = Library::open(&db).unwrap();
        let saved = reader.enqueue(&track).unwrap();
        assert_eq!(
            search_update_trigger(&reader.connection)
                .unwrap()
                .as_deref(),
            Some(LEGACY_SEARCH_UPDATE_TRIGGER)
        );
        let first = reader.search("Stable", 10).unwrap();
        assert_eq!(first[0].duration_seconds, Some(3.));
        // Exercise the exact cache fence even on a tiny fast fixture.
        let revision = reader.search_revision().unwrap();
        reader.search_cache.borrow_mut().at(revision);
        reader
            .search_cache
            .borrow_mut()
            .remember("\"Stable\"".into(), 10, &first);
        let summary = scanner
            .scan_with_probe(
                &music,
                &cancelled,
                || Ok(()),
                |_, _, _| panic!("unchanged files must not be re-probed"),
            )
            .unwrap();
        assert_eq!((summary.unchanged, summary.indexed), (1, 0));
        assert_eq!(
            search_update_trigger(&reader.connection)
                .unwrap()
                .as_deref(),
            Some(LEGACY_SEARCH_UPDATE_TRIGGER)
        );
        std::fs::write(&track, b"new-size").unwrap();
        let summary = scanner
            .scan_with_probe(&music, &cancelled, || Ok(()), extract)
            .unwrap();
        assert_eq!(summary.indexed, 1);
        assert_eq!(
            search_update_trigger(&reader.connection)
                .unwrap()
                .as_deref(),
            Some(GUARDED_SEARCH_UPDATE_TRIGGER.trim_end_matches(';'))
        );
        assert_eq!(
            reader.search("Stable", 10).unwrap()[0].duration_seconds,
            Some(8.)
        );
        let queue = reader.queue().unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].id, saved);
        assert!(!queue[0].unchanged);
        scanner
            .connection
            .execute(
                "INSERT INTO search(search,rank) VALUES('integrity-check',1)",
                [],
            )
            .unwrap();
        drop(reader);
        drop(scanner);
        std::fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    fn no_change_add_remove_and_rejected_scan_preserve_the_other_queue() {
        let fixture = std::env::temp_dir().join(format!("jwm-music-noop-{}", std::process::id()));
        std::fs::create_dir(&fixture).unwrap();
        let music = fixture.join("music");
        std::fs::create_dir(&music).unwrap();
        let db = fixture.join("test.db");
        let mut scanner = Library::open(&db).unwrap();
        scanner.add_root(&music).unwrap();
        let cancelled = AtomicBool::new(false);
        let extract = |path: &Path, _: &std::fs::File, _: &AtomicBool| -> Result<Track> {
            Ok(Track {
                path: path.to_string_lossy().into_owned(),
                title: path.file_stem().unwrap().to_string_lossy().into_owned(),
                artist: String::new(),
                album: String::new(),
                duration_seconds: Some(20.0),
            })
        };
        let counts = |s: ScanSummary| (s.unchanged, s.indexed, s.removed, s.rejected);
        let must_not_extract = |_: &Path, _: &std::fs::File, _: &AtomicBool| -> Result<Track> {
            panic!("unchanged tracks must not be extracted")
        };
        assert_eq!(
            counts(
                scanner
                    .scan_with_probe(&music, &cancelled, || Ok(()), must_not_extract)
                    .unwrap()
            ),
            (0, 0, 0, 0)
        );
        let stays = music.join("Stays.wav");
        let removed = music.join("Removed.wav");
        std::fs::write(&stays, b"stable").unwrap();
        std::fs::write(&removed, b"removable").unwrap();
        assert_eq!(
            counts(
                scanner
                    .scan_with_probe(&music, &cancelled, || Ok(()), extract)
                    .unwrap()
            ),
            (0, 2, 0, 0)
        );

        let mut other = Library::open(&db).unwrap();
        other.connection.busy_timeout(Duration::ZERO).unwrap();
        let first = other.enqueue(&stays).unwrap();
        let second = other.enqueue(&stays).unwrap();
        let source = other.open_queued_session(Some(second)).unwrap();
        let playback = QueuePlayback {
            queue_id: second,
            session_epoch: source.session_epoch,
            position_us: 1_400_000,
            state: "Paused".into(),
        };
        assert_eq!(
            counts(
                scanner
                    .scan_with_probe(&music, &cancelled, || Ok(()), must_not_extract)
                    .unwrap()
            ),
            (2, 0, 0, 0)
        );
        std::fs::remove_file(&removed).unwrap();
        assert_eq!(
            counts(
                scanner
                    .scan_with_probe(&music, &cancelled, || Ok(()), must_not_extract)
                    .unwrap()
            ),
            (1, 0, 1, 0)
        );
        assert!(other.search("Removed", 10).unwrap().is_empty());

        let added = music.join("Added.wav");
        std::fs::write(&added, b"new").unwrap();
        assert_eq!(
            counts(
                scanner
                    .scan_with_probe(
                        &music,
                        &cancelled,
                        || Ok(()),
                        |path, file, cancel| {
                            assert_eq!(path, added);
                            assert!(other.search("Added", 10).unwrap().is_empty());
                            assert!(other.save_queue_playback(&playback).unwrap());
                            extract(path, file, cancel)
                        }
                    )
                    .unwrap()
            ),
            (1, 1, 0, 0)
        );
        assert_eq!(other.search("Added", 10).unwrap().len(), 1);

        std::fs::write(&added, b"new version that rejects extraction").unwrap();
        assert_eq!(
            counts(
                scanner
                    .scan_with_probe(
                        &music,
                        &cancelled,
                        || Ok(()),
                        |path, _, _| {
                            assert_eq!(path, added);
                            Err("fixture extractor refused new version".into())
                        }
                    )
                    .unwrap()
            ),
            (1, 0, 1, 1)
        );
        drop(other);
        let other = Library::open(&db).unwrap();
        assert!(other.search("Added", 10).unwrap().is_empty());
        let rows: Vec<_> = other
            .queue()
            .unwrap()
            .into_iter()
            .map(|row| (row.id, row.current, row.unchanged))
            .collect();
        assert_eq!(rows, [(first, false, true), (second, true, true)]);
        let (saved, path, pinned) = other.restore_queue_playback().unwrap().unwrap();
        assert_eq!(
            (saved.queue_id, saved.position_us, saved.state.as_str()),
            (second, 1_400_000, "Paused")
        );
        assert_eq!(path, stays);
        assert_eq!(
            identity(&pinned.metadata().unwrap()),
            identity(&source.file.metadata().unwrap())
        );
        drop(other);
        drop(scanner);
        std::fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    fn metadata_witness_comparison_matches_persisted_identity() {
        let fixture =
            std::env::temp_dir().join(format!("jwm-music-metadata-witness-{}", std::process::id()));
        std::fs::create_dir(&fixture).unwrap();
        let first = fixture.join("first");
        let second = fixture.join("second");
        std::fs::write(&first, b"abc").unwrap();
        std::fs::write(&second, b"abc").unwrap();
        let file = std::fs::File::open(&first).unwrap();
        let mut samples = vec![
            file.metadata().unwrap(),
            std::fs::symlink_metadata(&first).unwrap(),
            std::fs::metadata(&second).unwrap(),
            std::fs::metadata(&fixture).unwrap(),
        ];
        std::fs::write(&first, b"longer").unwrap();
        samples.push(file.metadata().unwrap());
        std::fs::rename(&first, fixture.join("renamed")).unwrap();
        std::fs::write(&first, b"longer").unwrap();
        samples.push(std::fs::metadata(&first).unwrap());
        samples.push(file.metadata().unwrap());
        std::os::unix::fs::symlink(&first, fixture.join("link")).unwrap();
        samples.push(std::fs::symlink_metadata(fixture.join("link")).unwrap());
        samples.push(std::fs::metadata(fixture.join("link")).unwrap());
        for a in &samples {
            for b in &samples {
                assert_eq!(same_identity(a, b), identity(a) == identity(b));
            }
        }
        std::fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    #[ignore = "paired scan metadata witnesses; run explicitly with a private fixture directory"]
    fn benchmark_scan_metadata_witnesses() {
        let fixture = PathBuf::from(std::env::var_os("JWM_MUSIC_SCAN_FIXTURE").unwrap());
        let root = fixture.join("music");
        let db = fixture.join(format!("scan-{}.sqlite", std::process::id()));
        let mut scanner = Library::open(&db).unwrap();
        scanner.add_root(&root).unwrap();
        let cancelled = AtomicBool::new(false);
        let extract = |path: &Path, _: &std::fs::File, _: &AtomicBool| -> Result<Track> {
            Ok(Track {
                path: path.to_str().unwrap().to_owned(),
                title: path.file_stem().unwrap().to_str().unwrap().to_owned(),
                artist: "paired".into(),
                album: "fixture".into(),
                duration_seconds: Some(1.0),
            })
        };
        let count = std::fs::read_dir(&root).unwrap().count();
        let initial = scanner
            .scan_with_probe(&root, &cancelled, || Ok(()), extract)
            .unwrap();
        assert_eq!(
            (initial.indexed, initial.unchanged, initial.removed),
            (count, 0, 0)
        );
        let before = scanner.search("", 200).unwrap();
        let queued = scanner.enqueue(&root.join("track-00000.wav")).unwrap();
        for sample in 0..8 {
            let start = Instant::now();
            let result = scanner
                .scan_with_probe(
                    &root,
                    &cancelled,
                    || Ok(()),
                    |_, _, _| panic!("unchanged data must not re-probe"),
                )
                .unwrap();
            let elapsed = start.elapsed().as_nanos();
            assert_eq!(
                (
                    result.indexed,
                    result.unchanged,
                    result.removed,
                    result.rejected
                ),
                (0, count, 0, 0)
            );
            assert_eq!(scanner.search("", 200).unwrap(), before);
            let queue = scanner.queue().unwrap();
            assert_eq!(queue.len(), 1);
            assert_eq!(queue[0].id, queued);
            assert!(queue[0].unchanged);
            println!("SCAN_WITNESS {sample} {count} {elapsed}");
        }
        scanner
            .connection
            .execute(
                "INSERT INTO search(search,rank) VALUES('integrity-check',1)",
                [],
            )
            .unwrap();
        drop(scanner);
        std::fs::remove_file(db).unwrap();
    }

    #[test]
    fn reused_staging_statements_keep_each_nested_track_and_retry_independent() {
        let fixture = std::env::temp_dir().join(format!(
            "jwm-music-staging-statements-{}",
            std::process::id()
        ));
        std::fs::create_dir(&fixture).unwrap();
        let root = fixture.join("music");
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(root.join("b")).unwrap();
        let first = root.join("a/first.wav");
        let second = root.join("b/second.wav");
        let third = root.join("b/third.wav");
        std::fs::write(&first, b"123").unwrap();
        std::fs::write(&second, b"12345").unwrap();
        std::fs::write(&third, b"1234567").unwrap();
        let mut scanner = Library::open(&fixture.join("test.db")).unwrap();
        scanner.add_root(&root).unwrap();
        let cancelled = AtomicBool::new(false);
        let extract = |path: &Path, file: &std::fs::File, _: &AtomicBool| -> Result<Track> {
            let stem = path.file_stem().unwrap().to_string_lossy();
            Ok(Track {
                path: path.to_string_lossy().into_owned(),
                title: format!("title-{stem}"),
                artist: format!("artist-{stem}"),
                album: format!("album-{stem}"),
                duration_seconds: (stem != "second").then_some(file.metadata()?.len() as f64),
            })
        };
        let summary = scanner
            .scan_with_probe(&root, &cancelled, || Ok(()), extract)
            .unwrap();
        assert_eq!((summary.indexed, summary.unchanged), (3, 0));
        let before = scanner.search("", 10).unwrap();
        assert_eq!(before.len(), 3);
        for (row, path) in before.iter().zip([&first, &second, &third]) {
            assert_eq!(
                *row,
                extract(path, &std::fs::File::open(path).unwrap(), &cancelled).unwrap()
            );
        }

        std::fs::write(&first, b"new longer first track").unwrap();
        std::fs::write(&third, b"another longer track").unwrap();
        let mut foreground = Library::open(&fixture.join("test.db")).unwrap();
        foreground.connection.busy_timeout(Duration::ZERO).unwrap();
        let mut probes = 0;
        assert!(
            scanner
                .scan_with_probe(
                    &root,
                    &cancelled,
                    || Ok(()),
                    |path, file, cancel| {
                        probes += 1;
                        if probes == 2 {
                            // A prior changed row has already been staged.
                            // A main-catalog queue write must still succeed.
                            foreground.enqueue(&second)?;
                            cancel.store(true, Ordering::Relaxed);
                        }
                        extract(path, file, cancel)
                    },
                )
                .is_err()
        );
        assert_eq!(probes, 2);
        assert_eq!(foreground.queue().unwrap().len(), 1);
        assert_eq!(
            scanner
                .connection
                .query_row("SELECT count(*) FROM scan_seen", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0,
        );
        assert_eq!(scanner.search("", 10).unwrap(), before);
        cancelled.store(false, Ordering::Relaxed);
        let summary = scanner
            .scan_with_probe(&root, &cancelled, || Ok(()), extract)
            .unwrap();
        assert_eq!(
            (summary.indexed, summary.unchanged, summary.removed),
            (2, 1, 0)
        );
        let after = scanner.search("", 10).unwrap();
        assert_eq!(after.len(), 3);
        for (row, path) in after.iter().zip([&first, &second, &third]) {
            let expected = extract(path, &std::fs::File::open(path).unwrap(), &cancelled).unwrap();
            assert_eq!(*row, expected);
            assert_eq!(scanner.search(&expected.title, 10).unwrap(), [expected]);
        }
        scanner
            .connection
            .execute(
                "INSERT INTO search(search,rank) VALUES('integrity-check',1)",
                [],
            )
            .unwrap();
        drop(scanner);
        std::fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    #[ignore = "paired 100K TEMP staging latency; run explicitly"]
    fn scan_temp_transaction_latency() {
        let fixture =
            std::env::temp_dir().join(format!("jwm-music-temp-stage-bench-{}", std::process::id()));
        std::fs::create_dir(&fixture).unwrap();
        let db = fixture.join("catalog.db");
        let c = Library::open(&db).unwrap();
        let mut writer = Library::open(&db).unwrap();
        writer.connection.busy_timeout(Duration::ZERO).unwrap();
        c.connection.execute_batch(
            "INSERT INTO roots VALUES(1,'/music');
             INSERT INTO tracks VALUES(1,1,'/music/queue.wav','queue','title','artist','album',NULL);
             CREATE TEMP TABLE scan_prior(path TEXT PRIMARY KEY, identity TEXT NOT NULL) WITHOUT ROWID;
             CREATE TEMP TABLE scan_seen(path TEXT PRIMARY KEY, identity TEXT NOT NULL,
                 title TEXT, artist TEXT, album TEXT, duration REAL);"
        ).unwrap();
        let fixture_rows: Vec<_> = (0..100_000u32)
            .map(|i| {
                // Relatively prime stride deliberately visits paths out of key order.
                let n = i * 7919 % 100_000;
                (format!("/music/{n:06} 歌曲.wav"), format!("identity-{n}"))
            })
            .collect();
        {
            let tx = c.connection.unchecked_transaction().unwrap();
            let mut insert = tx.prepare("INSERT INTO scan_prior VALUES(?1,?2)").unwrap();
            for (path, identity) in &fixture_rows {
                insert.execute(params![path, identity]).unwrap();
            }
            drop(insert);
            tx.commit().unwrap();
        }
        type Row = (
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<f64>,
        );
        let stage = |batched: bool, changed_stride: usize, writer: &mut Library| {
            c.connection.execute("DELETE FROM scan_seen", []).unwrap();
            let start = Instant::now();
            let tx = batched.then(|| c.connection.unchecked_transaction().unwrap());
            {
                let cx = tx.as_deref().unwrap_or(&c.connection);
                let mut prior = cx
                    .prepare("SELECT identity FROM scan_prior WHERE path=?1")
                    .unwrap();
                let mut unchanged = cx
                    .prepare("INSERT INTO scan_seen(path,identity) VALUES(?1,?2)")
                    .unwrap();
                let mut changed = cx.prepare("INSERT INTO scan_seen(path,identity,title,artist,album,duration) VALUES(?1,?2,?3,?4,?5,?6)").unwrap();
                for (i, (path, identity)) in fixture_rows.iter().enumerate() {
                    assert_eq!(
                        prior.query_row([path], |r| r.get::<_, String>(0)).unwrap(),
                        *identity
                    );
                    if changed_stride != 0 && i % changed_stride == 0 {
                        changed
                            .execute(params![
                                path,
                                "changed",
                                path,
                                "artist",
                                "album",
                                (i % 5 != 0).then_some(i as f64)
                            ])
                            .unwrap();
                    } else {
                        unchanged.execute(params![path, identity]).unwrap();
                    }
                    if i % 25_000 == 1 {
                        // Real concurrent-connection main writer after staging began.
                        writer
                            .connection
                            .execute(
                                "INSERT INTO queue_items(track_id,identity) VALUES(1,'queue')",
                                [],
                            )
                            .unwrap();
                    }
                }
            }
            if let Some(tx) = tx {
                tx.commit().unwrap();
            }
            let elapsed = start.elapsed().as_secs_f64() * 1000.;
            let mut query = c.connection.prepare("SELECT path,identity,title,artist,album,duration FROM scan_seen ORDER BY rowid").unwrap();
            let rows = query
                .query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<Row>>>()
                .unwrap();
            (elapsed, rows)
        };
        for stride in [0, 10, 1] {
            for trial in 0..12 {
                let reverse = trial % 2 != 0;
                let (first_ms, first) = stage(reverse, stride, &mut writer);
                let (second_ms, second) = stage(!reverse, stride, &mut writer);
                assert_eq!(first, second);
                assert_eq!(first.len(), fixture_rows.len());
                let (old, new) = if reverse {
                    (second_ms, first_ms)
                } else {
                    (first_ms, second_ms)
                };
                eprintln!("stage_pair,{stride},{trial},{old:.6},{new:.6}");
            }
        }
        let queue = c.queue().unwrap();
        assert_eq!(queue.len(), 288);
        assert!(queue.windows(2).all(|w| w[0].id + 1 == w[1].id));
        assert!(
            queue
                .iter()
                .all(|e| e.path == "/music/queue.wav" && e.unchanged && !e.current)
        );
        drop(writer);
        drop(c);
        std::fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    fn unchanged_scan_validates_without_waiting_for_a_queue_writer() {
        let fixture =
            std::env::temp_dir().join(format!("jwm-music-read-scan-{}", std::process::id()));
        std::fs::create_dir(&fixture).unwrap();
        let music = fixture.join("music");
        std::fs::create_dir(&music).unwrap();
        let db = fixture.join("catalog.db");
        let mut scanner = Library::open(&db).unwrap();
        scanner.add_root(&music).unwrap();
        let track = music.join("Stable.wav");
        std::fs::write(&track, b"synthetic stable").unwrap();
        let cancelled = AtomicBool::new(false);
        let extract = |path: &Path, _: &std::fs::File, _: &AtomicBool| -> Result<Track> {
            Ok(Track {
                path: path.to_string_lossy().into_owned(),
                title: "Stable".into(),
                artist: String::new(),
                album: String::new(),
                duration_seconds: Some(20.0),
            })
        };
        scanner
            .scan_with_probe(&music, &cancelled, || Ok(()), extract)
            .unwrap();
        let mut foreground = Library::open(&db).unwrap();
        let queue_id = foreground.enqueue(&track).unwrap();
        let opened = foreground.open_queued_session(Some(queue_id)).unwrap();
        let before = foreground.search("Stable", 10).unwrap();
        scanner.connection.busy_timeout(Duration::ZERO).unwrap();

        // Genuine second SQLite connection holding the main WAL writer.
        // Before the change the scanner's BEGIN IMMEDIATE fails with BUSY.
        let writer = foreground
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        writer.execute("INSERT INTO queue_items(track_id,identity) SELECT id,identity FROM tracks WHERE path=?1",
                       [track.to_str().unwrap()]).unwrap();
        let second_id = writer.last_insert_rowid();
        let summary = scanner
            .scan_with_probe(
                &music,
                &cancelled,
                || Ok(()),
                |_, _, _| panic!("unchanged track must not be re-extracted"),
            )
            .unwrap();
        assert_eq!(
            (summary.unchanged, summary.indexed, summary.removed),
            (1, 0, 0)
        );
        assert_eq!(scanner.search("Stable", 10).unwrap(), before);
        assert_eq!(scanner.queue().unwrap().len(), 1); // uncommitted queue item is invisible
        // A changed catalog cannot bypass the writer or publish partially.
        let added = music.join("New.wav");
        std::fs::write(&added, b"new").unwrap();
        let error = scanner
            .scan_with_probe(&music, &cancelled, || Ok(()), extract)
            .unwrap_err();
        assert!(matches!(
            error
                .downcast_ref::<rusqlite::Error>()
                .and_then(rusqlite::Error::sqlite_error_code),
            Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
        ));
        assert_eq!(scanner.search("", 10).unwrap(), before);
        writer.commit().unwrap();
        let rows = foreground.queue().unwrap();
        assert_eq!(
            rows.iter().map(|e| e.id).collect::<Vec<_>>(),
            [queue_id, second_id]
        );
        assert!(rows[0].current && !rows[1].current);
        assert!(
            foreground
                .save_queue_playback(&QueuePlayback {
                    queue_id,
                    session_epoch: opened.session_epoch,
                    position_us: 1_000_000,
                    state: "Paused".into(),
                })
                .unwrap()
        );
        let summary = scanner
            .scan_with_probe(&music, &cancelled, || Ok(()), extract)
            .unwrap();
        assert_eq!((summary.unchanged, summary.indexed), (1, 1));
        assert_eq!(foreground.search("", 10).unwrap().len(), 2);
        assert_eq!(
            foreground
                .queue()
                .unwrap()
                .iter()
                .map(|e| e.id)
                .collect::<Vec<_>>(),
            [queue_id, second_id]
        );
        assert_eq!(
            foreground
                .restore_queue_playback()
                .unwrap()
                .unwrap()
                .0
                .position_us,
            1_000_000
        );
        drop(opened);
        drop(foreground);
        drop(scanner);
        std::fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    #[ignore = "owned two-process ffprobe gate; run with isolated fixture PATH"]
    fn parallel_actual_probe_cancellation_keeps_foreground_queue() {
        let fixture =
            PathBuf::from(std::env::var_os("JWM_MUSIC_PARALLEL_FIXTURE").expect("owned fixture"));
        let music = fixture.join("music");
        let database = fixture.join("library.db");
        std::fs::create_dir(&music).unwrap();
        let one = music.join("one.wav");
        let two = music.join("two.wav");
        let keep = music.join("keep.wav");
        for path in [&one, &two, &keep] {
            wave(path, "before");
        }
        let cancelled = AtomicBool::new(false);
        let mut scanner = Library::open(&database).unwrap();
        scanner.add_root(&music).unwrap();
        scanner
            .scan_with_probe(
                &music,
                &cancelled,
                || Ok(()),
                |path, _, _| {
                    Ok(Track {
                        path: path.to_string_lossy().into_owned(),
                        title: "before".into(),
                        artist: "".into(),
                        album: "".into(),
                        duration_seconds: Some(1.),
                    })
                },
            )
            .unwrap();
        let original = scanner.search("", 50).unwrap();
        wave(&one, "changed one with larger metadata");
        wave(&two, "changed two with larger metadata");
        let mut foreground = Library::open(&database).unwrap();
        foreground.connection.busy_timeout(Duration::ZERO).unwrap();
        let (outcome, foreground_result) = std::thread::scope(|scope| {
            let control = scope.spawn(|| -> Result<(i64, i64, Vec<u32>)> {
                let outcome = (|| {
                    let start = Instant::now();
                    let markers = [fixture.join("ready-one.wav"), fixture.join("ready-two.wav")];
                    loop {
                        if markers.iter().all(|p| p.is_file()) {
                            break;
                        }
                        if start.elapsed() >= Duration::from_millis(2000) {
                            return Err("both pinned metadata children did not enter".into());
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    let pids = markers
                        .iter()
                        .map(|p| {
                            std::fs::read_to_string(p)?
                                .trim()
                                .parse::<u32>()
                                .map_err(Into::into)
                        })
                        .collect::<Result<Vec<_>>>()?;
                    assert_ne!(pids[0], pids[1]);
                    assert!(
                        pids.iter()
                            .all(|pid| PathBuf::from(format!("/proc/{pid}")).exists())
                    );
                    let id = foreground.enqueue(&keep)?;
                    let session = foreground.open_queued_session(Some(id))?;
                    assert!(foreground.save_queue_playback(&QueuePlayback {
                        queue_id: id,
                        session_epoch: session.session_epoch,
                        position_us: 125_000,
                        state: "Paused".into()
                    })?);
                    Ok((id, session.session_epoch, pids))
                })();
                cancelled.store(true, Ordering::SeqCst);
                outcome
            });
            let result = scanner.scan_with_extractor(
                &music,
                &cancelled,
                || Ok(()),
                ScanExtractor::Parallel(&probe, &mut || 2),
            );
            (result, control.join().unwrap())
        });
        let (id, epoch, pids) = foreground_result.unwrap();
        assert!(outcome.unwrap_err().to_string().contains("cancelled"));
        assert!(
            pids.iter()
                .all(|pid| !PathBuf::from(format!("/proc/{pid}")).exists()),
            "metadata children not reaped"
        );
        assert_eq!(scanner.search("", 50).unwrap(), original);
        let playback = scanner.restore_queue_playback().unwrap().unwrap().0;
        assert_eq!(
            (
                playback.queue_id,
                playback.session_epoch,
                playback.position_us,
                playback.state
            ),
            (id, epoch, 125_000, "Paused".into())
        );
        assert_eq!(scanner.queue().unwrap().len(), 1);
    }

    #[test]
    fn bounded_parallel_probes_keep_visit_order_and_join_before_publication() {
        use std::sync::Barrier;
        use std::sync::atomic::AtomicUsize;
        let fixture =
            std::env::temp_dir().join(format!("jwm-music-parallel-order-{}", std::process::id()));
        let music = fixture.join("music");
        std::fs::create_dir_all(&music).unwrap();
        for name in ["one.wav", "two.wav", "three.wav"] {
            wave(&music.join(name), name);
        }
        let ordered = |lib: &Library| -> Vec<(i64, String, String)> {
            let mut query = lib
                .connection
                .prepare("SELECT id,path,title FROM tracks ORDER BY id")
                .unwrap();
            query
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let mut serial = Library::open(&fixture.join("serial.db")).unwrap();
        let mut parallel = Library::open(&fixture.join("parallel.db")).unwrap();
        serial.add_root(&music).unwrap();
        parallel.add_root(&music).unwrap();
        let cancelled = AtomicBool::new(false);
        let extract = |path: &Path, _: &std::fs::File, _: &AtomicBool| -> Result<Track> {
            Ok(Track {
                path: path.to_string_lossy().into_owned(),
                title: path.file_name().unwrap().to_string_lossy().into_owned(),
                artist: "fixture".into(),
                album: "".into(),
                duration_seconds: Some(1.),
            })
        };
        serial
            .scan_with_probe(&music, &cancelled, || Ok(()), extract)
            .unwrap();
        let expected = ordered(&serial);
        let first = PathBuf::from(&expected[0].1);
        let calls = AtomicUsize::new(0);
        let live = AtomicUsize::new(0);
        let maximum = AtomicUsize::new(0);
        let barrier = Barrier::new(2);
        let parallel_probe =
            |path: &Path, file: &std::fs::File, cancelled: &AtomicBool| -> Result<Track> {
                let index = calls.fetch_add(1, Ordering::SeqCst);
                let active = live.fetch_add(1, Ordering::SeqCst) + 1;
                maximum.fetch_max(active, Ordering::SeqCst);
                if index < 2 {
                    barrier.wait();
                    if path == first {
                        std::thread::sleep(Duration::from_millis(15));
                    }
                }
                let track = extract(path, file, cancelled);
                live.fetch_sub(1, Ordering::SeqCst);
                track
            };
        let result = parallel
            .scan_with_extractor(
                &music,
                &cancelled,
                || Ok(()),
                ScanExtractor::Parallel(&parallel_probe, &mut || 2),
            )
            .unwrap();
        assert_eq!(result.indexed, 3);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(maximum.load(Ordering::SeqCst), 2);
        assert_eq!(live.load(Ordering::SeqCst), 0);
        assert_eq!(ordered(&parallel), expected);
        drop(parallel);
        drop(serial);
        std::fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    fn bounded_parallel_cancel_and_replaced_path_preserve_catalog_and_queue() {
        use std::sync::Barrier;
        use std::sync::atomic::AtomicUsize;
        let fixture =
            std::env::temp_dir().join(format!("jwm-music-parallel-fail-{}", std::process::id()));
        let music = fixture.join("music");
        std::fs::create_dir_all(&music).unwrap();
        let one = music.join("one.wav");
        let two = music.join("two.wav");
        wave(&one, "one");
        wave(&two, "two");
        let mut library = Library::open(&fixture.join("library.db")).unwrap();
        library.add_root(&music).unwrap();
        let cancelled = AtomicBool::new(false);
        let extract = |path: &Path, _: &std::fs::File, _: &AtomicBool| -> Result<Track> {
            Ok(Track {
                path: path.to_string_lossy().into_owned(),
                title: path.file_name().unwrap().to_string_lossy().into_owned(),
                artist: "fixture".into(),
                album: "".into(),
                duration_seconds: Some(1.),
            })
        };
        library
            .scan_with_probe(&music, &cancelled, || Ok(()), extract)
            .unwrap();
        library.enqueue(&one).unwrap();
        let old = library.search("", 50).unwrap();
        let old_queue = serde_json::to_value(library.queue().unwrap()).unwrap();
        for replace in [false, true] {
            // Force both original entries down the changed-file path.
            wave(&one, "new one with different byte count");
            wave(&two, "new two with different byte count");
            cancelled.store(false, Ordering::SeqCst);
            let barrier = Barrier::new(2);
            let finished = AtomicUsize::new(0);
            let parallel_probe =
                |path: &Path, file: &std::fs::File, cancelled: &AtomicBool| -> Result<Track> {
                    barrier.wait();
                    if path == one {
                        if replace {
                            let staged = fixture.join("replacement.wav");
                            wave(&staged, "replace");
                            std::fs::rename(staged, &one).unwrap();
                        } else {
                            cancelled.store(true, Ordering::SeqCst);
                        }
                    }
                    let result = extract(path, file, cancelled);
                    finished.fetch_add(1, Ordering::SeqCst);
                    result
                };
            let error = library
                .scan_with_extractor(
                    &music,
                    &cancelled,
                    || Ok(()),
                    ScanExtractor::Parallel(&parallel_probe, &mut || 2),
                )
                .unwrap_err();
            assert!(
                error.to_string().contains(if replace {
                    "changed during metadata extraction"
                } else {
                    "cancelled"
                }),
                "{error}"
            );
            assert_eq!(finished.load(Ordering::SeqCst), 2);
            assert_eq!(library.search("", 50).unwrap(), old);
            assert_eq!(
                serde_json::to_value(library.queue().unwrap()).unwrap(),
                old_queue
            );
        }
        drop(library);
        std::fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    fn scan_probes_without_blocking_queue_writes_and_publishes_only_at_end() {
        let fixture = std::env::temp_dir().join(format!("jwm-music-staged-{}", std::process::id()));
        std::fs::create_dir(&fixture).unwrap();
        let music = fixture.join("music");
        std::fs::create_dir(&music).unwrap();
        let database = fixture.join("library.sqlite3");
        let mut scanner = Library::open(&database).unwrap();
        scanner.add_root(&music).unwrap();
        let existing = music.join("existing.wav");
        wave(&existing, "Before Scan");
        let cancel = AtomicBool::new(false);
        scanner.scan(&music, &cancel).unwrap();
        let next = music.join("next.wav");
        wave(&next, "After Publish");
        let mut foreground = Library::open(&database).unwrap();
        foreground.connection.busy_timeout(Duration::ZERO).unwrap();

        let report = scanner
            .scan_with_probe(
                &music,
                &cancel,
                || Ok(()),
                |path, file, cancelled| {
                    assert_eq!(path, next);
                    // Failure here is deterministic on the old implementation:
                    // the scanner is synchronously holding the main writer lock.
                    foreground
                        .enqueue(&existing)
                        .expect("queue write while probing");
                    assert_eq!(foreground.search("", 10).unwrap().len(), 1);
                    assert!(foreground.search("After Publish", 10).unwrap().is_empty());
                    probe(path, file, cancelled)
                },
            )
            .unwrap();
        assert_eq!((report.unchanged, report.indexed), (1, 1));
        assert_eq!(foreground.queue().unwrap().len(), 1);
        assert_eq!(foreground.search("After Publish", 10).unwrap().len(), 1);

        let candidate = music.join("candidate.wav");
        wave(&candidate, "Competing Catalog");
        let error = scanner
            .scan_with_probe(
                &music,
                &cancel,
                || Ok(()),
                |path, file, cancelled| {
                    let staged = probe(path, file, cancelled)?;
                    assert_eq!(foreground.scan(&music, cancelled)?.indexed, 1);
                    Ok(staged)
                },
            )
            .unwrap_err();
        assert!(error.to_string().contains("catalog changed"), "{error}");
        assert_eq!(foreground.search("Competing Catalog", 10).unwrap().len(), 1);
        assert_eq!(foreground.queue().unwrap().len(), 1);

        let orphan = music.join("unpublished.wav");
        wave(&orphan, "No Partial Result");
        let error = scanner
            .scan_with_probe(
                &music,
                &cancel,
                || Ok(()),
                |path, file, cancelled| {
                    let staged = probe(path, file, cancelled)?;
                    // Another catalog writer wins, not just an unrelated queue edit.
                    foreground.remove_root(&music).unwrap();
                    Ok(staged)
                },
            )
            .unwrap_err();
        assert!(error.to_string().contains("catalog changed"), "{error}");
        assert!(foreground.search("", 10).unwrap().is_empty());
        assert!(foreground.queue().unwrap().is_empty());
        drop(foreground);
        drop(scanner);
        std::fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    fn incremental_metadata_reopen_delete_scope_and_concurrent_read() {
        let root = std::env::temp_dir().join(format!("jwm-music-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let music = root.join("music");
        std::fs::create_dir_all(&music).unwrap();
        let database = root.join("library.sqlite3");
        let mut library = Library::open(&database).unwrap();
        let cancelled = AtomicBool::new(false);
        assert!(library.scan(&music, &cancelled).is_err());
        library.add_root(&music).unwrap();
        assert!(library.add_root(&root).is_err());
        let track = music.join("first.wav");
        wave(&track, "First Song");
        let outside = root.join("outside.wav");
        wave(&outside, "Private Outside");
        std::os::unix::fs::symlink(&outside, music.join("link.wav")).unwrap();
        std::fs::write(music.join("broken.wav"), b"invalid audio bytes").unwrap();
        let summary = library.scan(&music, &cancelled).unwrap();
        assert_eq!(summary.rejected, 1);
        assert_eq!(summary.diagnostics.len(), 1);
        assert_eq!(summary.indexed, 1);
        assert!(library.open_track(&track).is_ok());
        assert_eq!(library.search("JWM", 50).unwrap().len(), 1);
        assert!(library.search("Outside", 50).unwrap().is_empty());
        assert_eq!(library.scan(&music, &cancelled).unwrap().unchanged, 1);
        drop(library);
        let mut library = Library::open(&database).unwrap();
        assert_eq!(library.search("First", 50).unwrap()[0].title, "First Song");
        let reader = Library::open(&database).unwrap();
        wave(&track, "Changed Song");
        assert!(library.open_track(&track).is_err());
        let concurrent = Library::open(&database).unwrap();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let ready = std::sync::Arc::new(std::sync::Barrier::new(2));
        let thread_stop = stop.clone();
        let thread_ready = ready.clone();
        let background = std::thread::spawn(move || {
            thread_ready.wait();
            let mut reads = 0;
            while !thread_stop.load(Ordering::Relaxed) {
                let tracks = concurrent.search("JWM", 10).unwrap();
                assert_eq!(tracks.len(), 1);
                assert!(["First Song", "Changed Song"].contains(&tracks[0].title.as_str()));
                reads += 1;
            }
            reads
        });
        ready.wait();
        assert_eq!(library.scan(&music, &cancelled).unwrap().indexed, 1);
        stop.store(true, Ordering::Relaxed);
        assert!(background.join().unwrap() > 0);
        assert_eq!(reader.search("First", 50).unwrap()[0].title, "Changed Song");
        assert_eq!(reader.search("Changed", 50).unwrap().len(), 1);
        cancelled.store(true, Ordering::Relaxed);
        assert!(library.scan(&music, &cancelled).is_err());
        assert_eq!(reader.search("Changed", 50).unwrap().len(), 1);
        cancelled.store(false, Ordering::Relaxed);
        std::fs::remove_file(&track).unwrap();
        assert_eq!(library.scan(&music, &cancelled).unwrap().removed, 1);
        assert!(reader.search("", 50).unwrap().is_empty());
        std::fs::remove_dir_all(&music).unwrap();
        assert!(library.remove_root(&music).unwrap());
        assert!(library.roots().unwrap().is_empty());
        drop(reader);
        drop(library);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;
    #[test]
    fn durable_order_cursor_duplicates_and_identity_scope_are_preserved() {
        let root = std::env::temp_dir().join(format!("jwm-music-queue-{}", std::process::id()));
        let music = root.join("music");
        std::fs::create_dir_all(&music).unwrap();
        let path = music.join("one.wav");
        assert!(
            Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "anullsrc=r=44100:cl=mono",
                    "-t",
                    "0.1"
                ])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let db = root.join("library.sqlite3");
        // Open an actual version-one catalog to exercise nondestructive migration.
        let old = Connection::open(&db).unwrap();
        old.execute_batch(
            SCHEMA
                .split("CREATE TABLE IF NOT EXISTS queue_items")
                .next()
                .unwrap(),
        )
        .unwrap();
        old.execute_batch("PRAGMA user_version=1;").unwrap();
        old.execute(
            "INSERT INTO roots(path) VALUES(?1)",
            [music.to_str().unwrap()],
        )
        .unwrap();
        let root_id = old.last_insert_rowid();
        old.execute("INSERT INTO tracks(root_id,path,identity,title,artist,album,duration) VALUES(?1,?2,?3,'Existing title','','',0.1)",params![root_id,path.to_str().unwrap(),identity(&std::fs::metadata(&path).unwrap())]).unwrap();
        drop(old);
        let mut library = Library::open(&db).unwrap();
        assert_eq!(library.search("Existing", 10).unwrap().len(), 1);
        library.add_root(&music).unwrap();
        library.scan(&music, &AtomicBool::new(false)).unwrap();
        let first = library.enqueue(&path).unwrap();
        let second = library.enqueue(&path).unwrap();
        assert_eq!(library.next_queued(first).unwrap(), Some(second));
        assert_eq!(library.previous_queued(second).unwrap(), Some(first));
        assert_eq!(library.previous_queued(first).unwrap(), None);
        assert!(library.queued_available(second));
        let (id, _, file) = library.open_queued(Some(second)).unwrap();
        assert_eq!(id, second);
        drop(file);
        drop(library);
        let mut library = Library::open(&db).unwrap();
        let queue = library.queue().unwrap();
        assert_eq!(queue.len(), 2);
        assert_eq!(queue[0].id, first);
        assert!(queue[1].current);
        assert_eq!(library.open_queued(None).unwrap().0, second);
        let mut saved = QueuePlayback {
            queue_id: second,
            session_epoch: library
                .connection
                .query_row("SELECT epoch FROM queue_session", [], |row| row.get(0))
                .unwrap(),
            position_us: 80_000,
            state: "Paused".into(),
        };
        assert!(library.save_queue_playback(&saved).unwrap());
        assert!(
            !library
                .save_queue_playback(&QueuePlayback {
                    queue_id: first,
                    ..saved.clone()
                })
                .unwrap()
        );
        // Old application A updates the cursor even when replaying the same row.
        assert_eq!(
            library
                .connection
                .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                .unwrap(),
            2
        );
        library
            .connection
            .execute(
                "UPDATE queue_state SET cursor=?1 WHERE singleton=1",
                [second],
            )
            .unwrap();
        assert!(library.restore_queue_playback().unwrap().is_none());
        assert!(!library.save_queue_playback(&saved).unwrap());
        saved.session_epoch = library
            .connection
            .query_row("SELECT epoch FROM queue_session", [], |row| row.get(0))
            .unwrap();
        assert!(library.save_queue_playback(&saved).unwrap());
        // Adopt a development version-four catalog without losing its checkpoint.
        library.connection.execute_batch("DROP TRIGGER jwm_music_playback_cursor;DROP TABLE jwm_music_extensions;PRAGMA user_version=4;").unwrap();
        drop(library);
        let library = Library::open(&db).unwrap();
        assert_eq!(
            library
                .connection
                .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            library
                .restore_queue_playback()
                .unwrap()
                .unwrap()
                .0
                .position_us,
            80_000
        );
        // Version-three catalogs have playback data but no session epoch.
        library.connection.execute_batch("DROP TRIGGER jwm_music_playback_cursor;DROP TABLE jwm_music_extensions;ALTER TABLE queue_playback DROP COLUMN session_epoch;DROP TABLE queue_session;PRAGMA user_version=3;").unwrap();
        drop(library);
        let mut library = Library::open(&db).unwrap();
        let (restored, _, _) = library.restore_queue_playback().unwrap().unwrap();
        saved.session_epoch = restored.session_epoch;
        assert_eq!(restored.position_us, 80_000);
        assert_eq!(restored.state, "Paused");
        assert_eq!(restored.queue_id, second);
        assert!(
            library
                .save_queue_playback(&QueuePlayback {
                    state: "Stopped".into(),
                    ..saved.clone()
                })
                .unwrap()
        );
        assert_eq!(
            library
                .restore_queue_playback()
                .unwrap()
                .unwrap()
                .0
                .position_us,
            0
        );
        assert!(library.save_queue_playback(&saved).unwrap());
        let replay = library.open_queued_session(Some(second)).unwrap();
        assert!(!library.save_queue_playback(&saved).unwrap());
        assert!(library.restore_queue_playback().unwrap().is_none());
        saved.session_epoch = replay.session_epoch;
        assert!(library.save_queue_playback(&saved).unwrap());
        let mut added = Vec::new();
        for _ in 2..512 {
            added.push(library.enqueue(&path).unwrap());
        }
        assert_eq!(library.queue().unwrap().len(), 512);
        assert!(library.enqueue(&path).is_err());
        for id in added {
            library.remove_queued(id).unwrap();
        }
        let replacement = music.join("replacement.wav");
        std::fs::copy(&path, &replacement).unwrap();
        std::fs::rename(replacement, &path).unwrap();
        assert!(library.open_queued(Some(first)).is_err());
        assert!(!library.queued_available(second));
        assert!(library.restore_queue_playback().is_err());
        library.scan(&music, &AtomicBool::new(false)).unwrap();
        assert!(!library.queue().unwrap()[0].unchanged);
        assert!(library.open_queued(Some(first)).is_err());
        assert!(library.enqueue(&root.join("outside.wav")).is_err());
        library.remove_queued(first).unwrap();
        assert_eq!(library.queue().unwrap().len(), 1);
        library.remove_root(&music).unwrap();
        assert!(library.queue().unwrap().is_empty());
        assert!(library.open_queued(None).is_err());
        assert!(library.restore_queue_playback().unwrap().is_none());
        drop(library);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod initialization_tests {
    use super::*;

    fn has_root_index(connection: &Connection) -> bool {
        connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name='tracks_by_root' AND tbl_name='tracks')",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    #[test]
    fn fresh_catalog_index_does_not_rebuild_populated_legacy_catalogs() {
        let root =
            std::env::temp_dir().join(format!("jwm-music-root-index-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        for version in [0, 1, 2] {
            let database = root.join(format!("legacy-{version}.sqlite3"));
            // Simulate a catalog written before the index existed, including
            // version zero databases with an already populated tracks table.
            let library = Library::open(&database).unwrap();
            assert!(has_root_index(&library.connection));
            library
                .connection
                .execute_batch(
                    "DROP INDEX tracks_by_root;
                     INSERT INTO roots VALUES(1,'/music');
                     INSERT INTO tracks VALUES(1,1,'/music/一.flac','old','title','','',NULL);
                     INSERT INTO queue_items(track_id,identity) VALUES(1,'old');",
                )
                .unwrap();
            library
                .connection
                .pragma_update(None, "user_version", version)
                .unwrap();
            drop(library);
            let library = Library::open(&database).unwrap();
            assert!(!has_root_index(&library.connection));
            assert_eq!(library.search("title", 10).unwrap().len(), 1);
            assert_eq!(library.queue().unwrap().len(), 1);
        }
        let database = root.join("fresh.sqlite3");
        let library = Library::open(&database).unwrap();
        assert!(has_root_index(&library.connection));
        let column: String = library
            .connection
            .query_row(
                "SELECT name FROM pragma_index_info('tracks_by_root')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(column, "root_id");
        drop(library);
        assert!(has_root_index(
            &Library::open(&database).unwrap().connection
        ));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn two_workers_can_initialize_the_same_fresh_wal_library() {
        let root = std::env::temp_dir().join(format!("jwm-music-init-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        for cycle in 0..12 {
            let database = root.join(format!("{cycle}.sqlite3"));
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let jobs: Vec<_> = (0..2)
                .map(|_| {
                    let database = database.clone();
                    let barrier = barrier.clone();
                    std::thread::spawn(move || {
                        barrier.wait();
                        let library = Library::open(&database).unwrap();
                        assert!(library.roots().unwrap().is_empty());
                        assert!(library.queue().unwrap().is_empty());
                        assert!(has_root_index(&library.connection));
                    })
                })
                .collect();
            for job in jobs {
                job.join().unwrap();
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod search_performance;

#[cfg(test)]
mod publication_comparison_probe {
    use super::*;
    const OLD: &str = "SELECT EXISTS(SELECT path,identity FROM tracks WHERE root_id=?1
        EXCEPT SELECT path,identity FROM scan_prior) OR EXISTS(
        SELECT path,identity FROM scan_prior EXCEPT SELECT path,identity FROM tracks WHERE root_id=?1)";
    fn changed(db: &Connection, sql: &str) -> bool {
        db.query_row(sql, [1], |r| r.get(0)).unwrap()
    }
    #[test]
    fn indexed_catalog_equality_preserves_conflict_detection() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(SCHEMA).unwrap();
        c.execute_batch(
            "INSERT INTO roots VALUES(1,'/music'),(2,'/other');
             INSERT INTO tracks VALUES(1,1,'/music/一.flac','old-a','a','','',NULL),
              (2,1,'/music/二.flac','old-b','b','','',NULL),
              (3,2,'/other/一.flac','other','c','','',NULL);
             CREATE TEMP TABLE scan_prior(path TEXT PRIMARY KEY, identity TEXT NOT NULL);
             INSERT INTO scan_prior SELECT path,identity FROM tracks WHERE root_id=1;",
        )
        .unwrap();
        for (edit, expected) in [
            ("SELECT 1", false),
            ("UPDATE tracks SET identity='new-a' WHERE id=1", true),
            ("UPDATE tracks SET path='/music/new.flac' WHERE id=1", true),
            ("DELETE FROM tracks WHERE id=2", true),
            (
                "INSERT INTO tracks VALUES(4,1,'/music/new.flac','new','d','','',NULL)",
                true,
            ),
            ("UPDATE tracks SET root_id=2 WHERE id=2", true),
            ("UPDATE tracks SET identity='changed' WHERE id=3", false),
        ] {
            c.execute_batch("SAVEPOINT compare").unwrap();
            c.execute_batch(edit).unwrap();
            assert_eq!(changed(&c, OLD), expected, "{edit}");
            assert_eq!(scan_catalog_changed(&c, 1).unwrap(), expected, "{edit}");
            c.execute_batch("ROLLBACK TO compare; RELEASE compare")
                .unwrap();
        }
    }

    #[test]
    fn rowid_proof_preserves_original_path_identity_equality() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(SCHEMA).unwrap();
        c.execute_batch(
            "CREATE INDEX tracks_by_root ON tracks(root_id);
             INSERT INTO roots VALUES(1,'/music'),(2,'/other');
             INSERT INTO tracks VALUES(1,1,'/music/一.flac','old-a','a','','',NULL),
              (2,1,'/music/二.flac','old-b','b','','',NULL),
              (3,2,'/other/一.flac','other','c','','',NULL);
             CREATE TEMP TABLE scan_prior(track_id INTEGER PRIMARY KEY,path TEXT NOT NULL UNIQUE,identity TEXT NOT NULL);
             INSERT INTO scan_prior SELECT id,path,identity FROM tracks WHERE root_id=1;"
        ).unwrap();
        for (edit, expected) in [
            ("SELECT 1", false),
            ("UPDATE tracks SET identity='new-a' WHERE id=1", true),
            ("UPDATE tracks SET path='/music/new.flac' WHERE id=1", true),
            ("DELETE FROM tracks WHERE id=2", true),
            (
                "INSERT INTO tracks VALUES(4,1,'/music/new.flac','new','d','','',NULL)",
                true,
            ),
            ("UPDATE tracks SET root_id=2 WHERE id=2", true),
            (
                "UPDATE tracks SET root_id=2 WHERE id=2; UPDATE tracks SET root_id=1 WHERE id=3",
                true,
            ),
            ("UPDATE tracks SET id=4 WHERE id=1", false),
            (
                "UPDATE tracks SET id=4 WHERE id=1; UPDATE tracks SET id=1 WHERE id=2; UPDATE tracks SET id=2 WHERE id=4",
                false,
            ),
            ("UPDATE tracks SET id=4,identity='other' WHERE id=1", true),
            (
                "UPDATE tracks SET id=4 WHERE id=1; UPDATE tracks SET identity='other' WHERE id=2",
                true,
            ),
            (
                "UPDATE tracks SET id=4 WHERE id=2; UPDATE tracks SET identity='other' WHERE id=1",
                true,
            ),
            ("UPDATE tracks SET title='metadata only' WHERE id=1", false),
            ("UPDATE tracks SET identity='changed' WHERE id=3", false),
        ] {
            c.execute_batch("SAVEPOINT compare").unwrap();
            c.execute_batch(edit).unwrap();
            assert_eq!(changed(&c, OLD), expected, "{edit}");
            assert_eq!(scan_catalog_changed(&c, 1).unwrap(), expected, "{edit}");
            assert_eq!(
                scan_catalog_changed_by_id(&c, 1).unwrap(),
                expected,
                "{edit}"
            );
            c.execute_batch("ROLLBACK TO compare; RELEASE compare")
                .unwrap();
        }
    }

    #[test]
    #[ignore = "100K WAL queue latency during unchanged catalog validation; run explicitly"]
    fn unchanged_scan_queue_latency() {
        let fixture =
            std::env::temp_dir().join(format!("jwm-music-read-scan-bench-{}", std::process::id()));
        std::fs::create_dir(&fixture).unwrap();
        let db = fixture.join("catalog.db");
        let mut scanner = Library::open(&db).unwrap();
        scanner.connection.execute_batch("INSERT INTO roots VALUES(1,'/music');
            CREATE TEMP TABLE scan_prior(path TEXT PRIMARY KEY, identity TEXT NOT NULL);
            WITH RECURSIVE i(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM i WHERE n<100000)
            INSERT INTO tracks(id,root_id,path,identity,title,artist,album)
              SELECT n,1,printf('/music/%06d 歌曲.flac',n),printf('identity-%06d',n),'title','artist','album' FROM i;
            INSERT INTO scan_prior SELECT path,identity FROM tracks WHERE root_id=1;").unwrap();
        let mut samples = [Vec::new(), Vec::new()];
        let mut validation = [Vec::new(), Vec::new()];
        let mut previous_id = 0;
        for trial in 0..24 {
            for v in [trial % 2, 1 - trial % 2] {
                let mut foreground = Library::open(&db).unwrap();
                foreground
                    .connection
                    .busy_timeout(Duration::from_secs(2))
                    .unwrap();
                let behavior = if v == 0 {
                    TransactionBehavior::Immediate
                } else {
                    TransactionBehavior::Deferred
                };
                let scan = scanner
                    .connection
                    .transaction_with_behavior(behavior)
                    .unwrap();
                let id: i64 = scan
                    .query_row("SELECT id FROM roots WHERE path='/music'", [], |r| r.get(0))
                    .unwrap();
                assert_eq!(id, 1);
                let (start_tx, start_rx) = std::sync::mpsc::sync_channel(0);
                let (elapsed, id, validation_elapsed) = std::thread::scope(|scope| {
                    let writer = scope.spawn(move || {
                        start_tx.send(()).unwrap();
                        let started = Instant::now();
                        let tx = foreground.connection.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
                        tx.execute("INSERT INTO queue_items(track_id,identity) SELECT id,identity FROM tracks WHERE id=1", []).unwrap();
                        let id = tx.last_insert_rowid();
                        tx.commit().unwrap();
                        (started.elapsed().as_secs_f64() * 1000., id)
                    });
                    start_rx.recv().unwrap();
                    let started = Instant::now();
                    assert!(!scan_catalog_changed(&scan, 1).unwrap());
                    scan.commit().unwrap();
                    let validation_elapsed = started.elapsed().as_secs_f64() * 1000.;
                    let (elapsed, id) = writer.join().unwrap();
                    (elapsed, id, validation_elapsed)
                });
                assert!(id > previous_id);
                previous_id = id;
                if trial >= 4 {
                    samples[v].push(elapsed);
                    validation[v].push(validation_elapsed);
                }
            }
        }
        let rows = scanner.queue().unwrap();
        assert_eq!(rows.len(), 48);
        assert!(
            rows.iter()
                .all(|e| e.unchanged && !e.current && e.path == "/music/000001 歌曲.flac")
        );
        assert!(rows.windows(2).all(|pair| pair[0].id + 1 == pair[1].id));
        for (name, values) in [
            ("queue_write", &mut samples),
            ("validation", &mut validation),
        ] {
            for v in values.iter_mut() {
                v.sort_by(f64::total_cmp);
            }
            eprintln!(
                "{name} P50 {:.3} -> {:.3}ms, P95 {:.3} -> {:.3}ms",
                values[0][9], values[1][9], values[0][18], values[1][18]
            );
        }
        drop(scanner);
        std::fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    #[ignore = "100K Music scan publication timing; run explicitly"]
    fn main_catalog_comparison() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(SCHEMA).unwrap();
        c.execute_batch("INSERT INTO roots VALUES(1,'/music'),(2,'/other');
            CREATE TEMP TABLE scan_prior(path TEXT PRIMARY KEY, identity TEXT NOT NULL);
            WITH RECURSIVE i(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM i WHERE n<100000)
            INSERT INTO tracks(id,root_id,path,identity,title,artist,album)
            SELECT n,1,printf('/music/%06d 歌曲.flac',n),printf('identity-%06d',n),'title','artist','album' FROM i;
            INSERT INTO tracks VALUES(100001,2,'/other/one.flac','same','title','artist','album',NULL);
            INSERT INTO scan_prior SELECT path,identity FROM tracks WHERE root_id=1;").unwrap();
        assert!(!changed(&c, OLD));
        assert!(!scan_catalog_changed(&c, 1).unwrap());
        for update in [
            "UPDATE tracks SET identity='replacement' WHERE id=99999",
            "UPDATE tracks SET path='/music/new.flac' WHERE id=1",
            "DELETE FROM tracks WHERE id=1",
            "INSERT INTO tracks VALUES(100002,1,'/music/extra.flac','extra','title','artist','album',NULL)",
            "UPDATE tracks SET root_id=2 WHERE id=1",
        ] {
            c.execute_batch("SAVEPOINT mutation").unwrap();
            c.execute_batch(update).unwrap();
            assert!(changed(&c, OLD), "{update}");
            assert!(scan_catalog_changed(&c, 1).unwrap(), "{update}");
            c.execute_batch("ROLLBACK TO mutation; RELEASE mutation")
                .unwrap();
        }
        c.execute_batch("UPDATE tracks SET identity='unrelated root' WHERE id=100001")
            .unwrap();
        let mut times = [vec![], vec![]];
        for i in 0..24 {
            for k in [i % 2, 1 - i % 2] {
                // Start the same production lock mode; only time the comparison.
                c.execute_batch("BEGIN IMMEDIATE").unwrap();
                let start = Instant::now();
                assert!(!if k == 0 {
                    changed(&c, OLD)
                } else {
                    scan_catalog_changed(&c, 1).unwrap()
                });
                if i >= 4 {
                    times[k].push(start.elapsed().as_secs_f64() * 1000.);
                }
                c.execute_batch("ROLLBACK").unwrap();
            }
        }
        for v in &mut times {
            v.sort_by(f64::total_cmp);
        }
        eprintln!(
            "equal 100K root; EXCEPT/indexed ms p50,p95 {:?}",
            times.map(|v| ((v[9] + v[10]) / 2., v[18]))
        );
    }
}

#[cfg(test)]
mod scan_identity_pair {
    use super::*;

    #[test]
    #[ignore = "owned 30K file Music scan AB/AA; run explicitly"]
    fn scan_identity_pair() {
        let base = PathBuf::from(std::env::var_os("JWM_SCAN_PAIR_FIXTURE").unwrap());
        assert_eq!(
            std::fs::read(base.join(".jwm-scan-benchmark")).unwrap(),
            b"owned synthetic scan fixture\n"
        );
        let count = std::env::var("JWM_SCAN_PAIR_COUNT")
            .map(|value| value.parse::<usize>().unwrap())
            .unwrap_or(30_000);
        assert!([30_000, 100_000].contains(&count));
        let root = base.join("music");
        let mut lib = Library::open(&base.join("catalog.db")).unwrap();
        lib.add_root(&root).unwrap();
        let cancelled = AtomicBool::new(false);
        let extract = |path: &Path, _: &std::fs::File, _: &AtomicBool| -> Result<Track> {
            Ok(Track {
                path: path.to_string_lossy().into_owned(),
                title: path.file_stem().unwrap().to_string_lossy().into_owned(),
                artist: "artist".into(),
                album: "album".into(),
                duration_seconds: Some(60.0),
            })
        };
        let initial = lib
            .scan_with_probe(&root, &cancelled, || Ok(()), extract)
            .unwrap();
        assert_eq!(initial.indexed + initial.unchanged, count);
        type Row = (
            i64,
            i64,
            String,
            String,
            String,
            String,
            String,
            Option<f64>,
        );
        let rows = |c: &Connection| {
            let mut q = c.prepare("SELECT id,root_id,path,identity,title,artist,album,duration FROM tracks ORDER BY id").unwrap();
            q.query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<Row>>>()
            .unwrap()
        };
        let before = rows(&lib.connection);
        assert_eq!(before.len(), count);
        if lib.queue().unwrap().is_empty() {
            let id = lib.enqueue(Path::new(&before[0].2)).unwrap();
            let source = lib.open_queued_session(Some(id)).unwrap();
            assert!(
                lib.save_queue_playback(&QueuePlayback {
                    queue_id: id,
                    session_epoch: source.session_epoch,
                    position_us: 1_400_000,
                    state: "Paused".into()
                })
                .unwrap()
            );
        }
        let queue = serde_json::to_string(&lib.queue().unwrap()).unwrap();
        let state = |c: &Connection| -> (i64, i64, i64, String) {
            c.query_row("SELECT queue_id,session_epoch,position_us,state FROM queue_playback WHERE singleton=1", [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap()
        };
        let checkpoint = state(&lib.connection);
        let started = Instant::now();
        let summary = lib
            .scan_with_probe(
                &root,
                &cancelled,
                || Ok(()),
                |_, _, _| panic!("unchanged source unexpectedly re-probed"),
            )
            .unwrap();
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(
            (
                summary.visited,
                summary.unchanged,
                summary.indexed,
                summary.removed,
                summary.rejected
            ),
            (count, count, 0, 0, 0)
        );
        assert_eq!(rows(&lib.connection), before);
        assert_eq!(serde_json::to_string(&lib.queue().unwrap()).unwrap(), queue);
        assert_eq!(state(&lib.connection), checkpoint);
        lib.connection
            .execute(
                "INSERT INTO search(search,rank) VALUES('integrity-check',1)",
                [],
            )
            .unwrap();
        let page = |name: &str| {
            lib.connection
                .query_row(&format!("PRAGMA temp.{name}"), [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap()
        };
        let occupied = (page("page_count") - page("freelist_count")) * page("page_size");
        println!("SCAN_TEMP_OCCUPIED,{count},{occupied}");
        println!("SCAN_IDENTITY_PAIR,{ms:.6}");
    }
}

#[cfg(test)]
mod rowid_lock_pair {
    use super::*;

    fn conflict_before(db: &Connection) -> bool {
        let proof: Option<bool> = db.query_row(
                "SELECT CASE
                    WHEN (SELECT count(*) FROM tracks WHERE root_id=?1) != (SELECT count(*) FROM scan_prior) THEN 1
                    WHEN EXISTS(SELECT 1 FROM tracks t LEFT JOIN scan_prior p ON p.track_id=t.id
                      WHERE t.root_id=?1 AND (p.path IS NULL OR p.path != t.path OR p.identity != t.identity))
                    THEN NULL ELSE 0 END",
                [1], |row| row.get(0),
            ).unwrap();
        proof.unwrap_or_else(|| scan_catalog_changed(db, 1).unwrap())
    }

    fn seed_conflict_pair(root: &Path, shuffled: bool) -> Library {
        let path = root.join(format!("{shuffled}.db"));
        let mut library = Library::open(&path).unwrap();
        let c = &mut library.connection;
        c.execute_batch("INSERT INTO roots VALUES(1,'/music'),(2,'/other')")
            .unwrap();
        let path_expr = if shuffled { "n*7919%1000000" } else { "n" };
        c.execute(&format!(
                "WITH RECURSIVE i(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM i WHERE n<200000)
                 INSERT INTO tracks(id,root_id,path,identity,title,artist,album,duration)
                 SELECT n,CASE WHEN n<=100000 THEN 1 ELSE 2 END,printf('/music/%07d 歌曲.wav',{path_expr}),printf('identity-%d',n),'title','artist','album',60.0 FROM i"), []).unwrap();
        c.execute_batch("CREATE TEMP TABLE scan_prior(track_id INTEGER PRIMARY KEY,path TEXT NOT NULL UNIQUE,identity TEXT NOT NULL);
                INSERT INTO scan_prior SELECT id,path,identity FROM tracks WHERE root_id=1;
                INSERT INTO queue_items(track_id,identity) SELECT id,identity FROM tracks WHERE id=200000;
                UPDATE queue_state SET cursor=last_insert_rowid() WHERE singleton=1;
                INSERT INTO queue_playback(singleton,queue_id,session_epoch,position_us,state)
                SELECT 1,cursor,epoch,1400000,'Paused' FROM queue_state CROSS JOIN queue_session").unwrap();
        library
    }

    #[test]
    #[ignore = "thread CPU control from owned conflict fixture"]
    fn rowid_conflict_cpu_control() {
        fn cpu_ms() -> f64 {
            let mut ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            assert_eq!(
                unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) },
                0
            );
            ts.tv_sec as f64 * 1000. + ts.tv_nsec as f64 / 1e6
        }
        let root = PathBuf::from(std::env::var_os("JWM_ROWID_CONFLICT_FIXTURE").unwrap());
        assert!(std::fs::read_dir(&root).unwrap().next().is_none());
        for shuffled in [false, true] {
            let mut library = seed_conflict_pair(&root, shuffled);
            let c = &mut library.connection;
            for (case, edit, restore, expected) in [
                ("same", "SELECT 1", "SELECT 1", false),
                (
                    "rekey",
                    "UPDATE tracks SET id=200001 WHERE id=1",
                    "UPDATE tracks SET id=1 WHERE id=200001",
                    false,
                ),
                (
                    "late",
                    "UPDATE tracks SET identity='changed' WHERE id=100000",
                    "UPDATE tracks SET identity='identity-100000' WHERE id=100000",
                    true,
                ),
            ] {
                c.execute_batch(edit).unwrap();
                for trial in 0..24 {
                    for aa in [trial % 2 != 0, trial % 2 == 0] {
                        for slot in [trial % 2, 1 - trial % 2] {
                            let proposed = slot == 1 && !aa;
                            let tx = c.transaction().unwrap();
                            let start = Instant::now();
                            let cpu = cpu_ms();
                            let result = if proposed {
                                scan_catalog_changed_by_id(&tx, 1).unwrap()
                            } else {
                                conflict_before(&tx)
                            };
                            let cost = cpu_ms() - cpu;
                            let elapsed = start.elapsed().as_secs_f64() * 1000.;
                            assert_eq!(result, expected);
                            tx.rollback().unwrap();
                            println!(
                                "CONFLICT_CPU,{shuffled},{case},{aa},{trial},{slot},{cost:.6},{elapsed:.6}"
                            );
                        }
                    }
                }
                c.execute_batch(restore).unwrap();
            }
        }
    }

    #[test]
    #[ignore = "100K exact conflict validation under a witnessed WAL writer lock"]
    fn rowid_conflict_pair() {
        let root = PathBuf::from(std::env::var_os("JWM_ROWID_CONFLICT_FIXTURE").unwrap());
        assert!(std::fs::read_dir(&root).unwrap().next().is_none());
        for shuffled in [false, true] {
            let path = root.join(format!("{shuffled}.db"));
            let mut library = seed_conflict_pair(&root, shuffled);
            let c = &mut library.connection;
            let checkpoint = |db: &Connection| -> (i64, i64, i64, String) {
                db.query_row("SELECT queue_id,session_epoch,position_us,state FROM queue_playback WHERE singleton=1",[],|r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap()
            };
            let initial = checkpoint(c);
            let mut prior = initial.0;
            for (case, edit, restore, expected) in [
                ("same", "SELECT 1", "SELECT 1", false),
                (
                    "early",
                    "UPDATE tracks SET identity='changed' WHERE id=1",
                    "UPDATE tracks SET identity='identity-1' WHERE id=1",
                    true,
                ),
                (
                    "mid",
                    "UPDATE tracks SET identity='changed' WHERE id=50000",
                    "UPDATE tracks SET identity='identity-50000' WHERE id=50000",
                    true,
                ),
                (
                    "late",
                    "UPDATE tracks SET identity='changed' WHERE id=100000",
                    "UPDATE tracks SET identity='identity-100000' WHERE id=100000",
                    true,
                ),
                (
                    "rekey",
                    "UPDATE tracks SET id=200001 WHERE id=1",
                    "UPDATE tracks SET id=1 WHERE id=200001",
                    false,
                ),
            ] {
                c.execute_batch(edit).unwrap();
                assert_eq!(conflict_before(c), expected);
                assert_eq!(scan_catalog_changed(c, 1).unwrap(), expected);
                assert_eq!(scan_catalog_changed_by_id(c, 1).unwrap(), expected);
                for trial in 0..if case == "same" { 24 } else { 8 } {
                    for aa in [trial % 2 != 0, trial % 2 == 0] {
                        for slot in [trial % 2, 1 - trial % 2] {
                            let proposed = slot == 1 && !aa;
                            let mut writer = Library::open(&path).unwrap();
                            writer.connection.busy_timeout(Duration::ZERO).unwrap();
                            let tx = c
                                .transaction_with_behavior(TransactionBehavior::Immediate)
                                .unwrap();
                            let held = writer
                                .connection
                                .transaction_with_behavior(TransactionBehavior::Immediate);
                            assert!(held.err().is_some_and(|e| e.sqlite_error_code()
                                == Some(rusqlite::ErrorCode::DatabaseBusy)));
                            writer
                                .connection
                                .busy_timeout(Duration::from_secs(5))
                                .unwrap();
                            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(0);
                            let (id, writer_ms, validation_ms) = std::thread::scope(|scope| {
                                let worker=scope.spawn(move || {
                                    let start=Instant::now();
                                    ready_tx.send(()).unwrap();
                                    let next=writer.connection.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
                                    next.execute("INSERT INTO queue_items(track_id,identity) SELECT id,identity FROM tracks WHERE id=200000",[]).unwrap();
                                    let id=next.last_insert_rowid();
                                    next.commit().unwrap();
                                    (id,start.elapsed().as_secs_f64()*1000.)
                                });
                                ready_rx.recv().unwrap();
                                let start = Instant::now();
                                assert_eq!(
                                    if proposed {
                                        scan_catalog_changed_by_id(&tx, 1).unwrap()
                                    } else {
                                        conflict_before(&tx)
                                    },
                                    expected
                                );
                                let elapsed = start.elapsed().as_secs_f64() * 1000.;
                                tx.rollback().unwrap();
                                let (id, writer_ms) = worker.join().unwrap();
                                (id, writer_ms, elapsed)
                            });
                            assert_eq!(id, prior + 1);
                            prior = id;
                            assert_eq!(checkpoint(c), initial);
                            println!(
                                "CONFLICT_PAIR,{shuffled},{case},{aa},{trial},{slot},{validation_ms:.6},{writer_ms:.6}"
                            );
                        }
                    }
                }
                c.execute_batch(restore).unwrap();
                assert!(!conflict_before(c));
            }
            let queue = library.queue().unwrap();
            assert_eq!(queue.len(), 225);
            assert!(queue.iter().all(|item| item.unchanged));
            assert_eq!(queue.iter().filter(|item| item.current).count(), 1);
            library
                .connection
                .execute(
                    "INSERT INTO search(search,rank) VALUES('integrity-check',1)",
                    [],
                )
                .unwrap();
        }
    }

    #[test]
    #[ignore = "100K track real WAL writer contention; run explicitly"]
    fn rowid_lock_pair() {
        let base = PathBuf::from(std::env::var_os("JWM_ROWID_LOCK_FIXTURE").unwrap());
        assert!(
            std::fs::read_dir(&base).unwrap().next().is_none(),
            "use an empty owned directory for this benchmark"
        );
        for shuffled in [false, true] {
            let db = base.join(if shuffled {
                "shuffled.db"
            } else {
                "ordered.db"
            });
            let mut scanner = Library::open(&db).unwrap();
            scanner
                .connection
                .execute_batch("INSERT INTO roots VALUES(1,'/music'),(2,'/other')")
                .unwrap();
            let insert = if shuffled {
                "WITH RECURSIVE i(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM i WHERE n<200000)
                 INSERT INTO tracks(id,root_id,path,identity,title,artist,album,duration)
                 SELECT n,CASE WHEN n<=100000 THEN 1 ELSE 2 END,printf('/music/%07d 歌曲.wav',n*7919%1000000),printf('identity-%d',n),'title','artist','album',60.0 FROM i"
            } else {
                "WITH RECURSIVE i(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM i WHERE n<200000)
                 INSERT INTO tracks(id,root_id,path,identity,title,artist,album,duration)
                 SELECT n,CASE WHEN n<=100000 THEN 1 ELSE 2 END,printf('/music/%07d 歌曲.wav',n),printf('identity-%d',n),'title','artist','album',60.0 FROM i"
            };
            scanner.connection.execute(insert, []).unwrap();
            scanner.connection.execute_batch("INSERT INTO queue_items(track_id,identity) SELECT id,identity FROM tracks WHERE id=200000; UPDATE queue_state SET cursor=last_insert_rowid() WHERE singleton=1; INSERT INTO queue_playback(singleton,queue_id,session_epoch,position_us,state)
                SELECT 1,cursor,epoch,1400000,'Paused' FROM queue_state CROSS JOIN queue_session").unwrap();
            let checkpoint = |db: &Connection| -> (i64, i64, i64, String) {
                db.query_row("SELECT queue_id,session_epoch,position_us,state FROM queue_playback WHERE singleton=1",[],|r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap()
            };
            let initial_checkpoint = checkpoint(&scanner.connection);
            let mut prior_id = initial_checkpoint.0;
            let stage = |db: &Connection, proposed: bool| {
                db.execute_batch("DROP TABLE IF EXISTS temp.scan_prior")
                    .unwrap();
                let started = Instant::now();
                if proposed {
                    db.execute_batch("CREATE TEMP TABLE scan_prior(track_id INTEGER PRIMARY KEY,path TEXT NOT NULL UNIQUE,identity TEXT NOT NULL); INSERT INTO scan_prior SELECT id,path,identity FROM tracks WHERE root_id=1").unwrap();
                } else {
                    db.execute_batch("CREATE TEMP TABLE scan_prior(path TEXT PRIMARY KEY,identity TEXT NOT NULL) WITHOUT ROWID; INSERT INTO scan_prior SELECT path,identity FROM tracks WHERE root_id=1").unwrap();
                }
                started.elapsed().as_secs_f64() * 1000.0
            };
            for trial in 0..8 {
                for aa in [trial % 2 != 0, trial % 2 == 0] {
                    for slot in [trial % 2, 1 - trial % 2] {
                        let proposed = slot == 1 && !aa;
                        let stage_ms = stage(&scanner.connection, proposed);
                        let pages: i64 = scanner
                            .connection
                            .query_row("PRAGMA temp.page_count", [], |r| r.get(0))
                            .unwrap();
                        let free: i64 = scanner
                            .connection
                            .query_row("PRAGMA temp.freelist_count", [], |r| r.get(0))
                            .unwrap();
                        let page_size: i64 = scanner
                            .connection
                            .query_row("PRAGMA temp.page_size", [], |r| r.get(0))
                            .unwrap();
                        let temp_bytes = (pages - free) * page_size;
                        let mut writer = Library::open(&db).unwrap();
                        writer.connection.busy_timeout(Duration::ZERO).unwrap();
                        let tx = scanner
                            .connection
                            .transaction_with_behavior(TransactionBehavior::Immediate)
                            .unwrap();
                        let held = writer
                            .connection
                            .transaction_with_behavior(TransactionBehavior::Immediate);
                        assert!(
                            held.err().is_some_and(|e| e.sqlite_error_code()
                                == Some(rusqlite::ErrorCode::DatabaseBusy))
                        );
                        writer
                            .connection
                            .busy_timeout(Duration::from_secs(5))
                            .unwrap();
                        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(0);
                        let (writer_ms, id, validation_ms, publish_ms) = std::thread::scope(
                            |scope| {
                                let worker=scope.spawn(move ||{
                                ready_tx.send(()).unwrap();
                                let start=Instant::now();
                                let next=writer.connection.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
                                next.execute("INSERT INTO queue_items(track_id,identity) SELECT id,identity FROM tracks WHERE id=200000",[]).unwrap();
                                let id=next.last_insert_rowid();
                                next.commit().unwrap();
                                (start.elapsed().as_secs_f64()*1000.0,id)
                            });
                                ready_rx.recv().unwrap();
                                let start = Instant::now();
                                assert!(!if proposed {
                                    scan_catalog_changed_by_id(&tx, 1).unwrap()
                                } else {
                                    scan_catalog_changed(&tx, 1).unwrap()
                                });
                                let validation_ms = start.elapsed().as_secs_f64() * 1000.0;
                                tx.execute("UPDATE tracks SET duration=duration+1 WHERE id=1", [])
                                    .unwrap();
                                tx.commit().unwrap();
                                let publish_ms = start.elapsed().as_secs_f64() * 1000.0;
                                let (writer_ms, id) = worker.join().unwrap();
                                (writer_ms, id, validation_ms, publish_ms)
                            },
                        );
                        assert_eq!(id, prior_id + 1);
                        prior_id = id;
                        assert_eq!(checkpoint(&scanner.connection), initial_checkpoint);
                        println!(
                            "ROWID_LOCK,{shuffled},{aa},{trial},{slot},{stage_ms:.6},{validation_ms:.6},{publish_ms:.6},{writer_ms:.6},{temp_bytes}"
                        );
                    }
                }
            }
            let queue = scanner.queue().unwrap();
            assert_eq!(queue.len(), 33);
            assert!(queue.iter().all(|item| item.unchanged));
            assert_eq!(queue.iter().filter(|item| item.current).count(), 1);
            assert_eq!(checkpoint(&scanner.connection), initial_checkpoint);
            scanner
                .connection
                .execute(
                    "INSERT INTO search(search,rank) VALUES('integrity-check',1)",
                    [],
                )
                .unwrap();
        }
    }
}

#[cfg(test)]
mod prior_index_build {
    use super::*;

    fn before(db: &Connection, root_id: i64) -> rusqlite::Result<usize> {
        db.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS scan_prior(track_id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, identity TEXT NOT NULL);
             CREATE TEMP TABLE IF NOT EXISTS scan_seen(path TEXT PRIMARY KEY, identity TEXT NOT NULL,
                 title TEXT, artist TEXT, album TEXT, duration REAL);
             DELETE FROM scan_prior;
             DELETE FROM scan_seen;",
        )?;
        db.execute(
            "INSERT INTO scan_prior(track_id,path,identity) SELECT id,path,identity FROM tracks WHERE root_id=?1",
            [root_id],
        )
    }

    fn populate(db: &Connection, count: usize, order: &str) {
        db.execute_batch("INSERT INTO roots VALUES(1,'/music'),(2,'/other')")
            .unwrap();
        let path = match order {
            "random" => "n*491567%1000003",
            "reverse" => "2000000-n",
            _ => "n",
        };
        db.execute(&format!(
            "WITH RECURSIVE i(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM i WHERE n<?1)
             INSERT INTO tracks(id,root_id,path,identity,title,artist,album,duration)
             SELECT n,1,printf('/music/%010d 歌曲.wav',{path}),printf('1:%d:4096:1700000000:0:1700000000:0',n),
             'title','artist','album',60.0 FROM i"), [count as i64]).unwrap();
        db.execute("INSERT INTO tracks(root_id,path,identity,title,artist,album,duration) VALUES(2,'/other/one.wav','independent','title','artist','album',60.0)",[]).unwrap();
    }

    fn exact(db: &Connection, count: usize) {
        assert_eq!(
            db.query_row("SELECT count(*) FROM scan_prior", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            count as i64
        );
        assert!(!scan_catalog_changed(db, 1).unwrap());
        assert!(!scan_catalog_changed_by_id(db, 1).unwrap());
        assert_eq!(db.query_row("SELECT COUNT(*) FROM tracks t LEFT JOIN scan_prior p ON p.track_id=t.id WHERE t.root_id=1 AND (p.path IS NULL OR p.path!=t.path OR p.identity!=t.identity)",[],|r|r.get::<_,i64>(0)).unwrap(),0);
        assert_eq!(
            db.query_row("SELECT count(*) FROM scan_seen", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn bulk_prior_index_preserves_lookup_and_repairs_interrupted_private_index() {
        for (count, order, expected) in [
            (128, "random", false),
            (4096, "ordered", false),
            (4096, "reverse", false),
            (4096, "random", true),
        ] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(SCHEMA).unwrap();
            db.execute_batch("CREATE INDEX IF NOT EXISTS tracks_by_root ON tracks(root_id)")
                .unwrap();
            populate(&db, count, order);
            assert_eq!(bulk_prior_index(&db, 1).unwrap(), expected);
            for _ in 0..2 {
                assert_eq!(stage_prior_snapshot(&db, 1).unwrap(), count);
                exact(&db, count);
                let (path, identity): (String, String) = db
                    .query_row("SELECT path,identity FROM tracks WHERE id=1", [], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })
                    .unwrap();
                assert_eq!(
                    db.query_row(
                        "SELECT identity FROM scan_prior WHERE path=?1",
                        [&path],
                        |r| r.get::<_, String>(0)
                    )
                    .unwrap(),
                    identity
                );
                assert!(
                    db.execute(
                        "INSERT INTO scan_prior VALUES(99999999,?1,?2)",
                        params![path, identity]
                    )
                    .is_err()
                );
                db.execute(
                    "INSERT INTO scan_seen(path,identity) VALUES('extra','extra')",
                    [],
                )
                .unwrap();
            }
            // Simulate a cancelled bulk index creation before the next scan.
            db.execute_batch("DROP INDEX temp.scan_prior_path; DROP INDEX tracks_by_root;")
                .unwrap();
            assert!(!bulk_prior_index(&db, 1).unwrap());
            assert_eq!(stage_prior_snapshot(&db, 1).unwrap(), count);
            exact(&db, count);
            assert!(
                db.execute(
                    "INSERT INTO scan_prior SELECT 99999999,path,identity FROM tracks WHERE id=1",
                    []
                )
                .is_err()
            );
            db.execute("UPDATE tracks SET identity='different' WHERE id=1", [])
                .unwrap();
            assert!(scan_catalog_changed_by_id(&db, 1).unwrap());
        }
    }

    #[test]
    fn unordered_prior_real_rescan_keeps_queue_and_exact_removal() {
        let base = std::env::temp_dir().join(format!(
            "jwm-prior-rescan-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&base).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(base.clone());
        let root = base.join("music");
        std::fs::create_dir(&root).unwrap();
        let mut library = Library::open(&base.join("catalog.db")).unwrap();
        library.add_root(&root).unwrap();
        let root_id: i64 = library
            .connection
            .query_row("SELECT id FROM roots", [], |r| r.get(0))
            .unwrap();
        let mut paths = Vec::new();
        for i in 0..4200 {
            let path = root.join(format!("{:05}.wav", i * 2053 % 4201));
            std::fs::write(&path, b"synthetic").unwrap();
            let stamp = identity(&std::fs::metadata(&path).unwrap());
            library.connection.execute("INSERT INTO tracks(root_id,path,identity,title,artist,album,duration) VALUES(?1,?2,?3,'title','artist','album',60.0)",
                params![root_id,path.to_str().unwrap(),stamp]).unwrap();
            paths.push(path);
        }
        assert!(bulk_prior_index(&library.connection, root_id).unwrap());
        let queued = library.enqueue(&paths[0]).unwrap();
        let selected = library.open_queued_session(Some(queued)).unwrap();
        let checkpoint = QueuePlayback {
            queue_id: queued,
            session_epoch: selected.session_epoch,
            position_us: 1400000,
            state: "Paused".into(),
        };
        assert!(library.save_queue_playback(&checkpoint).unwrap());
        let cancelled = AtomicBool::new(false);
        let scan = library
            .scan_with_probe(
                &root,
                &cancelled,
                || Ok(()),
                |_, _, _| panic!("unchanged note probed"),
            )
            .unwrap();
        assert_eq!((scan.unchanged, scan.indexed, scan.removed), (4200, 0, 0));
        // An unrelated WAL writer owns the main lock throughout the TEMP
        // snapshot and its index build. The reader must see only committed
        // catalog fields; no wait or writer-lock upgrade is permitted.
        let mut writer = Library::open(&base.join("catalog.db")).unwrap();
        let tx = writer
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        tx.execute("UPDATE tracks SET identity='uncommitted' WHERE id=1", [])
            .unwrap();
        library.connection.busy_timeout(Duration::ZERO).unwrap();
        assert_eq!(
            stage_prior_snapshot(&library.connection, root_id).unwrap(),
            4200
        );
        assert!(!scan_catalog_changed_by_id(&library.connection, root_id).unwrap());
        tx.rollback().unwrap();
        library
            .connection
            .busy_timeout(Duration::from_secs(5))
            .unwrap();
        std::fs::remove_file(&paths[1]).unwrap();
        let scan = library
            .scan_with_probe(
                &root,
                &cancelled,
                || Ok(()),
                |_, _, _| panic!("unchanged note probed"),
            )
            .unwrap();
        assert_eq!((scan.unchanged, scan.indexed, scan.removed), (4199, 0, 1));
        let entries = library.queue().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, queued);
        assert!(entries[0].current && entries[0].unchanged);
        let (restored, path, _) = library.restore_queue_playback().unwrap().unwrap();
        assert_eq!(path, paths[0]);
        assert_eq!(restored.queue_id, checkpoint.queue_id);
        assert_eq!(restored.session_epoch, checkpoint.session_epoch);
        assert_eq!(restored.position_us, checkpoint.position_us);
        assert_eq!(restored.state, checkpoint.state);
        library
            .connection
            .execute(
                "INSERT INTO search(search,rank) VALUES('integrity-check',1)",
                [],
            )
            .unwrap();
    }

    #[test]
    #[ignore = "paired production prior snapshot build with actual SQLite WAL; use owned empty directory"]
    fn benchmark_prior_index_build() {
        let base = PathBuf::from(std::env::var_os("JWM_PRIOR_INDEX_FIXTURE").unwrap());
        assert!(std::fs::read_dir(&base).unwrap().next().is_none());
        for (count, order) in [
            (1000, "random"),
            (100000, "ordered"),
            (100000, "reverse"),
            (100000, "random"),
        ] {
            let path = base.join(format!("{count}-{order}.db"));
            let old = Library::open(&path).unwrap();
            populate(&old.connection, count, order);
            let new = Library::open(&path).unwrap();
            assert_eq!(
                bulk_prior_index(&new.connection, 1).unwrap(),
                count >= 4096 && order == "random"
            );
            let run = |candidate: bool| {
                let db = if candidate {
                    &new.connection
                } else {
                    &old.connection
                };
                let started = Instant::now();
                let n = if candidate {
                    stage_prior_snapshot(db, 1)
                } else {
                    before(db, 1)
                }
                .unwrap();
                let ms = started.elapsed().as_secs_f64() * 1000.;
                assert_eq!(n, count);
                exact(db, count);
                let pages: i64 = db
                    .query_row("PRAGMA temp.page_count", [], |r| r.get(0))
                    .unwrap();
                let free: i64 = db
                    .query_row("PRAGMA temp.freelist_count", [], |r| r.get(0))
                    .unwrap();
                let size: i64 = db
                    .query_row("PRAGMA temp.page_size", [], |r| r.get(0))
                    .unwrap();
                (ms, (pages - free) * size)
            };
            for pair in 0..24 {
                let control = pair % 4 >= 2;
                let (a, b) = if pair % 2 == 0 {
                    (run(false), run(!control))
                } else {
                    let b = run(!control);
                    (run(false), b)
                };
                println!(
                    "PRIOR_INDEX,{count},{order},{pair},{control},{:.6},{:.6},{},{}",
                    a.0, b.0, a.1, b.1
                );
            }
        }
    }
}

#[cfg(test)]
mod compact_seen_tests {
    use super::*;
    #[test]
    fn removal_admission_boundary_uses_exact_private_path_witnesses() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE tracks(id INTEGER PRIMARY KEY,root_id INTEGER NOT NULL,path TEXT NOT NULL UNIQUE,identity TEXT NOT NULL);
             CREATE INDEX tracks_by_root ON tracks(root_id);").unwrap();
        for i in 1i64..=4096 {
            c.execute(
                "INSERT INTO tracks VALUES(?1,1,?2,?3)",
                params![i, format!("/owned/{i:05}.wav"), format!("identity-{i}")],
            )
            .unwrap();
        }
        c.execute("INSERT INTO tracks VALUES(5000,2,'/other.wav','other')", [])
            .unwrap();
        for missing in [256usize, 257] {
            assert_eq!(stage_prior_snapshot(&c, 1).unwrap(), 4096);
            c.execute(
                "INSERT INTO scan_confirmed SELECT track_id FROM scan_prior WHERE track_id>?1",
                [i64::try_from(missing).unwrap()],
            )
            .unwrap();
            let sparse = stage_sparse_removals(&c, 4096, 4096 - missing).unwrap();
            assert_eq!(sparse, missing == 256);
            let paths = if sparse {
                let mut q = c
                    .prepare("SELECT path FROM scan_removed ORDER BY path")
                    .unwrap();
                q.query_map([], |r| r.get::<_, String>(0))
                    .unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .unwrap()
            } else {
                materialize_confirmed_paths(&c).unwrap();
                let mut q = c
                    .prepare("SELECT path FROM scan_keep_paths ORDER BY path")
                    .unwrap();
                q.query_map([], |r| r.get::<_, String>(0))
                    .unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .unwrap()
            };
            let expected = if sparse {
                1..=missing
            } else {
                missing + 1..=4096
            };
            assert_eq!(
                paths,
                expected
                    .map(|i| format!("/owned/{i:05}.wav"))
                    .collect::<Vec<_>>()
            );
            // The admission and materialization must never mutate the main catalog.
            assert_eq!(
                c.query_row("SELECT count(*) FROM tracks", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                4097
            );
        }
    }

    #[test]
    fn compact_seen_markers_remain_private_and_recover_broad_path_set() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE tracks(id INTEGER PRIMARY KEY,root_id INTEGER NOT NULL,path TEXT NOT NULL UNIQUE,identity TEXT NOT NULL);
             CREATE INDEX tracks_by_root ON tracks(root_id);").unwrap();
        for i in 1i64..=4200 {
            c.execute(
                "INSERT INTO tracks VALUES(?1,1,?2,?3)",
                params![i, format!("/owned/{i:05}.wav"), format!("identity-{i}")],
            )
            .unwrap();
        }
        c.execute("INSERT INTO tracks VALUES(5000,2,'/other.wav','other')", [])
            .unwrap();
        assert_eq!(stage_prior_snapshot(&c, 1).unwrap(), 4200);
        // Confirm both unchanged and successfully re-probed prior paths
        // using the same unique identity, irrespective of new metadata.
        for i in 17i64..=4200 {
            c.execute("INSERT INTO scan_confirmed VALUES(?1)", [i])
                .unwrap();
        }
        assert!(
            c.execute("INSERT INTO scan_confirmed VALUES(17)", [])
                .is_err()
        );
        c.execute("INSERT INTO scan_seen(path,identity,title,artist,album,duration) VALUES('/owned/00017.wav','new17','changed','artist','album',1.0),('/owned/new.wav','new','new','artist','album',2.0)",[]).unwrap();
        assert!(stage_sparse_removals(&c, 4200, 4184).unwrap());
        let removed: Vec<String> = c
            .prepare("SELECT path FROM scan_removed ORDER BY path")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            removed,
            (1..=16)
                .map(|i| format!("/owned/{i:05}.wav"))
                .collect::<Vec<_>>()
        );
        // Independent writer can change row IDs without changing the
        // original path/identity set. Delete must resolve current IDs.
        c.execute("UPDATE tracks SET id=id+10000 WHERE root_id=1", [])
            .unwrap();
        assert!(!scan_catalog_changed_by_id(&c, 1).unwrap());
        assert_eq!(delete_sparse_removals(&c, 1).unwrap(), 16);
        assert_eq!(
            c.query_row("SELECT count(*) FROM tracks WHERE root_id=2", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(stage_prior_snapshot(&c, 1).unwrap(), 4184);
        assert_eq!(
            c.query_row("SELECT count(*) FROM scan_confirmed", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        // Five hundred missing rows force the old broad writer path.
        c.execute(
            "INSERT INTO scan_confirmed SELECT track_id FROM scan_prior WHERE track_id>10516",
            [],
        )
        .unwrap();
        c.execute("INSERT INTO scan_seen(path,identity,title,artist,album,duration) VALUES('/owned/00517.wav','new517','changed','artist','album',1.0),('/new2.wav','new2','new','artist','album',2.0)",[]).unwrap();
        assert!(!stage_sparse_removals(&c, 4184, 3684).unwrap());
        materialize_confirmed_paths(&c).unwrap();
        let changed: Vec<(String, String)> = c
            .prepare("SELECT path,identity FROM scan_seen WHERE title IS NOT NULL ORDER BY rowid")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            changed,
            [
                ("/owned/00517.wav".into(), "new517".into()),
                ("/new2.wav".into(), "new2".into())
            ]
        );
        let observed: Vec<String> = c
            .prepare("SELECT path FROM scan_keep_paths ORDER BY path")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let mut expected = (517..=4200)
            .map(|i| format!("/owned/{i:05}.wav"))
            .collect::<Vec<_>>();
        expected.push("/new2.wav".into());
        expected.sort();
        assert_eq!(observed, expected);
        assert_eq!(
            c.query_row("SELECT count(*) FROM scan_seen", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(c.execute("DELETE FROM tracks WHERE root_id=?1 AND path NOT IN (SELECT path FROM scan_keep_paths)", [1]).unwrap(), 500);
        assert_eq!(
            c.query_row("SELECT count(*) FROM tracks WHERE root_id=2", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
}

#[cfg(test)]
mod compact_seen_scan_tests {
    use super::*;
    #[test]
    fn compact_seen_broad_removal_retries_and_keeps_changed_new_order() {
        let base = std::env::temp_dir().join(format!(
            "jwm-compact-scan-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&base).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(base.clone());
        let root = base.join("music");
        std::fs::create_dir(&root).unwrap();
        let mut lib = Library::open(&base.join("catalog.db")).unwrap();
        lib.add_root(&root).unwrap();
        let extract = |path: &Path, _: &std::fs::File, _: &AtomicBool| -> Result<Track> {
            Ok(Track {
                path: path.to_string_lossy().into_owned(),
                title: path.file_stem().unwrap().to_string_lossy().into_owned(),
                artist: "artist".into(),
                album: "album".into(),
                duration_seconds: Some(1.0),
            })
        };
        let paths = (0..4200)
            .map(|i| root.join(format!("track-{i:05}.wav")))
            .collect::<Vec<_>>();
        for path in &paths {
            std::fs::write(path, b"fixture").unwrap();
        }
        let stop = AtomicBool::new(false);
        assert_eq!(
            lib.scan_with_probe(&root, &stop, || Ok(()), extract)
                .unwrap()
                .indexed,
            4200
        );
        let keep = lib.enqueue(&paths[0]).unwrap();
        let source = lib.open_queued_session(Some(keep)).unwrap();
        let checkpoint = QueuePlayback {
            queue_id: keep,
            session_epoch: source.session_epoch,
            position_us: 1400000,
            state: "Paused".into(),
        };
        assert!(lib.save_queue_playback(&checkpoint).unwrap());
        let track_id = |lib: &Library, path: &Path| {
            lib.connection
                .query_row(
                    "SELECT id FROM tracks WHERE path=?1",
                    [path.to_str().unwrap()],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap()
        };
        let changed_id = track_id(&lib, &paths[1]);
        for path in &paths[3900..] {
            std::fs::remove_file(path).unwrap();
        }
        std::fs::write(&paths[1], b"changed fixture with new length").unwrap();
        std::fs::write(&paths[2], b"rejected fixture").unwrap();
        let new_a = root.join("new-a.wav");
        let new_b = root.join("new-b.wav");
        std::fs::write(&new_a, b"new").unwrap();
        std::fs::write(&new_b, b"new").unwrap();
        let cancel = AtomicBool::new(false);
        let error = lib
            .scan_with_probe(
                &root,
                &cancel,
                || Ok(()),
                |path, file, flag| {
                    flag.store(true, Ordering::Relaxed);
                    extract(path, file, flag)
                },
            )
            .unwrap_err();
        assert_eq!(error.to_string(), "Music scan cancelled");
        assert_eq!(
            lib.connection
                .query_row("SELECT count(*) FROM tracks", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            4200
        );
        let mut new_order = Vec::new();
        let report = lib
            .scan_with_probe(
                &root,
                &stop,
                || Ok(()),
                |path, file, flag| {
                    if path == paths[2] {
                        return Err("fixture re-probe rejected".into());
                    }
                    if path == new_a || path == new_b {
                        new_order.push(path.to_owned());
                    }
                    extract(path, file, flag)
                },
            )
            .unwrap();
        assert_eq!(
            (
                report.unchanged,
                report.indexed,
                report.rejected,
                report.removed
            ),
            (3898, 3, 1, 301)
        );
        assert_eq!(track_id(&lib, &paths[1]), changed_id);
        assert_eq!(new_order.len(), 2);
        assert!(track_id(&lib, &new_order[0]) < track_id(&lib, &new_order[1]));
        assert_eq!(
            lib.connection
                .query_row("SELECT count(*) FROM tracks", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            3901
        );
        let found = |path: &Path| {
            lib.connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM tracks WHERE path=?1)",
                    [path.to_str().unwrap()],
                    |r| r.get::<_, bool>(0),
                )
                .unwrap()
        };
        assert!(!found(&paths[2]));
        assert!(paths[3900..].iter().all(|p| !found(p)));
        let queue = lib.queue().unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].id, keep);
        assert!(queue[0].current && queue[0].unchanged);
        let (saved, path, _) = lib.restore_queue_playback().unwrap().unwrap();
        assert_eq!(path, paths[0]);
        assert_eq!(
            (
                saved.queue_id,
                saved.session_epoch,
                saved.position_us,
                saved.state
            ),
            (
                checkpoint.queue_id,
                checkpoint.session_epoch,
                checkpoint.position_us,
                checkpoint.state
            )
        );
        lib.connection
            .execute(
                "INSERT INTO search(search,rank) VALUES('integrity-check',1)",
                [],
            )
            .unwrap();
    }
}

#[cfg(test)]
mod adaptive_scan_tests;
#[cfg(test)]
mod confirmed_prior_tests {
    use super::*;

    fn fixture(count: usize, min: i64, stride: i64) -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TEMP TABLE scan_prior(track_id INTEGER PRIMARY KEY,path TEXT NOT NULL,identity TEXT NOT NULL); CREATE TEMP TABLE scan_confirmed(track_id INTEGER PRIMARY KEY); CREATE TEMP TABLE scan_seen(path TEXT PRIMARY KEY,identity TEXT NOT NULL,title TEXT,artist TEXT,album TEXT,duration REAL); CREATE TEMP TABLE scan_keep_paths(path TEXT PRIMARY KEY) WITHOUT ROWID;").unwrap();
        let tx = db.unchecked_transaction().unwrap();
        {
            let mut stmt = tx
                .prepare("INSERT INTO scan_prior VALUES(?1,?2,'identity')")
                .unwrap();
            for i in 0..count {
                stmt.execute(params![
                    min + i as i64 * stride,
                    format!("/owned/folder/{i:09}.wav")
                ])
                .unwrap();
            }
        }
        tx.commit().unwrap();
        db
    }

    fn stage(db: &Connection, count: usize, ids: &[i64], candidate: bool) -> (bool, f64) {
        db.execute_batch("DELETE FROM scan_confirmed; DELETE FROM scan_keep_paths;")
            .unwrap();
        let stop = AtomicBool::new(false);
        let start = Instant::now();
        let tx = db.unchecked_transaction().unwrap();
        let prepared = if candidate {
            let mut seen = ConfirmedPrior::new(&tx, count).unwrap();
            for &id in ids {
                seen.mark(id).unwrap();
            }
            seen.finish(&tx, count - ids.len(), &stop).unwrap()
        } else {
            let mut insert = tx
                .prepare("INSERT INTO scan_confirmed(track_id) VALUES(?1)")
                .unwrap();
            for &id in ids {
                insert.execute([id]).unwrap();
            }
            false
        };
        let sparse = prepared || stage_sparse_removals(&tx, count, ids.len()).unwrap();
        if !sparse && count != ids.len() {
            materialize_confirmed_paths(&tx).unwrap();
        }
        tx.commit().unwrap();
        (sparse, start.elapsed().as_secs_f64() * 1000.)
    }

    fn observed(db: &Connection, sparse: bool, missing: usize) -> Vec<String> {
        if missing == 0 {
            return Vec::new();
        }
        let source = if sparse {
            "scan_removed"
        } else {
            "scan_keep_paths"
        };
        db.prepare(&format!("SELECT path FROM {source} ORDER BY path"))
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn dense_confirmations_match_original_membership_and_sparse_paths() {
        for (min, stride) in [(-4090, 1), (i64::MAX - 4100, 1), (77, 2)] {
            let count = 4101;
            let db = fixture(count, min, stride);
            for missing in [0, 1, 16, 256, 257, 2000, 4101] {
                let ids = (missing..count)
                    .rev()
                    .map(|i| min + i as i64 * stride)
                    .collect::<Vec<_>>();
                let (sparse, _) = stage(&db, count, &ids, false);
                let expected = observed(&db, sparse, missing);
                let (actual, _) = stage(&db, count, &ids, true);
                assert_eq!(actual, sparse);
                assert_eq!(observed(&db, actual, missing), expected);
                assert_eq!(
                    expected.len(),
                    if missing == 0 {
                        0
                    } else if sparse {
                        missing
                    } else {
                        count - missing
                    }
                );
            }
        }
    }

    #[test]
    fn dense_confirmations_reject_duplicates_and_cancel_without_publication() {
        let count = 4097;
        for stride in [1, 2] {
            let db = fixture(count, 0, stride);
            let tx = db.unchecked_transaction().unwrap();
            {
                let mut seen = ConfirmedPrior::new(&tx, count).unwrap();
                assert_eq!(seen.dense.is_some(), stride == 1);
                seen.mark(64 * stride).unwrap();
                let err = seen.mark(64 * stride).unwrap_err();
                assert_eq!(
                    err.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::ConstraintViolation)
                );
                if stride == 1 {
                    assert!(seen.mark(count as i64).is_err());
                }
                let cancel = AtomicBool::new(true);
                if stride == 1 {
                    assert_eq!(
                        seen.finish(&tx, 16, &cancel).unwrap_err().to_string(),
                        "Music scan cancelled"
                    );
                }
            }
            tx.rollback().unwrap();
            assert_eq!(
                db.query_row("SELECT count(*) FROM scan_confirmed", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
    }

    #[test]
    #[ignore = "paired real SQLite TEMP staging benchmark"]
    fn dense_confirmations_paired() {
        let count = 100_000;
        let db = fixture(count, 1, 1);
        for order in ["sorted", "shuffled"] {
            for missing in [0, 16, 256, 5000] {
                let ids = (0..count)
                    .map(|i| {
                        if order == "shuffled" {
                            i * 7919 % count
                        } else {
                            i
                        }
                    })
                    .filter(|&i| i >= missing)
                    .map(|i| i as i64 + 1)
                    .collect::<Vec<_>>();
                for trial in 0..12 {
                    let candidate_first = trial % 2 != 0;
                    let aa = trial >= 8;
                    let (sp_a, a) = stage(&db, count, &ids, candidate_first && !aa);
                    let first = observed(&db, sp_a, missing);
                    let (sp_b, b) = stage(&db, count, &ids, !candidate_first && !aa);
                    assert_eq!(sp_a, sp_b);
                    assert_eq!(first, observed(&db, sp_b, missing));
                    let (base, new) = if candidate_first && !aa {
                        (b, a)
                    } else {
                        (a, b)
                    };
                    println!("confirm_pair,{order},{missing},{trial},{aa},{base:.6},{new:.6}");
                }
            }
        }
    }
}
#[cfg(test)]
mod confirmed_full_scan_probe {
    use super::*;
    #[test]
    #[ignore = "owned actual-file scan fixture; explicit external paired runner only"]
    fn confirmed_full_scan() {
        let fixture =
            PathBuf::from(std::env::var_os("JWM_CONFIRM_FIXTURE").expect("owned fixture path"));
        let root = fixture.join("music");
        let db = fixture.join("catalog.db");
        let n = 20_000usize;
        let stop = AtomicBool::new(false);
        let extract = |path: &Path, _: &std::fs::File, _: &AtomicBool| -> Result<Track> {
            Ok(Track {
                path: path.to_str().unwrap().into(),
                title: path.file_stem().unwrap().to_str().unwrap().into(),
                artist: "paired artist".into(),
                album: "paired album".into(),
                duration_seconds: Some(1.),
            })
        };
        let path = |i| root.join(format!("tone-{i:05}.wav"));
        let mode = std::env::var("JWM_CONFIRM_MODE").unwrap();
        if mode == "seed" {
            std::fs::create_dir(&root).unwrap();
            for i in 0..n {
                std::fs::write(path(i * 7919 % n), b"owned fixture").unwrap();
            }
            let mut lib = Library::open(&db).unwrap();
            lib.add_root(&root).unwrap();
            assert_eq!(
                lib.scan_with_probe(&root, &stop, || Ok(()), extract)
                    .unwrap()
                    .indexed,
                n
            );
            let id = lib.enqueue(&path(19999)).unwrap();
            let source = lib.open_queued_session(Some(id)).unwrap();
            assert!(
                lib.save_queue_playback(&QueuePlayback {
                    queue_id: id,
                    session_epoch: source.session_epoch,
                    position_us: 1400000,
                    state: "Paused".into()
                })
                .unwrap()
            );
            lib.connection
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                .unwrap();
            return;
        }
        let missing = if mode == "warm" {
            0
        } else if mode == "sparse" {
            16
        } else {
            500
        };
        let trial_db = fixture.join("trial.db");
        assert!(!trial_db.exists());
        std::fs::copy(&db, &trial_db).unwrap();
        let mut lib = Library::open(&trial_db).unwrap();
        let queue_before = serde_json::to_string(&lib.queue().unwrap()).unwrap();
        let start = Instant::now();
        let summary = lib
            .scan_with_probe(
                &root,
                &stop,
                || Ok(()),
                |_, _, _| panic!("unexpected metadata probe"),
            )
            .unwrap();
        let ms = start.elapsed().as_secs_f64() * 1000.;
        assert_eq!(
            (summary.unchanged, summary.indexed, summary.removed),
            (n - missing, 0, missing)
        );
        assert_eq!(
            serde_json::to_string(&lib.queue().unwrap()).unwrap(),
            queue_before
        );
        let rows = lib
            .connection
            .prepare("SELECT path,identity,title,artist,album,duration FROM tracks ORDER BY path")
            .unwrap()
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, f64>(5)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(rows.len(), n - missing);
        for (i, row) in (missing..n).zip(rows) {
            let p = path(i);
            assert_eq!(
                row,
                (
                    p.to_str().unwrap().into(),
                    identity(&std::fs::symlink_metadata(&p).unwrap()),
                    p.file_stem().unwrap().to_str().unwrap().into(),
                    "paired artist".into(),
                    "paired album".into(),
                    1.
                )
            );
        }
        lib.connection
            .execute(
                "INSERT INTO search(search,rank) VALUES('integrity-check',1)",
                [],
            )
            .unwrap();
        let checkpoint: (i64, String) = lib
            .connection
            .query_row("SELECT position_us,state FROM queue_playback", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(checkpoint, (1400000, "Paused".into()));
        println!("full_scan,{mode},{ms:.6}");
        drop(lib);
        std::fs::remove_file(trial_db).unwrap();
    }
}

#[cfg(test)]
mod prior_snapshot_reuse_tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Owned(PathBuf);
    impl Owned {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "jwm-music-prior-reuse-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Owned {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn track(root: &Path, i: usize) -> PathBuf {
        root.join(format!("tone-{i:06}.wav"))
    }
    fn fake_extract(path: &Path, _: &std::fs::File, _: &AtomicBool) -> Result<Track> {
        Ok(Track {
            path: path.to_str().unwrap().into(),
            title: path.file_stem().unwrap().to_str().unwrap().into(),
            artist: "owned paired artist".into(),
            album: "owned paired album".into(),
            duration_seconds: Some(1.0),
        })
    }
    fn seed(owned: &Owned, count: usize) -> (PathBuf, Library) {
        let root = owned.0.join("music");
        std::fs::create_dir(&root).unwrap();
        for i in 0..count {
            std::fs::write(track(&root, i * 7919 % count), b"owned fixture").unwrap();
        }
        let mut lib = Library::open(&owned.0.join("catalog.db")).unwrap();
        lib.add_root(&root).unwrap();
        let summary = lib
            .scan_with_probe(&root, &AtomicBool::new(false), || Ok(()), fake_extract)
            .unwrap();
        assert_eq!(summary.indexed, count);
        assert!(lib.prior_snapshot.is_none());
        (root, lib)
    }
    fn unchanged(lib: &mut Library, root: &Path, count: usize) {
        let summary = lib
            .scan_with_probe(
                root,
                &AtomicBool::new(false),
                || Ok(()),
                |_, _, _| panic!("unexpected probe"),
            )
            .unwrap();
        assert_eq!(
            (
                summary.unchanged,
                summary.indexed,
                summary.removed,
                summary.rejected
            ),
            (count, 0, 0, 0)
        );
    }
    type CatalogRow = (i64, String, String, String, String, String, Option<f64>);
    fn rows(lib: &Library) -> Vec<CatalogRow> {
        lib.connection
            .prepare("SELECT id,path,identity,title,artist,album,duration FROM tracks ORDER BY id")
            .unwrap()
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    }

    #[test]
    fn prior_reuse_requires_exact_connection_revision_and_successful_scan() {
        let owned = Owned::new();
        let count = 4096;
        let (root, mut lib) = seed(&owned, count);
        let qid = lib.enqueue(&track(&root, 7)).unwrap();
        let opened = lib.open_queued_session(Some(qid)).unwrap();
        assert!(
            lib.save_queue_playback(&QueuePlayback {
                queue_id: qid,
                session_epoch: opened.session_epoch,
                position_us: 1400000,
                state: "Paused".into()
            })
            .unwrap()
        );
        let expected = rows(&lib);
        let queue = serde_json::to_string(&lib.queue().unwrap()).unwrap();
        PRIOR_REUSE_HITS.set(0);
        unchanged(&mut lib, &root, count);
        assert!(lib.prior_snapshot.is_some());
        unchanged(&mut lib, &root, count);
        assert_eq!(PRIOR_REUSE_HITS.get(), 1);
        assert_eq!(rows(&lib), expected);
        assert_eq!(serde_json::to_string(&lib.queue().unwrap()).unwrap(), queue);

        // External queue-only commit is conservatively a miss, even though
        // the catalog is equal. Own connection changes and private DDL
        // also prevent reuse.
        let mut other = Library::open(&owned.0.join("catalog.db")).unwrap();
        other.enqueue(&track(&root, 8)).unwrap();
        unchanged(&mut lib, &root, count);
        assert_eq!(PRIOR_REUSE_HITS.get(), 1);
        unchanged(&mut lib, &root, count);
        assert_eq!(PRIOR_REUSE_HITS.get(), 2);
        lib.enqueue(&track(&root, 9)).unwrap();
        unchanged(&mut lib, &root, count);
        assert_eq!(PRIOR_REUSE_HITS.get(), 2);
        lib.connection
            .execute_batch("DROP INDEX temp.scan_prior_path")
            .unwrap();
        unchanged(&mut lib, &root, count);
        assert_eq!(PRIOR_REUSE_HITS.get(), 2);
        lib.connection
            .execute(
                "DELETE FROM scan_prior WHERE track_id=(SELECT min(track_id) FROM scan_prior)",
                [],
            )
            .unwrap();
        unchanged(&mut lib, &root, count);
        assert_eq!(PRIOR_REUSE_HITS.get(), 2);

        // An aborted scan consumes the proof; the following scan rebuilds.
        let stop = AtomicBool::new(true);
        assert!(
            lib.scan_with_probe(&root, &stop, || Ok(()), fake_extract)
                .is_err()
        );
        assert!(lib.prior_snapshot.is_none());
        unchanged(&mut lib, &root, count);
        assert_eq!(PRIOR_REUSE_HITS.get(), 2);
        unchanged(&mut lib, &root, count);
        assert_eq!(PRIOR_REUSE_HITS.get(), 3);

        // External mutation during a reused scan cannot publish the new
        // track, since the final exact catalog equality gate still runs.
        let added = track(&root, count);
        std::fs::write(&added, b"new fixture").unwrap();
        let mut changed = false;
        let error = lib
            .scan_with_probe(
                &root,
                &AtomicBool::new(false),
                || Ok(()),
                |path, file, flag| {
                    if !changed {
                        other.connection.execute(
                            "UPDATE tracks SET identity='external-conflict' WHERE path=?1",
                            [track(&root, 1).to_str().unwrap()],
                        )?;
                        changed = true;
                    }
                    fake_extract(path, file, flag)
                },
            )
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Music catalog changed during scan")
        );
        assert!(changed);
        assert_eq!(PRIOR_REUSE_HITS.get(), 4);
        assert!(lib.prior_snapshot.is_none());
        assert_eq!(rows(&lib).len(), count);
        assert!(!rows(&lib).iter().any(|r| r.1 == added.to_str().unwrap()));
        std::fs::remove_file(added).unwrap();
        let restored = lib
            .scan_with_probe(&root, &AtomicBool::new(false), || Ok(()), fake_extract)
            .unwrap();
        assert_eq!(restored.indexed, 1);
        assert!(lib.prior_snapshot.is_none());
        assert_eq!(rows(&lib), expected);
        println!("MUSIC_PRIOR_REUSE exact=4 invalidations=5 conflict=1");
    }

    #[test]
    fn reusable_scan_under_held_queue_writer_and_root_switch_is_exact() {
        let owned = Owned::new();
        let count = 4096;
        let (root, mut lib) = seed(&owned, count);
        let first_id = lib.enqueue(&track(&root, 0)).unwrap();
        let opened = lib.open_queued_session(Some(first_id)).unwrap();
        assert!(
            lib.save_queue_playback(&QueuePlayback {
                queue_id: first_id,
                session_epoch: opened.session_epoch,
                position_us: 1400000,
                state: "Paused".into()
            })
            .unwrap()
        );
        let before = rows(&lib);
        let queue = serde_json::to_string(&lib.queue().unwrap()).unwrap();
        let paused =
            serde_json::to_string(&lib.restore_queue_playback().unwrap().unwrap().0).unwrap();
        let mut other = Library::open(&owned.0.join("catalog.db")).unwrap();
        lib.connection.busy_timeout(Duration::ZERO).unwrap();
        unchanged(&mut lib, &root, count);
        let writer = other
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        writer.execute("INSERT INTO queue_items(track_id,identity) SELECT id,identity FROM tracks WHERE path=?1",[track(&root,1).to_str().unwrap()]).unwrap();
        PRIOR_REUSE_HITS.set(0);
        unchanged(&mut lib, &root, count);
        assert_eq!(PRIOR_REUSE_HITS.get(), 1);
        assert_eq!(rows(&lib), before);
        assert_eq!(serde_json::to_string(&lib.queue().unwrap()).unwrap(), queue);
        assert_eq!(
            serde_json::to_string(&lib.restore_queue_playback().unwrap().unwrap().0).unwrap(),
            paused
        );
        writer.commit().unwrap();
        unchanged(&mut lib, &root, count);
        assert_eq!(PRIOR_REUSE_HITS.get(), 1);
        assert_eq!(lib.queue().unwrap().len(), 2);
        assert_eq!(
            serde_json::to_string(&lib.restore_queue_playback().unwrap().unwrap().0).unwrap(),
            paused
        );

        // A different root never inherits the previous root's snapshot,
        // even if its database revision otherwise matches.
        let second = owned.0.join("other");
        std::fs::create_dir(&second).unwrap();
        lib.add_root(&second).unwrap();
        unchanged(&mut lib, &root, count);
        assert!(lib.prior_snapshot.is_some());
        unchanged(&mut lib, &second, 0);
        assert_eq!(PRIOR_REUSE_HITS.get(), 1);
        assert!(lib.prior_snapshot.is_none());
        unchanged(&mut lib, &root, count);
        assert_eq!(PRIOR_REUSE_HITS.get(), 1);
        assert_eq!(rows(&lib), before);
        let added = track(&root, count);
        std::fs::write(&added, b"new fixture").unwrap();
        let updated = lib
            .scan_with_probe(&root, &AtomicBool::new(false), || Ok(()), fake_extract)
            .unwrap();
        assert_eq!(
            (updated.indexed, updated.unchanged, updated.removed),
            (1, count, 0)
        );
        assert_eq!(PRIOR_REUSE_HITS.get(), 2);
        assert!(lib.prior_snapshot.is_none());
        std::fs::remove_file(&added).unwrap();
        let removed = lib
            .scan_with_probe(&root, &AtomicBool::new(false), || Ok(()), fake_extract)
            .unwrap();
        assert_eq!(
            (removed.indexed, removed.unchanged, removed.removed),
            (0, count, 1)
        );
        assert_eq!(PRIOR_REUSE_HITS.get(), 2);
        assert!(lib.prior_snapshot.is_none());
        assert_eq!(rows(&lib), before);
        assert_eq!(
            serde_json::to_string(&lib.restore_queue_playback().unwrap().unwrap().0).unwrap(),
            paused
        );
        unchanged(&mut lib, &root, count);
        assert!(lib.prior_snapshot.is_some());
        drop(lib);
        let mut reopened = Library::open(&owned.0.join("catalog.db")).unwrap();
        assert!(reopened.prior_snapshot.is_none());
        unchanged(&mut reopened, &root, count);
        assert_eq!(PRIOR_REUSE_HITS.get(), 2);
        assert_eq!(rows(&reopened), before);
        unchanged(&mut reopened, &root, count);
        assert_eq!(PRIOR_REUSE_HITS.get(), 3);
        println!(
            "MUSIC_PRIOR_REUSE held_writer=1 post_commit_miss=1 root_switch_miss=1 changed_consumes=1 reopen_miss=1"
        );
    }

    #[test]
    #[ignore = "matched actual-file warm scans on one independent library; not GUI"]
    fn benchmark_repeated_prior_snapshot() {
        for count in [20_000, 100_000] {
            let owned = Owned::new();
            let (root, mut lib) = seed(&owned, count);
            let id = lib.enqueue(&track(&root, 7)).unwrap();
            let opened = lib.open_queued_session(Some(id)).unwrap();
            assert!(
                lib.save_queue_playback(&QueuePlayback {
                    queue_id: id,
                    session_epoch: opened.session_epoch,
                    position_us: 1400000,
                    state: "Paused".into()
                })
                .unwrap()
            );
            let expected = rows(&lib);
            let queue = serde_json::to_string(&lib.queue().unwrap()).unwrap();
            let paused =
                serde_json::to_string(&lib.restore_queue_playback().unwrap().unwrap().0).unwrap();
            let query = lib.search_sql("\"paired\"", 200).unwrap();
            unchanged(&mut lib, &root, count);
            assert!(lib.prior_snapshot.is_some());
            for aa in [true, false] {
                for trial in 0..if aa { 4 } else { 12 } {
                    let mut times = [0.; 2];
                    for arm in if trial % 2 == 0 { [0, 1] } else { [1, 0] } {
                        let old = arm == 0 || aa;
                        PRIOR_REUSE_DISABLED.set(old);
                        PRIOR_REUSE_HITS.set(0);
                        let changes = lib.connection.total_changes();
                        let start = Instant::now();
                        unchanged(&mut lib, &root, count);
                        times[arm] = start.elapsed().as_secs_f64() * 1000.;
                        // For this dense unchanged fixture the only DML in
                        // a rebuilt prior is DELETE + INSERT of count rows.
                        // Reuse must remove that work, not merely time it.
                        assert_eq!(
                            lib.connection.total_changes() - changes,
                            if old { 2 * count as u64 } else { 0 }
                        );
                        PRIOR_REUSE_DISABLED.set(false);
                        assert_eq!(PRIOR_REUSE_HITS.get(), u32::from(!old));
                        assert_eq!(rows(&lib), expected);
                        assert_eq!(serde_json::to_string(&lib.queue().unwrap()).unwrap(), queue);
                        assert_eq!(
                            serde_json::to_string(
                                &lib.restore_queue_playback().unwrap().unwrap().0
                            )
                            .unwrap(),
                            paused
                        );
                        assert_eq!(lib.search_sql("\"paired\"", 200).unwrap(), query);
                        assert!(lib.prior_snapshot.is_some());
                    }
                    println!(
                        "MUSIC_PRIOR_REUSE_PAIR {count},{aa},{trial},{:.6},{:.6}",
                        times[0], times[1]
                    );
                }
            }
        }
    }
}
