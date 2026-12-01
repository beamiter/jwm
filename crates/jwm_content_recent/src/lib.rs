//! Private, opt-in recent content shared by the native applications and Files.
use jwm_content_core::FileVersion;
use rustix::{
    fd::{AsRawFd, OwnedFd},
    fs::{self, AtFlags, FileType, FlockOperation, Mode, OFlags},
    io::Errno,
    process::geteuid,
    time::{ClockId, clock_gettime},
};
use std::{
    ffi::OsString,
    fs::File,
    io::{self, ErrorKind, Read, Write},
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Component, Path, PathBuf},
    sync::{OnceLock, mpsc},
    time::{Duration, Instant},
};

const DIRECTORY: &str = "jwm-content-recent";
const RECORD: &str = "recent-v1";
const PENDING: &str = "recent-v1.pending";
const MAGIC: &[u8; 8] = b"JWMRCNT1";
const MAX_ENTRIES: usize = 64;
const MAX_PATH: usize = 4096;
const ENTRY_HEADER: usize = 75;
const MAX_RECORD: usize = 42 + MAX_ENTRIES * (ENTRY_HEADER + MAX_PATH);
const DIR: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);
const PIN: OFlags = OFlags::PATH.union(OFlags::CLOEXEC);
const PRIVATE_FILE: Mode = Mode::RUSR.union(Mode::WUSR);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Kind {
    Image = 1,
    Music,
    Note,
    Video,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    path: PathBuf,
    kind: Kind,
    version: [u8; 56],
    opened_at: u128,
}

impl Entry {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// Pin the known version without reading it or opening a special file.
    fn pin(&self) -> io::Result<File> {
        let file = File::from(fs::open(&self.path, PIN, Mode::empty())?);
        let metadata = file.metadata()?;
        if !metadata.is_file() || FileVersion::from(&metadata).cache_key_bytes() != self.version {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "recent file changed",
            ));
        }
        Ok(file)
    }
}

#[derive(Default)]
pub struct Snapshot {
    boot: [u8; 16],
    enabled_since: u128,
    pub entries: Vec<Entry>,
}

impl Snapshot {
    pub fn enabled(&self) -> bool {
        self.enabled_since != 0
    }
}

/// Construct without opening state, so callers can send it to a worker.
pub struct Store {
    root: PathBuf,
    default_root: bool,
}

