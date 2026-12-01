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
        let connection = Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
                | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|error| error.to_string())?;
        if stamp(&file.metadata().map_err(|error| error.to_string())?)
            != stamp(&fs::metadata(&path).map_err(|error| error.to_string())?)
        {
            return Err("Resume database changed while opening".into());
        }
        connection
            .busy_timeout(Duration::from_millis(200))
            .map_err(|error| error.to_string())?;
        connection
            .execute_batch(
                "PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA max_page_count=512;
            CREATE TABLE IF NOT EXISTS playback(path BLOB PRIMARY KEY CHECK(length(path)<=4096),
            stamp BLOB NOT NULL CHECK(length(stamp)=56), position REAL NOT NULL CHECK(position>=0),
            paused INTEGER NOT NULL, updated INTEGER NOT NULL);",
            )
            .map_err(|error| error.to_string())?;
        if connection
            .query_row("PRAGMA page_count", [], |row| row.get::<_, i64>(0))
            .map_err(|error| error.to_string())?
            > 512
        {
            return Err("Resume database exceeds its page limit".into());
        }
        Ok(Self { connection })
    }

    pub fn save(&mut self, state: &SavedPlayback) -> Result<(), String> {
        if !state.position.is_finite() || state.position < 0. {
            return Err("Invalid resume position".into());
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
        transaction.execute("INSERT INTO playback VALUES(?1,?2,?3,?4,?5)
            ON CONFLICT(path) DO UPDATE SET stamp=excluded.stamp,position=excluded.position,paused=excluded.paused,updated=excluded.updated",
            params![state.path.as_os_str().as_bytes(), state.stamp, state.position, state.paused, updated]).map_err(|error| error.to_string())?;
        transaction.execute("DELETE FROM playback WHERE path IN (SELECT path FROM playback ORDER BY updated DESC,path LIMIT -1 OFFSET 128)", []).map_err(|error| error.to_string())?;
        transaction.commit().map_err(|error| error.to_string())
    }

    pub fn load(&self, path: Option<&Path>) -> Result<Option<SavedPlayback>, String> {
        let row = |row: &rusqlite::Row<'_>| {
            Ok(SavedPlayback {
                path: PathBuf::from(std::ffi::OsString::from_vec(row.get(0)?)),
                stamp: row.get(1)?,
                position: row.get(2)?,
                paused: row.get(3)?,
            })
        };
        match path {
            Some(path) => self.connection.query_row("SELECT path,stamp,position,paused FROM playback WHERE path=?1",
                params![path.as_os_str().as_bytes()], row).optional(),
            None => self.connection.query_row("SELECT path,stamp,position,paused FROM playback ORDER BY updated DESC,path LIMIT 1", [], row).optional(),
        }.map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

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
        let raw = SavedPlayback {
            path: root.join(std::ffi::OsString::from_vec(vec![
                b'v', 0xff, b'.', b'm', b'p', b'4',
            ])),
            stamp: vec![7; 56],
            position: 1.25,
            paused: false,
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
                    paused: false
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
