use rusqlite::{Connection, OptionalExtension, params};
use std::fs::{self, OpenOptions};
use std::os::unix::{
    ffi::{OsStrExt, OsStringExt},
    fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq)]
pub struct SavedPlayback {
    pub path: PathBuf,
    pub stamp: Vec<u8>,
    pub position: f64,
    pub paused: bool,
    pub speed: f64,
}

pub fn stamp(metadata: &fs::Metadata) -> Vec<u8> {
    [
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime() as u64,
        metadata.mtime_nsec() as u64,
        metadata.ctime() as u64,
        metadata.ctime_nsec() as u64,
    ]
    .into_iter()
    .flat_map(u64::to_le_bytes)
    .collect()
}

pub struct ResumeStore {
    connection: Connection,
    // One store belongs to one engine. The generation identifies the
    // opened descriptor, even when the same path is selected again.
    last_pause: Option<(u64, SavedPlayback)>,
}

fn private_file(path: &Path, metadata: &fs::Metadata) -> Result<(), String> {
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
    {
        return Err(format!("Unsafe resume file {}", path.display()));
    }
    Ok(())
}

impl ResumeStore {
    pub fn default_directory() -> Result<PathBuf, String> {
        let base = match std::env::var_os("XDG_STATE_HOME").filter(|path| !path.is_empty()) {
            Some(path) => PathBuf::from(path),
            None => {
                PathBuf::from(std::env::var_os("HOME").ok_or("HOME is unset")?).join(".local/state")
            }
        };
        if !base.is_absolute() {
            return Err("XDG_STATE_HOME must be absolute".into());
        }
        Ok(base.join("jwm-video"))
    }