impl Store {
    pub fn from_environment() -> io::Result<Self> {
        let absolute = |name| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        };
        if let Some(root) = absolute("XDG_STATE_HOME") {
            return Ok(Self {
                root,
                default_root: false,
            });
        }
        let home = absolute("HOME")
            .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "no absolute home directory"))?;
        Ok(Self {
            root: home,
            default_root: true,
        })
    }

    /// Read the currently enabled history. Missing state defaults to disabled.
    pub fn snapshot(&self) -> io::Result<Snapshot> {
        match self.directory(false) {
            Ok(dir) => read_snapshot(&dir),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Snapshot::default()),
            Err(error) => Err(error),
        }
    }

    /// Verify that a row still belongs to the current history and pin its source.
    pub fn confirm(&self, entry: &Entry) -> io::Result<File> {
        if !self.snapshot()?.entries.iter().any(|current| {
            current.path == entry.path
                && current.kind == entry.kind
                && current.version == entry.version
        }) {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                "recent entry was cleared",
            ));
        }
        entry.pin()
    }

    /// Set the opt-in. Turning it off removes the previous paths atomically.
    pub fn set_enabled(&self, enabled: bool) -> io::Result<Snapshot> {
        let boot = if enabled { boot_id()? } else { [0; 16] };
        self.update(enabled, |mut snapshot| {
            if enabled != snapshot.enabled() {
                snapshot.entries.clear();
                snapshot.boot = boot;
                snapshot.enabled_since = if enabled { now().max(1) } else { 0 };
            }
            snapshot
        })
    }

    /// Remove all paths while preserving the opt-in.
    pub fn clear(&self) -> io::Result<Snapshot> {
        let boot = boot_id()?;
        self.update(false, |mut snapshot| {
            snapshot.entries.clear();
            if snapshot.enabled() {
                snapshot.boot = boot;
                snapshot.enabled_since = now().max(1);
            }
            snapshot
        })
    }

    fn update(
        &self,
        create: bool,
        update: impl FnOnce(Snapshot) -> Snapshot,
    ) -> io::Result<Snapshot> {
        let dir = match self.directory(create) {
            Ok(dir) => dir,
            Err(error) if !create && error.kind() == ErrorKind::NotFound => {
                return Ok(Snapshot::default());
            }
            Err(error) => return Err(error),
        };
        lock(&dir)?;
        let previous = match read_snapshot(&dir) {
            Ok(snapshot) => snapshot,
            Err(error) if error.kind() == ErrorKind::InvalidData => Snapshot::default(),
            Err(error) => return Err(error),
        };
        let updated = update(previous);
        write_snapshot(&dir, &updated)?;
        Ok(updated)
    }

    fn record(&self, entry: Entry) -> io::Result<()> {
        let dir = match self.directory(false) {
            Ok(dir) => dir,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        lock(&dir)?;
        let mut current = read_snapshot(&dir)?;
        if !current.enabled() {
            return Ok(());
        }
        let boot = boot_id()?;
        if current.boot != boot {
            // Retain the prior boot's order behind every current-boot entry.
            current.boot = boot;
            current.enabled_since = 1;
            for entry in &mut current.entries {
                entry.opened_at = 0;
            }
        }
        if entry.opened_at < current.enabled_since {
            return Ok(());
        }
        let _pinned = entry.pin()?;
        if current
            .entries
            .iter()
            .any(|existing| existing.path == entry.path && existing.opened_at > entry.opened_at)
        {
            return Ok(());
        }
        current
            .entries
            .retain(|existing| existing.path != entry.path);
        let position = current
            .entries
            .partition_point(|existing| existing.opened_at > entry.opened_at);
        current.entries.insert(position, entry);
        current.entries.truncate(MAX_ENTRIES);
        write_snapshot(&dir, &current)
    }

    fn directory(&self, create: bool) -> io::Result<OwnedFd> {
        let mut dir = match absolute_directory(&self.root) {
            Ok(dir) => dir,
            Err(error) if create && !self.default_root && error.kind() == ErrorKind::NotFound => {
                let parent = absolute_directory(self.root.parent().ok_or_else(invalid)?)?;
                owned_directory(&parent, false)?;
                child(
                    &parent,
                    self.root.file_name().ok_or_else(invalid)?,
                    true,
                    false,
                )?
            }
            Err(error) => return Err(error),
        };
        owned_directory(&dir, false)?;
        if self.default_root {
            for name in [".local", "state"] {
                dir = child(&dir, name.as_ref(), create, false)?;
            }
        }
        child(&dir, DIRECTORY.as_ref(), create, true)
    }
}

fn absolute_directory(path: &Path) -> io::Result<OwnedFd> {
    if !path.is_absolute() {
        return Err(invalid());
    }
    let mut dir = fs::open("/", DIR, Mode::empty())?;
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => dir = fs::openat(&dir, name, DIR, Mode::empty())?,
            _ => return Err(invalid()),
        }
    }
    Ok(dir)
}

fn child(
    parent: &OwnedFd,
    name: &std::ffi::OsStr,
    create: bool,
    private: bool,
) -> io::Result<OwnedFd> {
    if create {
        match fs::mkdirat(parent, name, Mode::RWXU) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
    }
    let dir = fs::openat(parent, name, DIR, Mode::empty())?;
    owned_directory(&dir, private)?;
    Ok(dir)
}

fn owned_directory(dir: &OwnedFd, private: bool) -> io::Result<()> {
    let stat = fs::fstat(dir)?;
    if stat.st_uid != geteuid().as_raw()
        || if private {
            stat.st_mode & 0o777 != 0o700
        } else {
            stat.st_mode & 0o022 != 0
        }
    {
        return Err(insecure());
    }
    Ok(())
}

fn lock(dir: &OwnedFd) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match fs::flock(dir, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(()),
            Err(Errno::WOULDBLOCK | Errno::INTR) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn private_record(dir: &OwnedFd, name: &str) -> io::Result<OwnedFd> {
    let fd = fs::openat(dir, name, PIN | OFlags::NOFOLLOW, Mode::empty())?;
    let stat = fs::fstat(&fd)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_uid != geteuid().as_raw()
        || stat.st_mode & 0o777 != 0o600
        || stat.st_nlink != 1
    {
        return Err(insecure());
    }
    Ok(fd)
}

fn read_snapshot(dir: &OwnedFd) -> io::Result<Snapshot> {
    let pinned = match private_record(dir, RECORD) {
        Ok(fd) => fd,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Snapshot::default()),
        Err(error) => return Err(error),
    };
    let file = fs::open(
        format!("/proc/self/fd/{}", pinned.as_raw_fd()),
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?;
    let mut bytes = Vec::new();
    File::from(file)
        .take(MAX_RECORD as u64 + 1)
        .read_to_end(&mut bytes)?;
    decode(&bytes)
}

fn write_snapshot(dir: &OwnedFd, snapshot: &Snapshot) -> io::Result<()> {
    match private_record(dir, PENDING) {
        Ok(_) => fs::unlinkat(dir, PENDING, AtFlags::empty())?,
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let fd = fs::openat(
        dir,
        PENDING,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        PRIVATE_FILE,
    )?;
    let mut file = File::from(fd);
    fs::fchmod(&file, PRIVATE_FILE)?;
    file.write_all(&encode(snapshot))?;
    file.sync_all()?;
    fs::renameat(dir, PENDING, dir, RECORD)?;
    fs::fsync(dir)?;
    Ok(())
}

fn invalid() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "invalid recent content history")
}

