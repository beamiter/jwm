//! Cancellable, descriptor-anchored usage of one selected directory's own mount.
use crate::{Cancellation, DirectoryHandle, FileIdentity};
use rustix::{
    fs::{self, Dir, Mode, OFlags, ResolveFlags},
    io::Errno,
};
use std::{
    collections::HashSet,
    ffi::OsStr,
    fmt, io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

const MAX_ENTRIES: u64 = 1_000_000;
const MAX_PENDING: usize = 8_192;
const MAX_DEPTH: usize = 128;
const MAX_PATH: usize = 4_096;
const WITHIN_ROOT: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_SYMLINKS)
    .union(ResolveFlags::NO_XDEV);

/// Observed descendants on the selected mount. The root itself is excluded.
/// File names are counted individually, while regular-file byte totals count
/// each device/inode once, including hard links with several names.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DirectoryUsage {
    pub files: u64,
    pub directories: u64,
    pub symlinks: u64,
    pub other: u64,
    pub logical_bytes: u64,
    /// Regular-file blocks reported by the filesystem, in bytes. Shared
    /// extents, compression, directory storage and metadata are not measured.
    pub allocated_bytes: u64,
    pub skipped: u64,
    pub excluded_mounts: u64,
    /// An observed read failure, concurrent directory change or resource cap
    /// means the totals are a partial observation.
    pub incomplete: bool,
}

#[derive(Debug)]
pub enum DirectoryUsageError {
    Cancelled,
    RootChanged,
    Io(io::Error),
}

impl fmt::Display for DirectoryUsageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("directory usage was cancelled"),
            Self::RootChanged => f.write_str("selected directory changed"),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for DirectoryUsageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for DirectoryUsageError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

fn check(cancel: &Cancellation) -> Result<(), DirectoryUsageError> {
    cancel.check().map_err(|_| DirectoryUsageError::Cancelled)
}

fn identity(stat: &fs::Stat) -> FileIdentity {
    FileIdentity {
        device: stat.st_dev,
        inode: stat.st_ino,
    }
}

fn version(stat: &fs::Stat) -> [i128; 4] {
    [
        stat.st_mtime as i128,
        stat.st_mtime_nsec as i128,
        stat.st_ctime as i128,
        stat.st_ctime_nsec as i128,
    ]
}

