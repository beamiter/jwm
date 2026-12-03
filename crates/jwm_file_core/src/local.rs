#[cfg(target_os = "linux")]
mod progressive;

use crate::FileIdentity;
use crate::{
    Cancellation, DirectorySnapshot, FileEntry, FileKind, FileProvider, ListError, ListOptions,
    Location,
};
#[cfg(not(target_os = "linux"))]
use std::fs;

#[derive(Clone, Copy, Debug, Default)]
pub struct LocalProvider;

impl FileProvider for LocalProvider {
    fn list(
        &self,
        location: &Location,
        options: ListOptions,
        cancellation: &Cancellation,
    ) -> Result<DirectorySnapshot, ListError> {
        cancellation.check()?;
        list_local(location, options, cancellation, ScanMode::Plain, true)
    }

    #[cfg(target_os = "linux")]
    fn list_with_preview(
        &self,
        location: &Location,
        options: ListOptions,
        cancellation: &Cancellation,
        publish: &mut dyn FnMut(Vec<FileEntry>),
    ) -> Result<DirectorySnapshot, ListError> {
        cancellation.check()?;
        list_linux(
            location,
            options,
            cancellation,
            ScanMode::Watched,
            Some(&mut |entries, _| publish(entries)),
            true,
        )
    }

    #[cfg(target_os = "linux")]
    fn list_with_observed_preview(
        &self,
        location: &Location,
        options: ListOptions,
        cancellation: &Cancellation,
        publish: &mut dyn FnMut(Vec<FileEntry>, Option<ObservedDirectory>),
    ) -> Result<DirectorySnapshot, ListError> {
        cancellation.check()?;
        let Location::Local(path) = location;
        list_linux(
            location,
            options,
            cancellation,
            ScanMode::Watched,
            Some(&mut |entries, parent| {
                publish(
                    entries,
                    Some(ObservedDirectory::capture(path.clone(), parent)),
                );
            }),
            true,
        )
    }

    fn list_with_watch(
        &self,
        location: &Location,
        options: ListOptions,
        cancellation: &Cancellation,
    ) -> Result<DirectorySnapshot, ListError> {
        cancellation.check()?;
        list_local(location, options, cancellation, ScanMode::Watched, true)
    }

    fn list_unordered_with_watch(
        &self,
        location: &Location,
        options: ListOptions,
        cancellation: &Cancellation,
    ) -> Result<DirectorySnapshot, ListError> {
        cancellation.check()?;
        list_local(location, options, cancellation, ScanMode::Watched, false)
    }
}

enum ScanMode {
    Plain,
    Watched,
    #[cfg(target_os = "linux")]
    Tree(Option<FileIdentity>),
    #[cfg(target_os = "linux")]
    Indexed(IndexedLocation),
    #[cfg(target_os = "linux")]
    Observed(ObservedDirectory),
}

/// One real child directory selected from its still-held parent listing.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug)]
pub struct ListedDirectory {
    pub parent: std::sync::Arc<crate::DirectoryHandle>,
    pub path: std::path::PathBuf,
    pub identity: FileIdentity,
}

#[cfg(target_os = "linux")]
impl ListedDirectory {
    /// Capture exact parent and real child observations without retaining FDs.
    pub fn observe(&self, cancel: &Cancellation) -> Result<ObservedListedDirectory, ListError> {
        let child = self.open(cancel)?;
        let parent_path = self.path.parent().ok_or_else(|| ListError::ReadDirectory {
            path: self.path.clone(),
            source: std::io::ErrorKind::InvalidInput.into(),
        })?;
        let observed = ObservedListedDirectory {
            parent: ObservedDirectory::capture(parent_path.to_owned(), &self.parent),
            child: ObservedDirectory::capture(self.path.clone(), &child),
        };
        observed.open(cancel)?;
        Ok(observed)
    }