fn insecure() -> io::Error {
    io::Error::new(
        ErrorKind::PermissionDenied,
        "recent content state is not private",
    )
}

fn checked_path(path: PathBuf) -> io::Result<PathBuf> {
    if !path.is_absolute()
        || path.as_os_str().as_bytes().len() > MAX_PATH
        || path.file_name().is_none_or(|name| name.is_empty())
        || path.components().any(|part| part == Component::ParentDir)
        || path.as_os_str().as_bytes().contains(&0)
    {
        return Err(invalid());
    }
    Ok(path)
}

fn encode(snapshot: &Snapshot) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend(MAGIC);
    bytes.extend(snapshot.boot);
    bytes.extend(snapshot.enabled_since.to_le_bytes());
    bytes.extend((snapshot.entries.len() as u16).to_le_bytes());
    for entry in &snapshot.entries {
        let path = entry.path.as_os_str().as_bytes();
        bytes.push(entry.kind as u8);
        bytes.extend(entry.version);
        bytes.extend(entry.opened_at.to_le_bytes());
        bytes.extend((path.len() as u16).to_le_bytes());
        bytes.extend(path);
    }
    bytes
}

fn decode(mut bytes: &[u8]) -> io::Result<Snapshot> {
    if bytes.len() > MAX_RECORD || bytes.split_off(..8) != Some(MAGIC.as_slice()) {
        return Err(invalid());
    }
    let boot = bytes
        .split_off(..16)
        .and_then(|part| <[u8; 16]>::try_from(part).ok())
        .ok_or_else(invalid)?;
    let read_epoch = bytes
        .split_off(..16)
        .and_then(|part| <[u8; 16]>::try_from(part).ok());
    let enabled_since = u128::from_le_bytes(read_epoch.ok_or_else(invalid)?);
    let read_count = bytes
        .split_off(..2)
        .and_then(|part| <[u8; 2]>::try_from(part).ok());
    let count = usize::from(u16::from_le_bytes(read_count.ok_or_else(invalid)?));
    if count > MAX_ENTRIES || (enabled_since == 0 && count != 0) {
        return Err(invalid());
    }
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let (header, remaining) = bytes.split_at_checked(ENTRY_HEADER).ok_or_else(invalid)?;
        let kind = match header[0] {
            1 => Kind::Image,
            2 => Kind::Music,
            3 => Kind::Note,
            4 => Kind::Video,
            _ => return Err(invalid()),
        };
        let version = header[1..57].try_into().map_err(|_| invalid())?;
        let opened_at = u128::from_le_bytes(header[57..73].try_into().map_err(|_| invalid())?);
        let length = usize::from(u16::from_le_bytes([header[73], header[74]]));
        let (raw_path, rest) = remaining.split_at_checked(length).ok_or_else(invalid)?;
        let path = checked_path(PathBuf::from(OsString::from_vec(raw_path.to_vec())))?;
        entries.push(Entry {
            path,
            kind,
            version,
            opened_at,
        });
        bytes = rest;
    }
    if !bytes.is_empty()
        || entries
            .windows(2)
            .any(|pair| pair[0].opened_at < pair[1].opened_at)
    {
        return Err(invalid());
    }
    Ok(Snapshot {
        boot,
        enabled_since,
        entries,
    })
}

fn now() -> u128 {
    let elapsed = clock_gettime(ClockId::Boottime);
    elapsed.tv_sec as u128 * 1_000_000_000 + elapsed.tv_nsec as u128
}