    pub fn open(directory: &Path) -> Result<Self, String> {
        let parent = directory.parent().ok_or("Missing resume parent")?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(|error| error.to_string())?;
        let parent = parent.canonicalize().map_err(|error| error.to_string())?;
        for ancestor in parent.ancestors() {
            let metadata = fs::metadata(ancestor).map_err(|error| error.to_string())?;
            let sticky_root = metadata.uid() == 0 && metadata.mode() & 0o1000 != 0;
            if (metadata.uid() != 0 && metadata.uid() != unsafe { libc::geteuid() })
                || metadata.mode() & 0o022 != 0 && !sticky_root
            {
                return Err("Resume directory has an unsafe ancestor".into());
            }
        }
        let directory = parent.join(
            directory
                .file_name()
                .ok_or("Missing resume directory name")?,
        );
        match fs::DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error.to_string()),
        }
        let metadata = fs::symlink_metadata(&directory).map_err(|error| error.to_string())?;
        if !metadata.is_dir()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
        {
            return Err("Resume directory must be private and owned by the current user".into());
        }
        let path = directory.join("resume.sqlite3");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .map_err(|error| error.to_string())?;
        private_file(&path, &file.metadata().map_err(|error| error.to_string())?)?;
        if file.metadata().map_err(|error| error.to_string())?.len() > 32 * 1024 * 1024 {
            return Err("Resume database exceeds its storage limit".into());
        }
        for suffix in ["-journal", "-wal", "-shm"] {
            let sidecar = directory.join(format!("resume.sqlite3{suffix}"));
            match fs::symlink_metadata(&sidecar) {
                Ok(metadata) => private_file(&sidecar, &metadata)?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => return Err(error.to_string()),
            }
        }
        let mut connection = Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
                | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|error| error.to_string())?;
        let opened = file.metadata().map_err(|error| error.to_string())?;
        let current = fs::symlink_metadata(&path).map_err(|error| error.to_string())?;
        private_file(&path, &current)?;
        if (opened.dev(), opened.ino()) != (current.dev(), current.ino()) {
            return Err("Resume database changed while opening".into());
        }
        connection
            .busy_timeout(Duration::from_millis(200))
            .map_err(|error| error.to_string())?;
        connection
            .execute_batch(
                "PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA max_page_count=512;
            CREATE TABLE IF NOT EXISTS video_queue(slot INTEGER PRIMARY KEY CHECK(slot>=0 AND slot<128),path BLOB NOT NULL CHECK(length(path)<=4096),stamp BLOB NOT NULL CHECK(length(stamp)=56));
            CREATE TABLE IF NOT EXISTS playback(path BLOB PRIMARY KEY CHECK(length(path)<=4096),
            stamp BLOB NOT NULL CHECK(length(stamp)=56), position REAL NOT NULL CHECK(position>=0),
            paused INTEGER NOT NULL, updated INTEGER NOT NULL);",
            )
            .map_err(|error| error.to_string())?;
        {
            let transaction = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| error.to_string())?;
            transaction.execute_batch("CREATE TABLE IF NOT EXISTS playback_rates(path BLOB PRIMARY KEY CHECK(length(path)<=4096),updated INTEGER NOT NULL,speed REAL NOT NULL CHECK(speed>=0.25 AND speed<=4));").map_err(|error|error.to_string())?;
            let provisional = transaction
                .query_row(
                    "SELECT count(*) FROM pragma_table_info('playback') WHERE name='speed'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(|error| error.to_string())?;
            if provisional > 0 {
                transaction.execute_batch("INSERT INTO playback_rates(path,updated,speed) SELECT path,updated,speed FROM playback WHERE speed>=0.25 AND speed<=4
                    ON CONFLICT(path) DO UPDATE SET updated=excluded.updated,speed=excluded.speed;
                    ALTER TABLE playback DROP COLUMN speed;").map_err(|error|error.to_string())?;
            }
            transaction.execute("DELETE FROM playback_rates WHERE NOT EXISTS(SELECT 1 FROM playback WHERE playback.path=playback_rates.path)",[]).map_err(|error|error.to_string())?;
            transaction.commit().map_err(|error| error.to_string())?;
        }
        if connection
            .query_row("PRAGMA page_count", [], |row| row.get::<_, i64>(0))
            .map_err(|error| error.to_string())?
            > 512
        {
            return Err("Resume database exceeds its page limit".into());
        }
        Ok(Self {
            connection,
            last_pause: None,
        })
    }

    pub(crate) fn new_pause(&mut self) {
        self.last_pause = None;
    }

    pub(crate) fn paused_at(&self, source: u64) -> Option<&SavedPlayback> {
        self.last_pause
            .as_ref()
            .filter(|(generation, _)| *generation == source)
            .map(|(_, state)| state)
    }

    pub(crate) fn checkpoint(
        &mut self,
        source: u64,
        state: &SavedPlayback,
        force: bool,
        foreground: Option<&SavedPlayback>,
    ) -> Result<(), String> {
        if !force && self.paused_at(source) == Some(state) {
            return Ok(());
        }
        self.save_preserving(state, foreground.filter(|_| state.paused))?;
        self.last_pause = state.paused.then(|| (source, state.clone()));
        Ok(())
    }

    pub fn save(&mut self, state: &SavedPlayback) -> Result<(), String> {
        self.save_preserving(state, None)?;
        self.last_pause = None;
        Ok(())
    }

    fn save_preserving(
        &mut self,
        state: &SavedPlayback,
        foreground: Option<&SavedPlayback>,
    ) -> Result<(), String> {
        if !state.position.is_finite()
            || state.position < 0.
            || !state.speed.is_finite()
            || !(0.25..=4.).contains(&state.speed)
        {
            return Err("Invalid saved playback state".into());
        }
        let transaction = self
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        // Commit order, rather than the wall clock, defines the last video.
        let updated = transaction
            .query_row("SELECT coalesce(max(updated),0) FROM playback", [], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(|error| error.to_string())?
            .checked_add(1)
            .ok_or("Playback history sequence exhausted")?;
        // A newly paused background window may reach its first timer
        // only after the foreground player has already committed Stop.
        // Protect only the exact record still at the front of the history.
        let keep = match foreground {
            Some(current)
                if Self::latest(&transaction)
                    .map_err(|e| e.to_string())?
                    .as_ref()
                    == Some(current) =>
            {
                if current.path == state.path {
                    return Ok(());
                }
                Some(current)
            }
            _ => None,
        };
        Self::write_playback(&transaction, state, updated)?;
        if let Some(current) = keep {
            let next = updated
                .checked_add(1)
                .ok_or("Playback history sequence exhausted")?;
            Self::write_playback(&transaction, current, next)?;
        }
        transaction.execute("DELETE FROM playback WHERE path IN (SELECT path FROM playback ORDER BY updated DESC,path LIMIT -1 OFFSET 128)", []).map_err(|error| error.to_string())?;
        transaction.execute("DELETE FROM playback_rates WHERE NOT EXISTS(SELECT 1 FROM playback WHERE playback.path=playback_rates.path)",[]).map_err(|error|error.to_string())?;
        transaction.commit().map_err(|error| error.to_string())
    }

    fn write_playback(
        transaction: &rusqlite::Transaction<'_>,
        state: &SavedPlayback,
        updated: i64,
    ) -> Result<(), String> {
        transaction.execute("INSERT INTO playback(path,stamp,position,paused,updated) VALUES(?1,?2,?3,?4,?5)
            ON CONFLICT(path) DO UPDATE SET stamp=excluded.stamp,position=excluded.position,paused=excluded.paused,updated=excluded.updated",
            params![state.path.as_os_str().as_bytes(), state.stamp, state.position, state.paused, updated]).map_err(|error| error.to_string())?;
        transaction
            .execute(
                "INSERT INTO playback_rates(path,updated,speed) VALUES(?1,?2,?3)
            ON CONFLICT(path) DO UPDATE SET updated=excluded.updated,speed=excluded.speed",
                params![state.path.as_os_str().as_bytes(), updated, state.speed],
            )
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    pub fn save_queue(&mut self, entries: &[(PathBuf, Vec<u8>)]) -> Result<(), String> {
        self.save_queue_refs(
            entries
                .iter()
                .map(|(path, stamp)| (path.as_path(), stamp.as_slice())),
        )
    }

    pub(crate) fn save_queue_refs<'a>(
        &mut self,
        entries: impl ExactSizeIterator<Item = (&'a Path, &'a [u8])>,
    ) -> Result<(), String> {
        if entries.len() > 128 {
            return Err("Queue exceeds 128 entries".into());
        }
        let transaction = self.connection.transaction().map_err(|e| e.to_string())?;
        // Another window may have saved a different queue. Reconcile every
        // slot against the database, without rewriting unchanged rows.
        transaction
            .execute(
                "DELETE FROM video_queue WHERE slot >= ?1",
                [entries.len() as i64],
            )
            .map_err(|e| e.to_string())?;
        if entries.len() > 0 {
            // Prepare once for all slots in this atomic replacement.
            let mut write = transaction
                .prepare(
                    "INSERT INTO video_queue(slot,path,stamp) VALUES(?1,?2,?3)
                     ON CONFLICT(slot) DO UPDATE SET path=excluded.path,stamp=excluded.stamp
                     WHERE path IS NOT excluded.path OR stamp IS NOT excluded.stamp",
                )
                .map_err(|e| e.to_string())?;
            for (slot, (path, stamp)) in entries.enumerate() {
                write
                    .execute(params![slot as i64, path.as_os_str().as_bytes(), stamp])
                    .map_err(|e| e.to_string())?;
            }
        }
        transaction.commit().map_err(|e| e.to_string())
    }
    pub fn load_queue(&self) -> Result<Vec<(PathBuf, Vec<u8>)>, String> {
        let mut statement = self
            .connection
            .prepare("SELECT path,stamp FROM video_queue ORDER BY slot LIMIT 128")
            .map_err(|e| e.to_string())?;
        statement
            .query_map([], |row| {
                Ok((
                    PathBuf::from(std::ffi::OsString::from_vec(row.get(0)?)),
                    row.get(1)?,
                ))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }
    pub fn history(&self) -> Result<Vec<SavedPlayback>, String> {
        // Read the order and every associated playback field from the same
        // SQLite snapshot, including the legacy-writer rate witness.
        let mut statement = self
            .connection
            .prepare(
                "SELECT p.path,p.stamp,p.position,p.paused,coalesce(r.speed,1)
             FROM playback p LEFT JOIN playback_rates r ON r.path=p.path AND r.updated=p.updated
             ORDER BY p.updated DESC,p.path LIMIT 128",
            )
            .map_err(|error| error.to_string())?;
        statement
            .query_map([], Self::decode_state)
            .map_err(|error| error.to_string())?
            .map(|state| Self::validate_state(state.map_err(|error| error.to_string())?))
            .collect()
    }

    fn decode_state(row: &rusqlite::Row<'_>) -> rusqlite::Result<SavedPlayback> {
        Ok(SavedPlayback {
            path: PathBuf::from(std::ffi::OsString::from_vec(row.get(0)?)),
            stamp: row.get(1)?,
            position: row.get(2)?,
            paused: row.get(3)?,
            speed: row.get(4)?,
        })
    }

    fn validate_state(state: SavedPlayback) -> Result<SavedPlayback, String> {
        if !state.position.is_finite()
            || state.position < 0.
            || !state.speed.is_finite()
            || !(0.25..=4.).contains(&state.speed)
        {
            return Err("Stored playback state is invalid".into());
        }
        Ok(state)
    }

    fn latest(connection: &Connection) -> rusqlite::Result<Option<SavedPlayback>> {
        connection
            .query_row(
                "SELECT p.path,p.stamp,p.position,p.paused,coalesce(r.speed,1)
             FROM playback p LEFT JOIN playback_rates r ON r.path=p.path AND r.updated=p.updated
             ORDER BY p.updated DESC,p.path LIMIT 1",
                [],
                Self::decode_state,
            )
            .optional()
    }

    pub fn load(&self, path: Option<&Path>) -> Result<Option<SavedPlayback>, String> {
        let state=match path {
            Some(path) => self.connection.query_row("SELECT p.path,p.stamp,p.position,p.paused,coalesce(r.speed,1) FROM playback p LEFT JOIN playback_rates r ON r.path=p.path AND r.updated=p.updated WHERE p.path=?1",
                params![path.as_os_str().as_bytes()], Self::decode_state).optional(),
            None => Self::latest(&self.connection),
        }.map_err(|error| error.to_string())?;
        state.map(Self::validate_state).transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn save_queue_before(
        store: &mut ResumeStore,
        entries: &[(PathBuf, Vec<u8>)],
    ) -> Result<(), String> {
        if entries.len() > 128 {
            return Err("Queue exceeds 128 entries".into());
        }
        let transaction = store.connection.transaction().map_err(|e| e.to_string())?;
        transaction
            .execute("DELETE FROM video_queue", [])
            .map_err(|e| e.to_string())?;
        for (slot, (path, stamp)) in entries.iter().enumerate() {
            transaction
                .execute(
                    "INSERT INTO video_queue VALUES(?1,?2,?3)",
                    params![slot as i64, path.as_os_str().as_bytes(), stamp],
                )
                .map_err(|e| e.to_string())?;
        }
        transaction.commit().map_err(|e| e.to_string())
    }

    fn queue_fixture(count: usize) -> Vec<(PathBuf, Vec<u8>)> {
        (0..count)
            .map(|i| {
                (
                    PathBuf::from(std::ffi::OsString::from_vec(
                        format!("/media/series/{i:03}/video")
                            .bytes()
                            .chain([0xff, b'.', b'm', b'k', b'v'])
                            .collect(),
                    )),
                    vec![i as u8; 56],
                )
            })
            .collect()
    }

    #[test]
    fn queue_prepared_insert_preserves_order_duplicates_and_rollback() {
        let root =
            std::env::temp_dir().join(format!("jwm-video-queue-prepared-{}", std::process::id()));
        let mut old = ResumeStore::open(&root.join("old")).unwrap();
        let mut new = ResumeStore::open(&root.join("new")).unwrap();
        let original = queue_fixture(128);
        let mut changed = original[1..].to_vec();
        changed.insert(3, changed[8].clone());
        for entries in [&original[..], &changed[..], &changed[..127], &[]] {
            save_queue_before(&mut old, entries).unwrap();
            new.save_queue(entries).unwrap();
            assert_eq!(new.load_queue().unwrap(), entries);
            assert_eq!(old.load_queue().unwrap(), new.load_queue().unwrap());
        }
        save_queue_before(&mut old, &original).unwrap();
        new.save_queue(&original).unwrap();
        let mut invalid = changed.clone();
        invalid[127].1.pop();
        assert!(save_queue_before(&mut old, &invalid).is_err());
        assert!(new.save_queue(&invalid).is_err());
        assert_eq!(old.load_queue().unwrap(), original);
        assert_eq!(new.load_queue().unwrap(), original);
        assert!(new.save_queue(&queue_fixture(129)).is_err());
        assert_eq!(new.load_queue().unwrap(), original);
        // Exercise rollback even when the last insert fails via SQLite.
        new.connection.execute_batch("CREATE TRIGGER reject_last BEFORE INSERT ON video_queue WHEN new.slot=127 BEGIN SELECT RAISE(ABORT,'queue fault'); END;").unwrap();
        assert!(new.save_queue(&changed).is_err());
        assert_eq!(new.load_queue().unwrap(), original);
        drop(new);
        assert_eq!(
            ResumeStore::open(&root.join("new"))
                .unwrap()
                .load_queue()
                .unwrap(),
            original
        );
        drop(old);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "opt-in matched queue persistence benchmark; use --nocapture"]
    fn matched_queue_write_benchmark() {
        use std::time::Instant;
        for count in [1, 32, 128] {
            let root = std::env::temp_dir().join(format!(
                "jwm-video-queue-write-bench-{}-{count}",
                std::process::id()
            ));
            let mut stores = [
                ResumeStore::open(&root.join("a")).unwrap(),
                ResumeStore::open(&root.join("b")).unwrap(),
            ];
            let first = queue_fixture(count);
            let mut other = first.clone();
            other.rotate_left(1);
            other[0].1[0] ^= 0x80;
            for pair in 0..40 {
                let aa = pair % 4 >= 2;
                let mut elapsed = [0; 2];
                for slot in [pair % 2, 1 - pair % 2] {
                    let store = &mut stores[slot];
                    // Reset both sides before timing, then alternate full
                    // ordered snapshots, not a cheaper no-change transaction.
                    save_queue_before(store, &first).unwrap();
                    for i in 0..16 {
                        let entries = if i % 2 == 0 { &other } else { &first };
                        let start = Instant::now();
                        if slot == 0 || aa {
                            save_queue_before(store, entries).unwrap();
                        } else {
                            store.save_queue(entries).unwrap();
                        }
                        elapsed[slot] += start.elapsed().as_nanos();
                        let actual = store.load_queue().unwrap();
                        assert_eq!(&actual, entries);
                        std::hint::black_box(actual);
                    }
                }
                println!(
                    "queue_pair,{count},{pair},{},{},{}",
                    if aa { "AA" } else { "AB" },
                    elapsed[0],
                    elapsed[1]
                );
            }
            drop(stores);
            fs::remove_dir_all(root).unwrap();
        }
    }

    // Previous implementation kept for matched, read-only comparison.
    fn history_before(store: &ResumeStore) -> Result<Vec<SavedPlayback>, String> {
        let mut statement = store
            .connection
            .prepare("SELECT path FROM playback ORDER BY updated DESC,path LIMIT 128")
            .map_err(|e| e.to_string())?;
        let paths = statement
            .query_map([], |row| row.get::<_, Vec<u8>>(0))
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        paths
            .into_iter()
            .map(|p| {
                store
                    .load(Some(&PathBuf::from(std::ffi::OsString::from_vec(p))))?
                    .ok_or_else(|| "History entry disappeared".into())
            })
            .collect()
    }

    fn history_fixture(root: &Path, count: usize) -> ResumeStore {
        let mut store = ResumeStore::open(root).unwrap();
        for i in 0..count {
            let path = PathBuf::from(std::ffi::OsString::from_vec(
                format!("/media/series/{i:03}/video")
                    .bytes()
                    .chain([0xff, b'.', b'm', b'k', b'v'])
                    .collect(),
            ));
            store
                .save(&SavedPlayback {
                    path,
                    stamp: vec![i as u8; 56],
                    position: i as f64 + 0.25,
                    paused: i & 1 == 0,
                    speed: 1.5,
                })
                .unwrap();
        }
        // Equal update sequences exercise bytewise path tie-breaking. A
        // legacy writer invalidates the matching speed on exactly one row.
        if count > 1 {
            store
                .connection
                .execute("UPDATE playback SET updated=1 WHERE updated=2", [])
                .unwrap();
        }
        store
    }

    #[test]
    fn a_late_background_pause_preserves_only_the_committed_foreground_record() {
        let root =
            std::env::temp_dir().join(format!("jwm-video-foreground-{}", std::process::id()));
        let mut first = ResumeStore::open(&root).unwrap();
        let mut second = ResumeStore::open(&root).unwrap();
        let latest = SavedPlayback {
            path: "/recent.mkv".into(),
            stamp: vec![6; 56],
            position: 0.,
            paused: true,
            speed: 1.25,
        };
        second.checkpoint(8, &latest, true, None).unwrap();
        assert_eq!(second.paused_at(8), Some(&latest));
        assert_eq!(second.paused_at(9), None);
        let mut older = latest.clone();
        older.position = 1.2;
        older.speed = 0.75;
        let changes = first.connection.total_changes();
        first
            .checkpoint(1, &older, false, second.paused_at(8))
            .unwrap();
        assert_eq!(first.connection.total_changes(), changes);
        assert_eq!(first.load(None).unwrap().as_ref(), Some(&latest));

        // Rolling back the foreground rate update must also discard the
        // background bookmark. An unchanged retry still has work to do.
        older.path = "/earlier.mkv".into();
        first
            .connection
            .execute_batch(
                "CREATE TEMP TRIGGER reject_foreground BEFORE UPDATE ON playback_rates
             BEGIN SELECT RAISE(ABORT, 'rate write rejected'); END;",
            )
            .unwrap();
        assert!(
            first
                .checkpoint(2, &older, false, second.paused_at(8))
                .is_err()
        );
        assert_eq!(first.paused_at(2), None);
        assert_eq!(second.load(Some(&older.path)).unwrap(), None);
        assert_eq!(second.load(None).unwrap().as_ref(), Some(&latest));
        first
            .connection
            .execute_batch("DROP TRIGGER reject_foreground")
            .unwrap();
        first
            .checkpoint(2, &older, false, second.paused_at(8))
            .unwrap();
        assert_eq!(second.history().unwrap(), [latest.clone(), older.clone()]);
        let changes = first.connection.total_changes();
        first
            .checkpoint(2, &older, false, second.paused_at(8))
            .unwrap();
        assert_eq!(first.connection.total_changes(), changes);

        // A different writer can supersede our cached stop. Never
        // resurrect the old position, even on the very same path.
        let mut external = latest.clone();
        external.position = 7.5;
        first.save(&external).unwrap();
        assert_eq!(first.paused_at(2), None);
        first
            .checkpoint(3, &older, false, second.paused_at(8))
            .unwrap();
        assert_eq!(second.history().unwrap(), [older, external]);
        drop((first, second));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn repeated_paused_checkpoints_preserve_newer_windows_and_retry_failed_writes() {
        let root = std::env::temp_dir().join(format!("jwm-video-pauses-{}", std::process::id()));
        let mut first = ResumeStore::open(&root).unwrap();
        let mut second = ResumeStore::open(&root).unwrap();
        let mut paused = SavedPlayback {
            path: "/movie.mkv".into(),
            stamp: vec![5; 56],
            position: 1.2,
            paused: true,
            speed: 1.,
        };
        let sequence = |store: &ResumeStore| {
            store
                .connection
                .query_row("SELECT max(updated) FROM playback", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap()
        };
        first.checkpoint(7, &paused, false, None).unwrap();
        let mut latest = paused.clone();
        latest.position = 4.2;
        second.checkpoint(8, &latest, false, None).unwrap();
        for _ in 0..3 {
            first.checkpoint(7, &paused, false, None).unwrap();
        }
        assert_eq!(sequence(&first), 2);
        assert_eq!(first.load(None).unwrap().as_ref(), Some(&latest));

        // Return to the same position after playing. A later pause is new.
        first.new_pause();
        first.checkpoint(7, &paused, false, None).unwrap();
        assert_eq!(sequence(&first), 3);
        assert_eq!(second.load(None).unwrap().as_ref(), Some(&paused));
        // Reopening the very same file also starts a new generation.
        first.checkpoint(9, &paused, false, None).unwrap();
        assert_eq!(sequence(&first), 4);

        // Fail after the first write, then retry without changing the input.
        first
            .connection
            .execute_batch(
                "CREATE TEMP TRIGGER reject_rate BEFORE UPDATE ON playback_rates
             BEGIN SELECT RAISE(ABORT, 'rate write rejected'); END;",
            )
            .unwrap();
        paused.speed = 1.5;
        assert!(first.checkpoint(9, &paused, false, None).is_err());
        assert_eq!(sequence(&second), 4);
        first
            .connection
            .execute_batch("DROP TRIGGER reject_rate")
            .unwrap();
        first.checkpoint(9, &paused, false, None).unwrap();
        assert_eq!(sequence(&second), 5);
        assert_eq!(second.load(None).unwrap().as_ref(), Some(&paused));

        paused.position = 0.;
        first.checkpoint(9, &paused, false, None).unwrap();
        first.checkpoint(9, &paused, true, None).unwrap();
        paused.paused = false;
        first.checkpoint(9, &paused, false, None).unwrap();
        first.checkpoint(9, &paused, false, None).unwrap();
        assert_eq!(sequence(&second), 9);
        drop((first, second));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn history_snapshot_exact_order_fields_and_invalid_state() {
        let root =
            std::env::temp_dir().join(format!("jwm-video-history-snapshot-{}", std::process::id()));
        let store = history_fixture(&root, 128);
        let expected = history_before(&store).unwrap();
        assert_eq!(expected.len(), 128);
        assert_eq!(store.history().unwrap(), expected);
        assert_eq!(store.load(None).unwrap(), expected.first().cloned());
        assert_eq!(expected[126].speed, 1.5);
        assert_eq!(expected[127].speed, 1.);
        assert!(expected[126].path < expected[127].path);
        store
            .connection
            .execute(
                "UPDATE playback SET position=?1 WHERE updated=128",
                [f64::INFINITY],
            )
            .unwrap();
        assert_eq!(
            store.history().unwrap_err(),
            "Stored playback state is invalid"
        );
        assert_eq!(
            history_before(&store).unwrap_err(),
            "Stored playback state is invalid"
        );
        assert_eq!(
            store.load(None).unwrap_err(),
            "Stored playback state is invalid"
        );
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn history_uses_one_snapshot_during_concurrent_writer() {
        let root =
            std::env::temp_dir().join(format!("jwm-video-history-writer-{}", std::process::id()));
        let store = history_fixture(&root, 128);
        // Explicit WAL for this fixture alone permits commits while a read
        // snapshot is alive. Product journal and durability stay unchanged.
        store.connection.execute_batch("PRAGMA journal_mode=WAL; UPDATE playback SET position=0,paused=0; UPDATE playback_rates SET speed=1,updated=(SELECT updated FROM playback WHERE playback.path=playback_rates.path)").unwrap();
        let path = root.join("resume.sqlite3");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let writer_barrier = barrier.clone();
        let writer = std::thread::spawn(move || {
            let mut conn = Connection::open(path).unwrap();
            writer_barrier.wait();
            for i in 1..=64 {
                let tx = conn.transaction().unwrap();
                tx.execute(
                    "UPDATE playback SET position=?1, paused=?2",
                    params![i, i & 1 != 0],
                )
                .unwrap();
                tx.execute(
                    "UPDATE playback_rates SET speed=?1",
                    [if i & 1 == 0 { 1. } else { 2. }],
                )
                .unwrap();
                tx.commit().unwrap();
                std::thread::yield_now();
            }
        });
        barrier.wait();
        for _ in 0..128 {
            let history = store.history().unwrap();
            assert_eq!(history.len(), 128);
            let first = &history[0];
            assert!(history.iter().all(|entry| entry.position == first.position
                && entry.paused == first.paused
                && entry.speed == first.speed));
            assert_eq!(first.paused, first.position as u64 & 1 != 0);
            assert_eq!(first.speed, if first.paused { 2. } else { 1. });
        }
        writer.join().unwrap();
        assert_eq!(store.history().unwrap()[0].position, 64.);
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "opt-in matched history benchmark; use --nocapture"]
    fn matched_history_read_benchmark() {
        use std::time::Instant;
        for count in [1, 32, 128] {
            let root = std::env::temp_dir().join(format!(
                "jwm-video-history-bench-{}-{count}",
                std::process::id()
            ));
            let store = history_fixture(&root, count);
            let expected = history_before(&store).unwrap();
            for pair in 0..40 {
                let aa = pair % 4 >= 2;
                let mut elapsed = [0; 2];
                for slot in [pair % 2, 1 - pair % 2] {
                    let start = Instant::now();
                    for _ in 0..64 {
                        let actual = if slot == 0 || aa {
                            history_before(&store)
                        } else {
                            store.history()
                        }
                        .unwrap();
                        assert_eq!(actual, expected);
                        std::hint::black_box(actual);
                    }
                    elapsed[slot] = start.elapsed().as_nanos();
                }
                println!(
                    "history_pair,{count},{pair},{},{},{}",
                    if aa { "AA" } else { "AB" },
                    elapsed[0],
                    elapsed[1]
                );
            }
            drop(store);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn provisional_six_column_state_is_normalized_without_losing_rate() {
        let root =
            std::env::temp_dir().join(format!("jwm-video-provisional-rate-{}", std::process::id()));
        let mut store = ResumeStore::open(&root).unwrap();
        let state = SavedPlayback {
            path: root.join("movie.mp4"),
            stamp: vec![8; 56],
            position: 2.,
            paused: true,
            speed: 2.,
        };
        store.save(&state).unwrap();
        store.connection.execute_batch("ALTER TABLE playback ADD COLUMN speed REAL NOT NULL DEFAULT 1 CHECK(speed>=0.25 AND speed<=4); UPDATE playback SET speed=3; DROP TABLE playback_rates;").unwrap();
        drop(store);
        let store = ResumeStore::open(&root).unwrap();
        let migrated = store.load(None).unwrap().unwrap();
        assert_eq!(migrated.speed, 3.);
        assert_eq!(migrated.position, state.position);
        assert_eq!(migrated.stamp, state.stamp);
        assert_eq!(
            store
                .connection
                .query_row(
                    "SELECT count(*) FROM pragma_table_info('playback')",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            5
        );
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn queue_writes_only_changed_slots_in_the_latest_database_snapshot() {
        let root =
            std::env::temp_dir().join(format!("jwm-video-queue-diff-{}", std::process::id()));
        let mut store = ResumeStore::open(&root).unwrap();
        let mut other = ResumeStore::open(&root).unwrap();
        let mut entries: Vec<_> = (0..128)
            .map(|slot| (root.join(format!("{slot}.mkv")), vec![slot as u8; 56]))
            .collect();
        entries[7].0 = root.join(std::ffi::OsString::from_vec(vec![b'v', 0xff]));
        entries[55] = entries[7].clone();
        store.save_queue(&entries[..127]).unwrap();
        let before = store.connection.total_changes();
        store.save_queue(&entries).unwrap();
        assert_eq!(store.connection.total_changes() - before, 1);
        store.save_queue(&entries).unwrap();
        assert_eq!(store.connection.total_changes() - before, 1);
        assert_eq!(other.load_queue().unwrap(), entries);
        // A second writer changes only a path in one slot and only a
        // stamp in another. Neither may survive the next full snapshot.
        let mut competing = entries.clone();
        competing[0].0 = competing[1].0.clone();
        competing[50].1[0] ^= 1;
        other.save_queue(&competing).unwrap();
        assert_eq!(store.load_queue().unwrap(), competing);
        entries.pop();
        store.save_queue(&entries).unwrap();
        assert_eq!(store.connection.total_changes() - before, 4);
        assert_eq!(other.load_queue().unwrap(), entries);
        let mut bad = entries.clone();
        bad[0].0 = root.join("bad.mkv");
        bad[100].1.clear();
        assert!(store.save_queue(&bad[..101]).is_err());
        assert_eq!(other.load_queue().unwrap(), entries);
        entries.rotate_left(23);
        other.save_queue(&entries).unwrap();
        assert_eq!(store.load_queue().unwrap(), entries);
        store.save_queue(&[]).unwrap();
        assert!(other.load_queue().unwrap().is_empty());
        drop(other);
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn queue_is_additive_bounded_and_transactional_for_legacy_writers() {
        let root =
            std::env::temp_dir().join(format!("jwm-video-queue-store-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let mut store = ResumeStore::open(&root).unwrap();
        let entries = vec![
            (root.join("first.mp4"), vec![1; 56]),
            (root.join("second.mp4"), vec![2; 56]),
        ];
        store.save_queue(&entries).unwrap();
        assert_eq!(store.load_queue().unwrap(), entries);
        assert!(store.save_queue(&vec![entries[0].clone(); 129]).is_err());
        store.connection.execute_batch("CREATE TRIGGER reject_queue BEFORE INSERT ON video_queue BEGIN SELECT RAISE(ABORT,'queue write fault'); END;").unwrap();
        assert!(store.save_queue(&entries[..1]).is_err());
        assert_eq!(store.load_queue().unwrap(), entries);
        store
            .connection
            .execute(
                "INSERT INTO playback VALUES(?1,?2,?3,?4,?5)",
                params![b"/legacy.mp4", vec![3u8; 56], 7., true, 1],
            )
            .unwrap();
        assert_eq!(store.history().unwrap()[0].position, 7.);
        assert_eq!(
            store
                .connection
                .query_row(
                    "SELECT count(*) FROM pragma_table_info('playback')",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            5
        );
        drop(store);
        let reopened = ResumeStore::open(&root).unwrap();
        assert_eq!(reopened.load_queue().unwrap(), entries);
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn legacy_rate_migration_is_concurrent_and_preserves_records() {
        let root =
            std::env::temp_dir().join(format!("jwm-video-rate-migration-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let path = root.join("resume.sqlite3");
        drop(
            OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .unwrap(),
        );
        let old = Connection::open(&path).unwrap();
        old.execute_batch("CREATE TABLE playback(path BLOB PRIMARY KEY,stamp BLOB NOT NULL,position REAL NOT NULL,paused INTEGER NOT NULL,updated INTEGER NOT NULL)").unwrap();
        old.execute(
            "INSERT INTO playback VALUES(?1,?2,1.5,1,1)",
            params![b"legacy.mp4".as_slice(), vec![9u8; 56]],
        )
        .unwrap();
        drop(old);
        let mut threads = Vec::new();
        for _ in 0..3 {
            let root = root.clone();
            threads.push(std::thread::spawn(move || {
                ResumeStore::open(&root)
                    .unwrap()
                    .load(None)
                    .unwrap()
                    .unwrap()
            }));
        }
        for thread in threads {
            let state = thread.join().unwrap();
            assert_eq!(state.speed, 1.);
            assert_eq!(state.position, 1.5);
            assert_eq!(state.stamp, vec![9; 56]);
        }
        let mut store = ResumeStore::open(&root).unwrap();
        let mut state = store.load(None).unwrap().unwrap();
        state.speed = 2.;
        store.save(&state).unwrap();
        assert_eq!(store.load(None).unwrap().unwrap().speed, 2.);
        assert_eq!(
            store
                .connection
                .query_row(
                    "SELECT count(*) FROM pragma_table_info('playback')",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            5
        );
        let before = store.load(None).unwrap();
        store.connection.execute_batch("CREATE TRIGGER reject_rate BEFORE INSERT ON playback_rates BEGIN SELECT RAISE(ABORT,'rate write fault'); END;").unwrap();
        state.position = 4.;
        state.speed = 3.;
        assert!(store.save(&state).is_err());
        assert_eq!(store.load(None).unwrap(), before);
        store
            .connection
            .execute_batch("DROP TRIGGER reject_rate")
            .unwrap();
        let legacy = Connection::open(&path).unwrap();
        legacy.execute("INSERT INTO playback VALUES(?1,?2,3.0,0,99) ON CONFLICT(path) DO UPDATE SET stamp=excluded.stamp,position=excluded.position,paused=excluded.paused,updated=excluded.updated",
            params![b"legacy.mp4".as_slice(),vec![9u8;56]]).unwrap();
        drop(legacy);
        let rolled_back = store.load(None).unwrap().unwrap();
        assert_eq!(rolled_back.position, 3.);
        assert!(!rolled_back.paused);
        assert_eq!(
            rolled_back.speed, 1.,
            "legacy write invalidates stale side-table rate"
        );
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn resume_store_is_private_bounded_and_rejects_symlinks() {
        let root = std::env::temp_dir().join(format!("jwm-video-store-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let nested = root.join("new-parent/state");
        drop(ResumeStore::open(&nested).unwrap());
        assert_eq!(
            fs::metadata(nested.parent().unwrap()).unwrap().mode() & 0o777,
            0o700
        );
        let directory = root.join("state");
        let mut store = ResumeStore::open(&directory).unwrap();
        for index in 0..140 {
            store
                .save(&SavedPlayback {
                    path: root.join(format!("{index}.mp4")),
                    stamp: vec![index as u8; 56],
                    position: index as f64,
                    paused: true,
                    speed: 1.,
                })
                .unwrap();
        }
        assert_eq!(
            store
                .connection
                .query_row("SELECT count(*) FROM playback", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            128
        );
        assert!(store.load(Some(&root.join("0.mp4"))).unwrap().is_none());
        assert_eq!(
            store
                .connection
                .query_row("SELECT count(*) FROM playback_rates", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            128
        );
        let raw = SavedPlayback {
            path: root.join(std::ffi::OsString::from_vec(vec![
                b'v', 0xff, b'.', b'm', b'p', b'4',
            ])),
            stamp: vec![7; 56],
            position: 1.25,
            paused: false,
            speed: 1.5,
        };
        store.save(&raw).unwrap();
        assert_eq!(store.load(Some(&raw.path)).unwrap(), Some(raw));
        let before = store.load(None).unwrap();
        store.connection.execute_batch("CREATE TRIGGER reject_write BEFORE INSERT ON playback BEGIN SELECT RAISE(ABORT,'injected write failure'); END;").unwrap();
        assert!(
            store
                .save(&SavedPlayback {
                    path: root.join("failure.mp4"),
                    stamp: vec![0; 56],
                    position: 2.,
                    paused: false,
                    speed: 1.
                })
                .is_err()
        );
        assert_eq!(
            store.load(None).unwrap(),
            before,
            "failed writes preserve the last committed state"
        );
        let latest = store.load(None).unwrap().unwrap();
        drop(store);
        assert_eq!(
            ResumeStore::open(&directory).unwrap().load(None).unwrap(),
            Some(latest)
        );
        assert_eq!(
            fs::metadata(directory.join("resume.sqlite3"))
                .unwrap()
                .mode()
                & 0o777,
            0o600
        );
        let alias = root.join("alias");
        symlink(&directory, &alias).unwrap();
        assert!(ResumeStore::open(&alias).is_err());
        let wrong = root.join("wrong");
        fs::create_dir(&wrong).unwrap();
        fs::set_permissions(&wrong, fs::Permissions::from_mode(0o700)).unwrap();
        symlink(
            directory.join("resume.sqlite3"),
            wrong.join("resume.sqlite3"),
        )
        .unwrap();
        assert!(ResumeStore::open(&wrong).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