fn open_root(path: &Path) -> io::Result<DirectoryHandle> {
    DirectoryHandle::from_directory_fd(fs::open(
        path,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
}

fn root_error(error: io::Error) -> DirectoryUsageError {
    if matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    ) {
        DirectoryUsageError::RootChanged
    } else {
        DirectoryUsageError::Io(error)
    }
}

/// Observe one directory's descendant usage on its own mount. The selected
/// final component must be a directory matching `expected`. Ancestor aliases
/// are allowed. Hidden names are included, and symlinks and nested mounts
/// (including same-device bind mounts) are excluded from traversal. No file
/// contents are opened. Invoke on a worker, which owns and releases all scan
/// handles. Concurrent modifications can make this a partial observation.
pub fn directory_usage(
    displayed_root: &Path,
    expected: FileIdentity,
    cancel: &Cancellation,
) -> Result<DirectoryUsage, DirectoryUsageError> {
    check(cancel)?;
    if !displayed_root.is_absolute() {
        return Err(DirectoryUsageError::RootChanged);
    }
    // A trailing slash or dot otherwise makes Linux follow a final symlink
    // despite O_NOFOLLOW. Components retain native bytes and parent steps.
    let displayed_root = displayed_root.components().collect::<PathBuf>();
    let root = open_root(&displayed_root).map_err(root_error)?;
    root.usage_with_limit(&displayed_root, expected, cancel, MAX_ENTRIES)
}

impl DirectoryUsage {
    fn skip(&mut self) {
        self.skipped += 1;
        self.incomplete = true;
    }

    fn add_bytes(&mut self, stat: &fs::Stat) {
        let logical = u64::try_from(stat.st_size).ok();
        let allocated = u64::try_from(stat.st_blocks)
            .ok()
            .and_then(|blocks| blocks.checked_mul(512));
        match logical.zip(allocated).and_then(|(logical, allocated)| {
            self.logical_bytes
                .checked_add(logical)
                .zip(self.allocated_bytes.checked_add(allocated))
        }) {
            Some((logical, allocated)) => {
                self.logical_bytes = logical;
                self.allocated_bytes = allocated;
            }
            None => self.skip(),
        }
    }
}

impl DirectoryHandle {
    fn usage_with_limit(
        &self,
        displayed_root: &Path,
        expected: FileIdentity,
        cancel: &Cancellation,
        max_entries: u64,
    ) -> Result<DirectoryUsage, DirectoryUsageError> {
        check(cancel)?;
        self.check_usage_root(displayed_root, expected)?;
        let mut summary = DirectoryUsage::default();
        let mut files = HashSet::new();
        let mut pending = vec![(PathBuf::new(), expected, 0usize)];
        let mut observed = 0u64;
        'walk: while let Some((relative, expected_dir, depth)) = pending.pop() {
            check(cancel)?;
            let token = if relative.as_os_str().is_empty() {
                OsStr::new(".")
            } else {
                relative.as_os_str()
            };
            let open = (|| {
                let fd = fs::openat2(
                    &self.fd,
                    token,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                    Mode::empty(),
                    WITHIN_ROOT,
                )?;
                let stat = fs::fstat(&fd)?;
                if identity(&stat) != expected_dir {
                    return Err(Errno::STALE);
                }
                let reader = Dir::read_from(&fd)?;
                Ok::<_, Errno>((fd, reader, stat))
            })();
            let (fd, directory, before) = match open {
                Ok(open) => open,
                Err(error) if depth == 0 => return Err(DirectoryUsageError::Io(error.into())),
                Err(_) => {
                    summary.skip();
                    continue;
                }
            };
            for entry in directory {
                check(cancel)?;
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(_) => {
                        summary.skip();
                        break;
                    }
                };
                let name = entry.file_name();
                if matches!(name.to_bytes(), b"." | b"..") {
                    continue;
                }
                if observed >= max_entries {
                    summary.incomplete = true;
                    break 'walk;
                }
                observed += 1;
                let candidate = match fs::openat2(
                    &fd,
                    name,
                    OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                    WITHIN_ROOT,
                ) {
                    Ok(candidate) => candidate,
                    Err(Errno::XDEV) => {
                        summary.excluded_mounts += 1;
                        continue;
                    }
                    Err(_) => {
                        summary.skip();
                        continue;
                    }
                };
                let stat = match fs::fstat(&candidate) {
                    Ok(stat) => stat,
                    Err(_) => {
                        summary.skip();
                        continue;
                    }
                };
                match fs::FileType::from_raw_mode(stat.st_mode) {
                    fs::FileType::RegularFile => {
                        summary.files += 1;
                        if files.insert((stat.st_dev, stat.st_ino)) {
                            summary.add_bytes(&stat);
                        }
                    }
                    fs::FileType::Directory => {
                        summary.directories += 1;
                        let path = relative.join(OsStr::from_bytes(name.to_bytes()));
                        if depth >= MAX_DEPTH
                            || pending.len() >= MAX_PENDING
                            || path.as_os_str().len() > MAX_PATH
                        {
                            summary.skip();
                        } else {
                            pending.push((path, identity(&stat), depth + 1));
                        }
                    }
                    fs::FileType::Symlink => summary.symlinks += 1,
                    _ => summary.other += 1,
                }
            }
            // Check both the opened directory's changes and its current name
            // beneath the held root before accepting this branch's observation.
            let unchanged = fs::fstat(&fd).is_ok_and(|after| version(&after) == version(&before))
                && fs::openat2(
                    &self.fd,
                    token,
                    OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
                    Mode::empty(),
                    WITHIN_ROOT,
                )
                .and_then(|current| fs::fstat(&current))
                .is_ok_and(|current| identity(&current) == expected_dir);
            if !unchanged {
                summary.skip();
            }
        }
        check(cancel)?;
        self.check_usage_root(displayed_root, expected)?;
        Ok(summary)
    }

    fn check_usage_root(
        &self,
        displayed_root: &Path,
        expected: FileIdentity,
    ) -> Result<(), DirectoryUsageError> {
        if self.identity() != expected
            || open_root(displayed_root).map_err(root_error)?.identity() != expected
        {
            return Err(DirectoryUsageError::RootChanged);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::symlink,
        time::{SystemTime, UNIX_EPOCH},
    };

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "jwm-directory-usage-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn usage(&self) -> DirectoryUsage {
            let held = DirectoryHandle::open(&self.0).unwrap();
            directory_usage(&self.0, held.identity(), &Cancellation::default()).unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn counts_hidden_and_native_names_without_following_links_or_double_counting_bytes() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.0.join("sub")).unwrap();
        let raw = OsStr::from_bytes(b".raw-\x80");
        fs::write(fixture.0.join(raw), b"hello").unwrap();
        fs::hard_link(fixture.0.join(raw), fixture.0.join("sub/alias")).unwrap();
        symlink("..", fixture.0.join("sub/cycle")).unwrap();
        symlink("missing", fixture.0.join("broken")).unwrap();
        let sparse = fs::File::create(fixture.0.join("sparse")).unwrap();
        sparse.set_len(1024 * 1024 * 1024).unwrap();
        let usage = fixture.usage();
        assert_eq!((usage.files, usage.directories, usage.symlinks), (3, 1, 2));
        assert_eq!(usage.logical_bytes, 1024 * 1024 * 1024 + 5);
        assert!(usage.allocated_bytes < usage.logical_bytes);
        assert!(!usage.incomplete);
        assert_eq!(
            (usage.other, usage.skipped, usage.excluded_mounts),
            (0, 0, 0)
        );
    }

    #[test]
    fn cancellation_root_replacement_and_resource_limit_are_explicit() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("a"), b"a").unwrap();
        fs::write(fixture.0.join("b"), b"b").unwrap();
        let held = DirectoryHandle::open(&fixture.0).unwrap();
        let cancel = Cancellation::default();
        cancel.cancel();
        assert!(matches!(
            directory_usage(&fixture.0, held.identity(), &cancel),
            Err(DirectoryUsageError::Cancelled)
        ));
        let limited = held
            .usage_with_limit(&fixture.0, held.identity(), &Cancellation::default(), 1)
            .unwrap();
        assert!(limited.incomplete);
        assert_eq!(limited.files, 1);
        let original = fixture.0.with_extension("moved");
        fs::rename(&fixture.0, &original).unwrap();
        assert!(matches!(
            directory_usage(&fixture.0, held.identity(), &Cancellation::default()),
            Err(DirectoryUsageError::RootChanged)
        ));
        assert!(matches!(
            held.check_usage_root(&fixture.0, held.identity()),
            Err(DirectoryUsageError::RootChanged)
        ));
        fs::write(&fixture.0, b"replacement file").unwrap();
        assert!(matches!(
            directory_usage(&fixture.0, held.identity(), &Cancellation::default()),
            Err(DirectoryUsageError::RootChanged)
        ));
        fs::remove_file(&fixture.0).unwrap();
        fs::create_dir(&fixture.0).unwrap();
        assert!(matches!(
            directory_usage(&fixture.0, held.identity(), &Cancellation::default()),
            Err(DirectoryUsageError::RootChanged)
        ));
        fs::remove_dir_all(original).unwrap();
    }

    #[test]
    fn permits_an_ancestor_alias_but_refuses_a_selected_directory_link() {
        let fixture = Fixture::new();
        let actual = fixture.0.join("actual");
        fs::create_dir(&actual).unwrap();
        fs::create_dir(actual.join("selected")).unwrap();
        fs::write(actual.join("selected/file"), b"content").unwrap();
        symlink("actual", fixture.0.join("alias")).unwrap();
        let selected = fixture.0.join("alias/selected");
        let held = DirectoryHandle::open(&selected).unwrap();
        let result = directory_usage(&selected, held.identity(), &Cancellation::default()).unwrap();
        assert_eq!((result.files, result.logical_bytes), (1, 7));
        symlink("actual/selected", fixture.0.join("selected-link")).unwrap();
        let link = fixture.0.join("selected-link");
        for selected in [link.clone(), link.join(""), link.join(".")] {
            assert!(directory_usage(&selected, held.identity(), &Cancellation::default()).is_err());
        }
    }
}