fn boot_id() -> io::Result<[u8; 16]> {
    static BOOT: OnceLock<Option<[u8; 16]>> = OnceLock::new();
    BOOT.get_or_init(|| {
        let raw = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
        let compact = raw.trim().replace('-', "");
        if compact.len() != 32 || !compact.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let mut id = [0; 16];
        for (index, byte) in id.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&compact[index * 2..index * 2 + 2], 16).ok()?;
        }
        Some(id)
    })
    .ok_or_else(|| io::Error::new(ErrorKind::Unsupported, "Linux boot identity is unavailable"))
}

enum Observed {
    Version(FileVersion),
    Opened(File),
}

struct Event {
    path: PathBuf,
    kind: Kind,
    observed: Observed,
    occurred: u128,
}

impl Event {
    fn run(self, store: &Store) -> io::Result<()> {
        let version = match self.observed {
            Observed::Version(version) => version,
            Observed::Opened(file) => FileVersion::from(&file.metadata()?),
        };
        let path = checked_path(std::path::absolute(self.path)?)?;
        store.record(Entry {
            path,
            kind: self.kind,
            version: version.cache_key_bytes(),
            opened_at: self.occurred,
        })
    }
}

enum Message {
    Record(Event),
    Flush(mpsc::Sender<()>),
}

static WORKER: OnceLock<Option<mpsc::SyncSender<Message>>> = OnceLock::new();

fn submit(path: PathBuf, kind: Kind, observed: Observed) -> bool {
    let occurred = now();
    let worker = WORKER.get_or_init(|| {
        let store = Store::from_environment().ok()?;
        let (send, receive) = mpsc::sync_channel::<Message>(24);
        std::thread::Builder::new()
            .name("jwm-recent-content".into())
            .spawn(move || {
                for message in receive {
                    match message {
                        Message::Record(event) => {
                            let _ = event.run(&store);
                        }
                        Message::Flush(complete) => {
                            let _ = complete.send(());
                        }
                    }
                }
            })
            .ok()?;
        Some(send)
    });
    worker.as_ref().is_some_and(|worker| {
        worker
            .try_send(Message::Record(Event {
                path,
                kind,
                observed,
                occurred,
            }))
            .is_ok()
    })
}

/// Report an accepted local open without doing filesystem work on the caller.
pub fn publish(path: PathBuf, kind: Kind, version: FileVersion) -> bool {
    submit(path, kind, Observed::Version(version))
}

/// Report the actual descriptor selected by an application with a live source.
pub fn publish_opened(path: PathBuf, kind: Kind, file: File) -> bool {
    submit(path, kind, Observed::Opened(file))
}