    pub(crate) fn open(&self, cancel: &Cancellation) -> Result<crate::DirectoryHandle, ListError> {
        cancel.check()?;
        let failure = |source| ListError::ReadDirectory {
            path: self.path.clone(),
            source,
        };
        let (Some(parent), Some(name)) = (self.path.parent(), self.path.file_name()) else {
            return Err(failure(std::io::ErrorKind::InvalidInput.into()));
        };
        if !self.path.is_absolute() {
            return Err(failure(std::io::ErrorKind::InvalidInput.into()));
        }
        let directory = self
            .parent
            .open_listed_child(parent, name, self.identity)
            .map_err(failure)?;
        cancel.check()?;
        Ok(directory)
    }

    pub(crate) fn list(
        &self,
        options: ListOptions,
        cancel: &Cancellation,
        order_by_name: bool,
    ) -> Result<DirectorySnapshot, ListError> {
        let directory = self.open(cancel)?;
        ObservedDirectory::pinned(self.path.clone(), &directory).list(
            options,
            cancel,
            order_by_name,
        )
    }
}

/// Deferred first-open evidence for an actual directory, never a leaf link.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObservedListedDirectory {
    parent: ObservedDirectory,
    child: ObservedDirectory,
}

#[cfg(target_os = "linux")]
impl ObservedListedDirectory {
    pub fn path(&self) -> &std::path::Path {
        &self.child.path
    }

    pub(crate) fn open(&self, cancel: &Cancellation) -> Result<crate::DirectoryHandle, ListError> {
        let parent = self.parent.open(cancel)?;
        let failure = |source| ListError::ReadDirectory {
            path: self.child.path.clone(),
            source,
        };
        let name = self
            .child
            .path
            .file_name()
            .ok_or_else(|| failure(std::io::ErrorKind::InvalidInput.into()))?;
        let child = parent
            .open_listed_child(&self.parent.path, name, self.child.identity)
            .map_err(failure)?;
        if self
            .child
            .birth
            .is_some_and(|birth| directory_birth(&child) != Some(birth))
        {
            return Err(failure(std::io::Error::other(
                "observed listed directory changed",
            )));
        }
        cancel.check()?;
        Ok(child)
    }

    pub(crate) fn list(
        &self,
        options: ListOptions,
        cancel: &Cancellation,
        order_by_name: bool,
    ) -> Result<DirectorySnapshot, ListError> {
        let child = self.open(cancel)?;
        ObservedDirectory::pinned(self.child.path.clone(), &child).list(
            options,
            cancel,
            order_by_name,
        )
    }
}

/// A descriptor-free observation of the directory a native route resolved to.
/// Symlink aliases are accepted while they resolve to this directory identity.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObservedDirectory {
    pub path: std::path::PathBuf,
    pub identity: FileIdentity,
    birth: Option<(i64, u32)>,
}

#[cfg(target_os = "linux")]
impl ObservedDirectory {
    /// Capture a native route on a worker using its already-held directory.
    /// When supported, birth time distinguishes later reuse of its inode.
    /// Filesystems without that observation retain device/inode validation.
    pub fn capture(path: std::path::PathBuf, directory: &crate::DirectoryHandle) -> Self {
        Self {
            path,
            identity: directory.identity(),
            birth: directory_birth(directory),
        }
    }

    /// The worker holds the original handle while opening the route, so its
    /// inode cannot be recycled and no extra birth-time lookup is needed.
    pub(crate) fn pinned(path: std::path::PathBuf, directory: &crate::DirectoryHandle) -> Self {
        Self {
            path,
            identity: directory.identity(),
            birth: None,
        }
    }

    pub(crate) fn open(&self, cancel: &Cancellation) -> Result<crate::DirectoryHandle, ListError> {
        cancel.check()?;
        let failure = |source| ListError::ReadDirectory {
            path: self.path.clone(),
            source,
        };
        let directory = crate::DirectoryHandle::open(&self.path).map_err(failure)?;
        if directory.identity() != self.identity
            || self
                .birth
                .is_some_and(|birth| directory_birth(&directory) != Some(birth))
        {
            return Err(failure(std::io::Error::other("observed directory changed")));
        }
        Ok(directory)
    }

