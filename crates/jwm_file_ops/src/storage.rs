use crate::{Error, Result};
use jwm_file_core::DirectoryHandle;
use rusqlite::{Connection, OpenFlags};
use rustix::{
    fd::{AsRawFd, OwnedFd},
    fs::{self, AtFlags, FileType, FlockOperation, Mode, OFlags},
    io::Errno,
    process::geteuid,
};
use std::{
    io,
    path::{Component, PathBuf},
    time::Duration,
};

const DIRECTORY: &str = "jwm-files-operations-v1";
const DATABASE: &str = "operations.sqlite3";

pub(crate) fn open(
    base: &DirectoryHandle,
    create: bool,
    read_only: bool,
) -> Result<Option<(Connection, OwnedFd, Option<OwnedFd>)>> {
    let parent = fs::openat(
        base,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let metadata = fs::fstat(&parent)?;
    if metadata.st_uid != geteuid().as_raw() || metadata.st_mode & 0o022 != 0 {
        return Err(Error::UnsafeStorage);
    }
    let created = if create {
        match fs::mkdirat(&parent, DIRECTORY, Mode::RWXU) {
            Ok(()) => true,
            Err(Errno::EXIST) => false,
            Err(error) => return Err(error.into()),
        }
    } else {
        false
    };
    let selected = match fs::openat(
        &parent,
        DIRECTORY,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(directory) => directory,
        Err(Errno::NOENT) if !create => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = fs::fstat(&selected)?;
    if metadata.st_uid != geteuid().as_raw() || metadata.st_mode & 0o077 != 0 {
        return Err(Error::UnsafeStorage);
    }
    if metadata.st_mode & 0o7777 != 0o700 {
        if !created {
            return Err(Error::UnsafeStorage);
        }
        // mkdir can inherit setgid from a private parent, and umask can
        // strip owner permissions. Normalize only the new, pinned directory.
        fs::chmodat(
            fs::CWD,
            format!("/proc/self/fd/{}", selected.as_raw_fd()),
            Mode::RWXU,
            AtFlags::empty(),
        )?;
    }
    let directory = fs::openat(
        &selected,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let metadata = fs::fstat(&directory)?;
    if metadata.st_uid != geteuid().as_raw() || metadata.st_mode & 0o7777 != 0o700 {
        return Err(Error::UnsafeStorage);
    }
    // Shared namespace ownership permits one service per desktop/display.
    // SQLite transactions coordinate writers. This lock is never evidence
    // that a recorded operation has stopped running.
    fs::flock(&directory, FlockOperation::NonBlockingLockShared)?;
    validate_artifacts(&directory)?;
    let initialization = initialization_lock(&directory, create)?;
    if create {
        match fs::openat(
            &directory,
            DATABASE,
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(file) => {
                fs::fchmod(&file, Mode::RUSR | Mode::WUSR)?;
                fs::fsync(&file)?;
            }
            Err(Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
    } else {
        match fs::statat(&directory, DATABASE, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => {}
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        }
    }
    validate_artifacts(&directory)?;
    if create {
        fs::fsync(&directory)?;
        fs::fsync(&parent)?;
    }
    let path = verified_sqlite_path(&directory)?.join(DATABASE);
    let connection = Connection::open_with_flags(
        path,
        (if read_only {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        } else {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        }) | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(Duration::from_secs(5))?;
    let snapshot = connection.unchecked_transaction()?;
    let version: i64 = snapshot.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let application: i64 = snapshot.query_row("PRAGMA application_id", [], |row| row.get(0))?;
    let tables: i64 =
        snapshot.query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))?;
    snapshot.commit()?;
    if !((version == 0 && application == 0 && tables == 0)
        || ((1..=crate::SCHEMA_VERSION).contains(&version) && application == 1246121808))
    {
        return Err(Error::UnsupportedSchema);
    }
    connection.execute_batch(
        "PRAGMA trusted_schema=OFF;
         PRAGMA foreign_keys=ON;
         PRAGMA temp_store=MEMORY;
         PRAGMA synchronous=FULL;",
    )?;
    if !read_only {
        connection.execute_batch("PRAGMA journal_size_limit=4194304; PRAGMA wal_autocheckpoint=128; PRAGMA max_page_count=16384;")?;
    }
    let mode_query = if read_only {
        "PRAGMA journal_mode"
    } else {
        "PRAGMA journal_mode=WAL"
    };
    let mode: String = connection.query_row(mode_query, [], |row| row.get(0))?;
    if mode != "wal" {
        return Err(Error::UnsafeStorage);
    }
    validate_artifacts(&directory)?;
    if !read_only {
        fs::fsync(&directory)?;
    }
    Ok(Some((connection, directory, initialization)))
}

fn validate_artifacts(directory: &OwnedFd) -> Result<()> {
    let mut count = 0;
    for entry in fs::Dir::read_from(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        count += 1;
        if count > 7 {
            return Err(Error::UnsafeStorage);
        }
        if name.to_bytes() == crate::move_tree_retirement::DIRECTORY.as_bytes() {
            crate::move_tree_retirement::validate_namespace(directory)?;
            continue;
        }
        if name.to_bytes() == crate::lease::DIRECTORY.as_bytes() {
            crate::lease::validate_existing_directory(directory)?;
            continue;
        }
        if !matches!(
            name.to_bytes(),
            b"initialization.lock"
                    | b"operations.sqlite3"
                    | b"operations.sqlite3-wal"
                    | b"operations.sqlite3-shm"
                    // SQLite can leave its rollback journal if the first
                    // switch into WAL mode is interrupted.
                    | b"operations.sqlite3-journal"
        ) {
            return Err(Error::UnsafeStorage);
        }
        let metadata = match fs::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(metadata) => metadata,
            Err(Errno::NOENT) => continue, // A cooperating SQLite client closed a sidecar.
            Err(error) => return Err(error.into()),
        };
        if FileType::from_raw_mode(metadata.st_mode) != FileType::RegularFile
            || metadata.st_uid != geteuid().as_raw()
            || metadata.st_mode & 0o7777 != 0o600
            || metadata.st_nlink != 1
        {
            return Err(Error::UnsafeStorage);
        }
    }
    Ok(())
}

impl From<Errno> for Error {
    fn from(value: Errno) -> Self {
        Self::Io(io::Error::from(value))
    }
}

// SQLite's NOFOLLOW policy rejects even intentional /proc/self/fd links.
// Its stock Unix VFS needs a pathname. Validate the complete resolved ancestry
// so another UID cannot rebind it after validation. Same-UID mutation is outside
// this boundary, as it is for SQLite's own WAL/SHM pathname handling.
fn verified_sqlite_path(directory: &OwnedFd) -> Result<PathBuf> {
    let path = std::fs::read_link(format!("/proc/self/fd/{}", directory.as_raw_fd()))?;
    if !path.is_absolute() {
        return Err(Error::UnsafeStorage);
    }
    let mut current = fs::open(
        "/",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    validate_ancestor(&current)?;
    for component in path.components() {
        let name = match component {
            Component::RootDir => continue,
            Component::Normal(name) => name,
            _ => return Err(Error::UnsafeStorage),
        };
        current = fs::openat(
            &current,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        validate_ancestor(&current)?;
    }
    let held = fs::fstat(directory)?;
    let resolved = fs::fstat(&current)?;
    if held.st_dev != resolved.st_dev || held.st_ino != resolved.st_ino {
        return Err(Error::UnsafeStorage);
    }
    Ok(path)
}

fn validate_ancestor(directory: &OwnedFd) -> Result<()> {
    let metadata = fs::fstat(directory)?;
    let trusted_owner = metadata.st_uid == 0 || metadata.st_uid == geteuid().as_raw();
    let protected =
        metadata.st_mode & 0o022 == 0 || (metadata.st_uid == 0 && metadata.st_mode & 0o1000 != 0);
    if !trusted_owner || !protected {
        return Err(Error::UnsafeStorage);
    }
    Ok(())
}

// SQLite's first journal-mode switch can return BUSY without its busy handler.
// Serialize only connection initialization, not filesystem staging or lifetime
// ownership, with a separate private lock shared by all service instances.
fn initialization_lock(directory: &OwnedFd, create: bool) -> Result<Option<OwnedFd>> {
    let file = if create {
        match fs::openat(
            directory,
            "initialization.lock",
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(file) => {
                fs::fchmod(&file, Mode::RUSR | Mode::WUSR)?;
                file
            }
            Err(Errno::EXIST) => fs::openat(
                directory,
                "initialization.lock",
                OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?,
            Err(error) => return Err(error.into()),
        }
    } else {
        match fs::openat(
            directory,
            "initialization.lock",
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(file) => file,
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        }
    };
    if create {
        // A cooperating writer may still be syncing a new or migrated database.
        // Let the kernel queue writers until that initialization releases its fd.
        rustix::io::retry_on_intr(|| fs::flock(&file, FlockOperation::LockExclusive))?;
        return Ok(Some(file));
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match fs::flock(&file, FlockOperation::NonBlockingLockShared) {
            Ok(()) => return Ok(Some(file)),
            Err(Errno::WOULDBLOCK) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5))
            }
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{OperationStore, tests::Fixture};
    use std::sync::{Arc, Barrier, mpsc};

    #[test]
    fn existing_noncanonical_namespace_is_not_changed() {
        let fixture = Fixture::new();
        let base = fixture.base();
        fs::mkdirat(&base, DIRECTORY, Mode::RWXU).unwrap();
        let path = fixture.0.join(DIRECTORY);
        for mode in [0o2700, 0o750] {
            let dir = std::fs::File::open(&path).unwrap();
            fs::fchmod(&dir, Mode::from_bits_truncate(mode)).unwrap();
            assert!(matches!(
                OperationStore::open(&base),
                Err(Error::UnsafeStorage)
            ));
            assert_eq!(fs::fstat(&dir).unwrap().st_mode & 0o7777, mode);
            assert!(!fixture.database().exists());
        }
    }

    #[test]
    fn first_writer_waits_for_a_slow_database_initializer() {
        let fixture = Fixture::new();
        let base = fixture.base();
        fs::mkdirat(&base, DIRECTORY, Mode::RWXU).unwrap();
        let directory = fs::openat(
            &base,
            DIRECTORY,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        let guard = initialization_lock(&directory, true).unwrap().unwrap();
        let started = Arc::new(Barrier::new(2));
        let worker_started = started.clone();
        let (send, receive) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            worker_started.wait();
            let result =
                OperationStore::open(&base).and_then(|mut store| store.issue_request_key());
            send.send(result).unwrap();
        });
        started.wait();
        let waiting = receive.recv_timeout(Duration::from_millis(5_500));
        drop(guard);
        assert!(matches!(waiting, Err(mpsc::RecvTimeoutError::Timeout)));
        receive
            .recv_timeout(Duration::from_secs(15))
            .unwrap()
            .unwrap();
        worker.join().unwrap();
    }
}