/// Let accepted events finish on normal process exit without an unbounded wait.
pub fn flush_pending() {
    let Some(worker) = WORKER.get().and_then(Option::as_ref) else {
        return;
    };
    let (send, receive) = mpsc::channel();
    let mut request = Message::Flush(send);
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match worker.try_send(request) {
            Ok(()) => {
                let _ = receive.recv_timeout(deadline.saturating_duration_since(Instant::now()));
                return;
            }
            Err(mpsc::TrySendError::Full(pending)) if Instant::now() < deadline => {
                request = pending;
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "jwm-recent-test-{}-{}-{}",
                std::process::id(),
                now(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .unwrap();
            Self(path)
        }

        fn store(&self) -> Store {
            Store {
                root: self.0.join("state"),
                default_root: false,
            }
        }

        fn source(&self, name: impl AsRef<Path>, kind: Kind, opened_at: u128) -> Entry {
            let path = self.0.join(name);
            std::fs::write(&path, b"owned source").unwrap();
            let version = FileVersion::from(&path.metadata().unwrap()).cache_key_bytes();
            Entry {
                path,
                kind,
                version,
                opened_at,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn disabled_has_no_side_effect_and_clear_cannot_be_undone_by_queued_events() {
        let fixture = Fixture::new();
        let store = fixture.store();
        let early = fixture.source("early.md", Kind::Note, now());
        store.record(early.clone()).unwrap();
        assert!(!store.snapshot().unwrap().enabled());
        assert!(!store.root.exists());
        assert!(store.set_enabled(true).unwrap().enabled());
        store.record(early.clone()).unwrap();
        assert!(store.snapshot().unwrap().entries.is_empty());
        let current = fixture.source("current.md", Kind::Note, now());
        store.record(current.clone()).unwrap();
        assert_eq!(
            store.snapshot().unwrap().entries.as_slice(),
            std::slice::from_ref(&current)
        );
        assert!(store.confirm(&current).is_ok());
        assert!(store.clear().unwrap().enabled());
        assert!(store.confirm(&current).is_err());
        store.record(current.clone()).unwrap();
        assert!(store.snapshot().unwrap().entries.is_empty());
        let later = fixture.source("late.mp4", Kind::Video, now());
        store.record(later).unwrap();
        assert_eq!(store.snapshot().unwrap().entries.len(), 1);
        assert!(!store.set_enabled(false).unwrap().enabled());
        assert!(store.snapshot().unwrap().entries.is_empty());
    }

    #[test]
    fn bounds_and_orders_concurrent_commits_and_deduplicates_a_native_path() {
        let fixture = Fixture::new();
        let store = fixture.store();
        let since = store.set_enabled(true).unwrap().enabled_since;
        let entries = (0..(MAX_ENTRIES + 4))
            .map(|index| {
                fixture.source(
                    format!("frame{index:02}.png"),
                    Kind::Image,
                    since + index as u128,
                )
            })
            .collect::<Vec<_>>();
        std::thread::scope(|scope| {
            for group in entries.chunks(17) {
                let store = &store;
                scope.spawn(move || {
                    for entry in group.iter().rev() {
                        store.record(entry.clone()).unwrap();
                    }
                });
            }
        });
        let base = store.snapshot().unwrap().entries;
        assert_eq!(base, entries[4..].iter().rev().cloned().collect::<Vec<_>>());
        let mut newest = entries[12].clone();
        newest.opened_at = since + 1000;
        store.record(newest.clone()).unwrap();
        store.record(entries[12].clone()).unwrap();
        let latest = store.snapshot().unwrap().entries;
        assert_eq!(latest[0], newest);
        assert_eq!(latest.len(), MAX_ENTRIES);
        assert_eq!(
            latest.iter().filter(|e| e.path() == newest.path()).count(),
            1
        );
    }

    #[test]
    fn reread_rejects_replacement_and_preserves_non_utf8_filenames() {
        let fixture = Fixture::new();
        let store = fixture.store();
        store.set_enabled(true).unwrap();
        let name = PathBuf::from(OsString::from_vec(b"note\xff.md".to_vec()));
        let original = fixture.source(&name, Kind::Note, now());
        store.record(original.clone()).unwrap();
        assert_eq!(
            store.snapshot().unwrap().entries.as_slice(),
            std::slice::from_ref(&original)
        );
        assert!(store.confirm(&original).is_ok());
        let replacement = fixture.source("replacement", Kind::Note, now());
        std::fs::rename(replacement.path(), original.path()).unwrap();
        assert_eq!(
            store.confirm(&original).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        assert!(store.record(original).is_err());
    }

    #[test]
    fn a_new_boot_accepts_new_events_ahead_of_the_previous_boot() {
        let fixture = Fixture::new();
        let store = fixture.store();
        let mut previous = store.set_enabled(true).unwrap();
        previous.boot[0] ^= 0xff;
        previous.enabled_since = u128::MAX - 1;
        let older = fixture.source("previous.webp", Kind::Image, u128::MAX);
        previous.entries.push(older.clone());
        let directory = store.directory(false).unwrap();
        write_snapshot(&directory, &previous).unwrap();
        let current = fixture.source("current.wav", Kind::Music, now());
        store.record(current.clone()).unwrap();
        let entries = store.snapshot().unwrap().entries;
        assert_eq!(entries[0], current);
        assert_eq!(entries[1].path(), older.path());
        assert!(store.confirm(&older).is_ok());
    }

    #[test]
    fn invalid_private_state_can_be_reset_without_following_symlinks() {
        let fixture = Fixture::new();
        let store = fixture.store();
        store.set_enabled(true).unwrap();
        let dir = store.root.join(DIRECTORY);
        let record = dir.join(RECORD);
        let pending = dir.join(PENDING);
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(
            record.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::write(&record, b"truncated record").unwrap();
        assert_eq!(
            store.snapshot().err().unwrap().kind(),
            ErrorKind::InvalidData
        );
        assert!(store.set_enabled(true).unwrap().entries.is_empty());
        let external = fixture.source("outside.md", Kind::Note, now());
        symlink(external.path(), &pending).unwrap();
        assert_eq!(
            store.clear().err().unwrap().kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(std::fs::read(external.path()).unwrap(), b"owned source");
        std::fs::remove_file(&pending).unwrap();
        std::fs::remove_file(&record).unwrap();
        symlink(external.path(), &record).unwrap();
        assert_eq!(
            store.snapshot().err().unwrap().kind(),
            ErrorKind::PermissionDenied
        );
        assert!(store.set_enabled(false).is_err());
        assert_eq!(std::fs::read(external.path()).unwrap(), b"owned source");
    }
}