    /// Recheck an ordinary file observed under this directory without reading
    /// its contents. A later URI consumer still resolves the path independently.
    pub fn validate_regular_entry(
        &self,
        entry: &FileEntry,
        cancel: &Cancellation,
    ) -> Result<(), ListError> {
        use rustix::fs::{self, AtFlags};

        let failure = |source| ListError::ReadDirectory {
            path: self.path.clone(),
            source,
        };
        if entry.kind != FileKind::Regular
            || entry.identity.is_none()
            || !self.path.is_absolute()
            || !crate::mkdir::single_name(&entry.name)
            || entry.location != Location::Local(self.path.join(&entry.name))
        {
            return Err(failure(std::io::ErrorKind::InvalidInput.into()));
        }
        let parent = self.open(cancel)?;
        let stat = fs::statat(
            &parent.fd,
            entry.name.as_os_str(),
            AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(|error| failure(error.into()))?;
        if entry_from_stat(&self.path, entry.name.clone(), &stat) != *entry {
            return Err(failure(std::io::Error::other(
                "observed regular file changed",
            )));
        }
        self.open(cancel)?;
        cancel.check()
    }

    pub(crate) fn list(
        self,
        options: ListOptions,
        cancel: &Cancellation,
        order_by_name: bool,
    ) -> Result<DirectorySnapshot, ListError> {
        let location = Location::Local(self.path.clone());
        list_local(
            &location,
            options,
            cancel,
            ScanMode::Observed(self),
            order_by_name,
        )
    }
}

#[cfg(target_os = "linux")]
fn directory_birth(directory: &crate::DirectoryHandle) -> Option<(i64, u32)> {
    use rustix::fs::{self, AtFlags, StatxFlags};
    let observed = fs::statx(&directory.fd, "", AtFlags::EMPTY_PATH, StatxFlags::BTIME).ok()?;
    (observed.stx_mask & StatxFlags::BTIME.bits() != 0)
        .then_some((observed.stx_btime.tv_sec, observed.stx_btime.tv_nsec))
}

/// Native observations from the result the user selected.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug)]
pub struct IndexedLocation {
    pub root: std::path::PathBuf,
    pub root_identity: FileIdentity,
    pub relative: std::path::PathBuf,
    pub parent: FileIdentity,
    pub item: FileIdentity,
    pub kind: FileKind,
}

#[cfg(target_os = "linux")]
impl IndexedLocation {
    pub fn matches(&self, parent: Option<&crate::DirectoryHandle>, entry: &FileEntry) -> bool {
        matches!(self.kind, FileKind::Regular | FileKind::Directory)
            && parent.is_some_and(|parent| parent.identity() == self.parent)
            && self.relative.file_name() == Some(entry.name.as_os_str())
            && entry.kind == self.kind
            && entry.identity == Some(self.item)
    }

    fn open_parent(&self, cancel: &Cancellation) -> Result<crate::DirectoryHandle, ListError> {
        crate::index_walk::open_indexed_parent(
            &self.root,
            self.root_identity,
            &self.relative,
            self.parent,
            self.item,
            self.kind,
            cancel,
        )
    }

