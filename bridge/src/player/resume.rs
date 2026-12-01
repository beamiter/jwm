//! Local playback positions, bound to the exact file version last opened.
use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Identity {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: i64,
    mtime_ns: i64,
    ctime: i64,
    ctime_ns: i64,
}
impl Identity {
    fn read(path: &Path) -> Option<Self> {
        let m = std::fs::metadata(path).ok()?;
        m.is_file().then(|| Self {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            mtime: m.mtime(),
            mtime_ns: m.mtime_nsec(),
            ctime: m.ctime(),
            ctime_ns: m.ctime_nsec(),
        })
    }
}
#[derive(Serialize, Deserialize)]
struct Record {
    path: PathBuf,
    identity: Identity,
    position_us: i64,
}
pub(super) struct Store {
    directory: PathBuf,
    current: Option<Record>,
}
impl Store {
    pub fn for_user() -> Option<Self> {
        let root = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state"))
            })?;
        Self::new(root.join("jwm/player/video"))
    }
    pub fn new(directory: PathBuf) -> Option<Self> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)
            .ok()?;
        let m = std::fs::symlink_metadata(&directory).ok()?;
        if !m.is_dir() || m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o077 != 0 {
            return None;
        }
        Some(Self {
            directory,
            current: None,
        })
    }
    fn filename(&self, path: &Path) -> PathBuf {
        let mut hash = DefaultHasher::new();
        path.hash(&mut hash);
        self.directory.join(format!("{:016x}.json", hash.finish()))
    }
    pub fn activate(&mut self, path: &str) -> Option<i64> {
        self.current = None;
        let path = std::fs::canonicalize(path).ok()?;
        let identity = Identity::read(&path)?;
        let mut bytes = Vec::new();
        let saved = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.filename(&path))
            .ok()
            .and_then(|file| {
                if !file.metadata().ok()?.is_file() {
                    return None;
                }
                file.take(16385).read_to_end(&mut bytes).ok()?;
                (bytes.len() <= 16384)
                    .then(|| serde_json::from_slice::<Record>(&bytes).ok())
                    .flatten()
            });
        let position = saved
            .filter(|r| r.path == path && r.identity == identity && r.position_us > 0)
            .map(|r| r.position_us);
        self.current = Some(Record {
            path,
            identity,
            position_us: 0,
        });
        position
    }
    pub fn save(&mut self, position_us: i64) {
        let Some(record) = &self.current else {
            return;
        };
        if position_us <= 0 || Identity::read(&record.path).as_ref() != Some(&record.identity) {
            return;
        }
        let record = Record {
            path: record.path.clone(),
            identity: record.identity.clone(),
            position_us,
        };
        let Ok(bytes) = serde_json::to_vec(&record) else {
            return;
        };
        let target = self.filename(&record.path);
        let temporary = target.with_extension(format!("{}.tmp", std::process::id()));
        let result = (|| -> std::io::Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            std::fs::rename(&temporary, &target)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        let mut entries: Vec<_> = std::fs::read_dir(&self.directory)
            .into_iter()
            .flatten()
            .take(1024)
            .filter_map(Result::ok)
            .filter(|e| {
                let name = e.file_name();
                let Some(name) = name.to_str() else {
                    return false;
                };
                name.len() == 21
                    && name.ends_with(".json")
                    && name[..16].bytes().all(|b| b.is_ascii_hexdigit())
            })
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
            .collect();
        entries.sort_by_key(|(time, _)| *time);
        let excess = entries.len().saturating_sub(512);
        for (_, path) in entries.into_iter().take(excess) {
            let _ = std::fs::remove_file(path);
        }
    }
    pub fn deactivate(&mut self) {
        self.current = None;
    }
    pub fn finished(&mut self) {
        if let Some(record) = self.current.take() {
            let _ = std::fs::remove_file(self.filename(&record.path));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resume_requires_the_same_file_version_and_completed_files_are_removed() {
        let root = std::env::temp_dir().join(format!("jwm-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut store = Store::new(root.join("state")).unwrap();
        let path = root.join("movie.mp4");
        std::fs::write(&path, b"version one").unwrap();
        let name = path.to_str().unwrap();
        assert_eq!(store.activate(name), None);
        store.save(2_000_000);
        assert_eq!(store.activate(name), Some(2_000_000));
        store.deactivate();
        store.save(9_000_000);
        assert_eq!(store.activate(name), Some(2_000_000));
        std::fs::write(&path, b"replacement").unwrap();
        store.save(3_000_000);
        assert_eq!(store.activate(name), None);
        store.save(4_000_000);
        assert_eq!(store.activate(name), Some(4_000_000));
        store.finished();
        assert_eq!(store.activate(name), None);
        std::fs::remove_dir_all(root).unwrap();
    }
}