    pub(crate) fn list(
        self,
        options: ListOptions,
        cancel: &Cancellation,
        order_by_name: bool,
    ) -> Result<DirectorySnapshot, ListError> {
        let path = self
            .root
            .join(self.relative.parent().unwrap_or(std::path::Path::new("")));
        list_local(
            &Location::Local(path),
            options,
            cancel,
            ScanMode::Indexed(self),
            order_by_name,
        )
    }
}

#[cfg(target_os = "linux")]
impl LocalProvider {
    /// Enumerate only real directory children, on a worker. A child branch
    /// must still be the directory observed when reading its parent.
    pub fn list_tree_children(
        &self,
        location: &Location,
        expected: Option<FileIdentity>,
        options: ListOptions,
        cancellation: &Cancellation,
    ) -> Result<DirectorySnapshot, ListError> {
        cancellation.check()?;
        list_local(
            location,
            options,
            cancellation,
            ScanMode::Tree(expected),
            true,
        )
    }
}

#[cfg(not(target_os = "linux"))]
fn list_local(
    location: &Location,
    options: ListOptions,
    cancellation: &Cancellation,
    _mode: ScanMode,
    order_by_name: bool,
) -> Result<DirectorySnapshot, ListError> {
    let Location::Local(path) = location;
    let read_dir = fs::read_dir(path).map_err(|source| ListError::ReadDirectory {
        path: path.clone(),
        source,
    })?;
    let mut entries = Vec::new();
    let mut skipped_entries = 0;
    for next in read_dir {
        cancellation.check()?;
        let Ok(entry) = next else {
            skipped_entries += 1;
            continue;
        };
        let name = entry.file_name();
        if !options.show_hidden && name.as_encoded_bytes().starts_with(b".") {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            skipped_entries += 1;
            continue;
        };
        let file_type = metadata.file_type();
        let kind = if file_type.is_symlink() {
            FileKind::Symlink
        } else if file_type.is_dir() {
            FileKind::Directory
        } else if file_type.is_file() {
            FileKind::Regular
        } else {
            FileKind::Other
        };
        entries.push(FileEntry {
            location: Location::Local(path),
            name,
            kind,
            identity: local_identity(&metadata),
            bytes: (kind == FileKind::Regular).then_some(metadata.len()),
            modified: metadata.modified().ok(),
        });
    }
    if order_by_name {
        sort_entries(&mut entries, cancellation)?;
    }
    cancellation.check()?;
    Ok(DirectorySnapshot {
        location: location.clone(),
        entries,
        skipped_entries,
    })
}

fn sort_entries(entries: &mut [FileEntry], cancellation: &Cancellation) -> Result<(), ListError> {
    cancellation.check()?;
    entries.sort_unstable_by(|a, b| {
        (a.kind != FileKind::Directory, a.name.as_encoded_bytes())
            .cmp(&(b.kind != FileKind::Directory, b.name.as_encoded_bytes()))
    });
    cancellation.check()
}

#[cfg(all(unix, not(target_os = "linux")))]
fn local_identity(metadata: &fs::Metadata) -> Option<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    Some(FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

#[cfg(not(unix))]
fn local_identity(_: &fs::Metadata) -> Option<FileIdentity> {
    None
}

#[cfg(target_os = "linux")]
fn list_local(
    location: &Location,
    options: ListOptions,
    cancellation: &Cancellation,
    mode: ScanMode,
    order_by_name: bool,
) -> Result<DirectorySnapshot, ListError> {
    list_linux(location, options, cancellation, mode, None, order_by_name)
}

#[cfg(target_os = "linux")]
type PublishPreview<'a> = dyn FnMut(Vec<FileEntry>, &crate::DirectoryHandle) + 'a;

#[cfg(target_os = "linux")]
fn list_linux(
    location: &Location,
    options: ListOptions,
    cancellation: &Cancellation,
    mode: ScanMode,
    publish: Option<&mut PublishPreview<'_>>,
    order_by_name: bool,
) -> Result<DirectorySnapshot, ListError> {
    use crate::{DirectoryHandle, DirectoryWatch};
    use rustix::fs::{self, Dir, FileType, Mode, OFlags};
    use std::sync::Arc;

    let Location::Local(path) = location;
    let open_error = |source| ListError::ReadDirectory {
        path: path.clone(),
        source,
    };
    let parent = match &mode {
        ScanMode::Indexed(observed) => observed.open_parent(cancellation)?,
        ScanMode::Observed(observed) => observed.open(cancellation)?,
        ScanMode::Tree(Some(expected)) => {
            let handle = DirectoryHandle::open_tree_node(path).map_err(open_error)?;
            if handle.identity() != *expected {
                return Err(open_error(std::io::Error::other("tree directory changed")));
            }
            handle
        }
        _ => DirectoryHandle::open(path).map_err(open_error)?,
    };
    let tree = matches!(mode, ScanMode::Tree(_));
    let local_watch = matches!(
        mode,
        ScanMode::Watched | ScanMode::Indexed(_) | ScanMode::Observed(_)
    )
    .then(|| DirectoryWatch::new(&parent).ok())
    .flatten();
    let fd = fs::openat(
        &parent.fd,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| open_error(e.into()))?;
    let storage_space = (!tree).then(|| query_storage_space(&fd)).flatten();
    let dir = Dir::new(fd).map_err(|e| open_error(e.into()))?;
    let mut entries = Vec::new();
    let mut staged = publish.map(|publish| (progressive::Names::new(), publish));
    let mut skipped_entries = 0;
    for next in dir {
        cancellation.check()?;
        let Ok(entry) = next else {
            skipped_entries += 1;
            continue;
        };
        let raw_name = entry.file_name();
        let bytes = raw_name.to_bytes();
        if bytes == b"." || bytes == b".." || (!options.show_hidden && bytes.starts_with(b".")) {
            continue;
        }
        if tree && !matches!(entry.file_type(), FileType::Directory | FileType::Unknown) {
            continue;
        }
        if let Some((names, _)) = staged.as_mut() {
            if !names.push(&parent, path, raw_name, entry.file_type()) {
                skipped_entries += 1;
            }
            continue;
        }
        let Some(entry) = read_entry(&parent, path, raw_name) else {
            skipped_entries += 1;
            continue;
        };
        if !tree || entry.kind == FileKind::Directory {
            entries.push(entry);
        }
    }
    if let Some((names, publish)) = staged {
        entries = names.hydrate(
            &parent,
            path,
            cancellation,
            &mut skipped_entries,
            &mut |entries| {
                publish(entries, &parent);
            },
        )?;
    } else if order_by_name {
        sort_entries(&mut entries, cancellation)?;
    }
    cancellation.check()?;
    // Enumeration used the pinned parent. Recheck the displayed route and leaf
    // after enumeration before publishing the snapshot to the UI.
    if let ScanMode::Indexed(observed) = &mode {
        observed.open_parent(cancellation)?;
    }
    if let ScanMode::Observed(observed) = &mode {
        observed.open(cancellation)?;
    }
    Ok(DirectorySnapshot {
        location: location.clone(),
        entries,
        skipped_entries,
        local_parent: Some(Arc::new(parent)),
        local_watch,
        storage_space,
    })
}

#[cfg(target_os = "linux")]
fn query_storage_space(fd: &rustix::fd::OwnedFd) -> Option<crate::StorageSpace> {
    let stats = rustix::fs::fstatvfs(fd).ok()?;
    let unit = if stats.f_frsize > 0 {
        stats.f_frsize
    } else {
        stats.f_bsize
    };
    let total_bytes = stats.f_blocks.checked_mul(unit)?;
    if total_bytes == 0 {
        return None;
    }
    let available_bytes = stats.f_bavail.saturating_mul(unit);
    Some(crate::StorageSpace {
        available_bytes,
        total_bytes,
    })
}

#[cfg(target_os = "linux")]
fn read_entry(
    parent: &crate::DirectoryHandle,
    path: &std::path::Path,
    raw_name: &std::ffi::CStr,
) -> Option<FileEntry> {
    use rustix::fs::{self, AtFlags};
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let stat = fs::statat(&parent.fd, raw_name, AtFlags::SYMLINK_NOFOLLOW).ok()?;
    let name = OsStr::from_bytes(raw_name.to_bytes()).to_owned();
    Some(entry_from_stat(path, name, &stat))
}

/// Hydrate a consumed native sort key without allocating its filename again.
#[cfg(target_os = "linux")]
fn read_owned_entry(
    parent: &crate::DirectoryHandle,
    path: &std::path::Path,
    raw_name: std::ffi::CString,
) -> Option<FileEntry> {
    use rustix::fs::{self, AtFlags};
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    let stat = fs::statat(&parent.fd, raw_name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW).ok()?;
    let name = OsString::from_vec(raw_name.into_bytes());
    Some(entry_from_stat(path, name, &stat))
}

#[cfg(target_os = "linux")]
fn entry_from_stat(
    path: &std::path::Path,
    name: std::ffi::OsString,
    stat: &rustix::fs::Stat,
) -> FileEntry {
    use rustix::fs::FileType;

    let kind = match FileType::from_raw_mode(stat.st_mode) {
        FileType::Directory => FileKind::Directory,
        FileType::RegularFile => FileKind::Regular,
        FileType::Symlink => FileKind::Symlink,
        _ => FileKind::Other,
    };
    FileEntry {
        location: Location::Local(path.join(&name)),
        name,
        kind,
        identity: Some(FileIdentity {
            device: stat.st_dev,
            inode: stat.st_ino,
        }),
        bytes: if kind == FileKind::Regular {
            u64::try_from(stat.st_size).ok()
        } else {
            None
        },
        modified: timestamp(stat.st_mtime, stat.st_mtime_nsec),
    }
}

#[cfg(target_os = "linux")]
fn timestamp(secs: impl Into<i64>, nanos: impl TryInto<u64>) -> Option<std::time::SystemTime> {
    use std::time::{Duration, UNIX_EPOCH};
    let secs = secs.into();
    let nanos = nanos.try_into().ok()?;
    if nanos >= 1_000_000_000 {
        return None;
    }
    let delta = Duration::from_secs(secs.unsigned_abs());
    let whole = if secs < 0 {
        UNIX_EPOCH.checked_sub(delta)?
    } else {
        UNIX_EPOCH.checked_add(delta)?
    };
    whole.checked_add(Duration::from_nanos(nanos))
}

#[cfg(all(test, target_os = "linux"))]
mod observed_tests {
    use super::*;
    use crate::DirectoryHandle;
    use std::{
        fs,
        os::unix::fs::DirBuilderExt,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir()
                .join(format!("jwm-observed-birth-{}-{nonce}", std::process::id()));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn observed_listed_is_descriptor_free_and_rejects_replaced_real_leaf() {
        use std::os::unix::{ffi::OsStrExt, fs::symlink};
        use std::sync::Arc;
        let fixture = Fixture::new();
        let parent_path = fixture.0.join("parent");
        let name = std::ffi::OsStr::from_bytes(b"deferred-\x80");
        let path = parent_path.join(name);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("leaf"), b"original").unwrap();
        let parent = Arc::new(DirectoryHandle::open(&parent_path).unwrap());
        let weak = Arc::downgrade(&parent);
        let listed = ListedDirectory {
            parent,
            path: path.clone(),
            identity: DirectoryHandle::open(&path).unwrap().identity(),
        };
        let observed = listed.observe(&Cancellation::default()).unwrap();
        let mut wrong_birth = observed.clone();
        wrong_birth.child.birth = Some((i64::MIN, 0));
        assert!(wrong_birth.open(&Cancellation::default()).is_err());
        let mut wrong_parent_birth = observed.clone();
        wrong_parent_birth.parent.birth = Some((i64::MIN, 0));
        assert!(wrong_parent_birth.open(&Cancellation::default()).is_err());
        drop(listed);
        assert!(
            weak.upgrade().is_none(),
            "observation must not retain the parent handle"
        );
        assert_eq!(observed.path(), path);
        let snapshot = observed
            .list(ListOptions::default(), &Cancellation::default(), true)
            .unwrap();
        assert_eq!(snapshot.entries[0].name, "leaf");
        drop(snapshot);
        let aside = fixture.0.join("original");
        fs::rename(&path, &aside).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(observed.open(&Cancellation::default()).is_err());
        fs::remove_dir(&path).unwrap();
        symlink(&aside, &path).unwrap();
        assert!(observed.open(&Cancellation::default()).is_err());
        fs::remove_file(&path).unwrap();
        fs::rename(&aside, &path).unwrap();
        assert!(observed.open(&Cancellation::default()).is_ok());
        let parent_aside = fixture.0.join("old-parent");
        fs::rename(&parent_path, &parent_aside).unwrap();
        fs::create_dir(&parent_path).unwrap();
        fs::rename(parent_aside.join(name), &path).unwrap();
        assert!(observed.open(&Cancellation::default()).is_err());
    }

    #[test]
    fn listed_directory_rejects_parent_replacement_and_leaf_symlink_to_original_child() {
        use std::os::unix::{ffi::OsStrExt, fs::symlink};
        use std::sync::Arc;
        let fixture = Fixture::new();
        let parent_path = fixture.0.join("parent");
        let child_name = std::ffi::OsStr::from_bytes(b"child-\x80");
        let child_path = parent_path.join(child_name);
        fs::create_dir_all(&child_path).unwrap();
        fs::write(child_path.join("inside"), b"exact original child").unwrap();
        let parent = Arc::new(DirectoryHandle::open(&parent_path).unwrap());
        let identity = DirectoryHandle::open(&child_path).unwrap().identity();
        let listed = ListedDirectory {
            parent,
            path: child_path.clone(),
            identity,
        };
        let snapshot = listed
            .list(ListOptions::default(), &Cancellation::default(), true)
            .unwrap();
        assert_eq!(snapshot.location, Location::Local(child_path.clone()));
        assert_eq!(snapshot.local_parent.unwrap().identity(), identity);
        assert_eq!(snapshot.entries[0].name, "inside");

        let child_aside = fixture.0.join("original-child");
        fs::rename(&child_path, &child_aside).unwrap();
        symlink(&child_aside, &child_path).unwrap();
        assert!(listed.open(&Cancellation::default()).is_err());
        fs::remove_file(&child_path).unwrap();
        fs::rename(&child_aside, &child_path).unwrap();
        assert!(listed.open(&Cancellation::default()).is_ok());

        let parent_aside = fixture.0.join("original-parent");
        fs::rename(&parent_path, &parent_aside).unwrap();
        fs::create_dir(&parent_path).unwrap();
        fs::rename(parent_aside.join(child_name), &child_path).unwrap();
        assert_eq!(
            DirectoryHandle::open(&child_path).unwrap().identity(),
            identity
        );
        assert!(listed.open(&Cancellation::default()).is_err());
        let cancel = Cancellation::default();
        cancel.cancel();
        assert!(matches!(listed.open(&cancel), Err(ListError::Cancelled)));
    }

    #[test]
    fn birth_witness_rejects_same_identity_mismatch_and_allows_directory_content_updates() {
        let fixture = Fixture::new();
        let directory = DirectoryHandle::open(&fixture.0).unwrap();
        let captured = ObservedDirectory::capture(fixture.0.clone(), &directory);
        assert_eq!(
            captured.open(&Cancellation::default()).unwrap().identity(),
            directory.identity()
        );
        fs::write(fixture.0.join("new-child"), b"ordinary directory contents").unwrap();
        assert!(captured.open(&Cancellation::default()).is_ok());
        let mut mismatch = captured.clone();
        mismatch.birth = Some(captured.birth.map_or((i64::MIN, 0), |(seconds, nanos)| {
            (seconds.wrapping_add(1), nanos)
        }));
        assert_eq!(mismatch.identity, captured.identity);
        assert!(mismatch.open(&Cancellation::default()).is_err());
        // Unsupported captures preserve the existing device/inode fallback.
        mismatch.birth = None;
        assert!(mismatch.open(&Cancellation::default()).is_ok());
    }

    #[test]
    #[ignore = "opt-in bounded proof using actual inode reuse on the fixture filesystem"]
    fn actual_directory_inode_reuse_with_new_birth_is_rejected() {
        let fixture = Fixture::new();
        let path = fixture.0.join("target");
        fs::create_dir(&path).unwrap();
        let held = DirectoryHandle::open(&path).unwrap();
        let captured = ObservedDirectory::capture(path.clone(), &held);
        let Some(original_birth) = captured.birth else {
            println!("actual directory reuse proof unavailable because BTIME is unsupported");
            return;
        };
        drop(held);
        fs::remove_dir(&path).unwrap();
        for attempt in 1..=4096 {
            fs::create_dir(&path).unwrap();
            let current = DirectoryHandle::open(&path).unwrap();
            if current.identity() == captured.identity
                && directory_birth(&current).is_some_and(|birth| birth != original_birth)
            {
                assert!(captured.open(&Cancellation::default()).is_err());
                println!(
                    "actual directory inode reuse rejected after {attempt} attempt(s) with the same device/inode and a different birth time"
                );
                return;
            }
            drop(current);
            fs::remove_dir(&path).unwrap();
        }
        println!("actual directory reuse proof unavailable within 4096 attempts in this fixture");
    }
}
