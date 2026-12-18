use crate::{FileIdentity, FileKind};
use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::fs::{self, AtFlags, CWD, FileType, Mode, OFlags, ResolveFlags};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

/// A handle to the selected parent directory, not a path for later resolution.
/// Relative mutations do not get redirected if the original path is replaced.
#[derive(Debug)]
pub struct DirectoryHandle {
    pub(crate) fd: OwnedFd,
    identity: FileIdentity,
}

impl AsFd for DirectoryHandle {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

/// Held observations of a listed regular document or a link to one. These
/// descriptors keep the observed inodes alive during application selection.
#[derive(Debug)]
pub struct PinnedDocument {
    _listed: OwnedFd,
    _target: Option<OwnedFd>,
    identity: FileIdentity,
}

impl PinnedDocument {
    /// Identity of the regular document, following the selected link if any.
    pub fn identity(&self) -> FileIdentity {
        self.identity
    }
}

#[derive(Debug)]
pub enum MakeDirectoryError {
    InvalidName,
    ParentChanged,
    Io(io::Error),
}

/// Resolved real target of a listed symbolic link for revealing in the browser.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedSymlinkTarget {
    pub parent: PathBuf,
    pub name: OsString,
    pub target: PathBuf,
}

/// Result of creating a child and attempting to sync its parent directory.
#[derive(Debug)]
pub enum MakeDirectoryOutcome {
    Created,
    CreatedSyncUnconfirmed(io::Error),
}

impl fmt::Display for MakeDirectoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName => f.write_str("expected a single directory name"),
            Self::ParentChanged => f.write_str("directory changed before creation"),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for MakeDirectoryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidName | Self::ParentChanged => None,
            Self::Io(error) => Some(error),
        }
    }
}

impl DirectoryHandle {
    /// Open the directory on a worker. If path is a symlink, this pins its
    /// current target; later changes to the link do not redirect the handle.
    pub fn open(path: &Path) -> io::Result<Self> {
        Self::open_with_flags(path, OFlags::empty())
    }

    pub(crate) fn open_tree_node(path: &Path) -> io::Result<Self> {
        Self::open_with_flags(path, OFlags::NOFOLLOW)
    }

    fn open_with_flags(path: &Path, extra: OFlags) -> io::Result<Self> {
        let fd = fs::open(
            path,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC | extra,
            Mode::empty(),
        )?;
        Self::from_directory_fd(fd)
    }

    pub(crate) fn open_without_symlinks(path: &Path) -> io::Result<Self> {
        let fd = fs::openat2(
            CWD,
            path,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )?;
        Self::from_directory_fd(fd)
    }

    pub(crate) fn from_directory_fd(fd: OwnedFd) -> io::Result<Self> {
        let metadata = fs::fstat(&fd)?;
        Ok(Self {
            fd,
            identity: FileIdentity {
                device: metadata.st_dev,
                inode: metadata.st_ino,
            },
        })
    }

    /// Open one immediate child on a worker without following a symlink.
    /// Both the displayed parent and the child's identity must match the
    /// listing used to choose the destination. Never reopen the child for a
    /// mutation by absolute path; keep using the returned directory handle.
    pub fn open_listed_child(
        &self,
        displayed_parent: &Path,
        name: &OsStr,
        expected: FileIdentity,
    ) -> io::Result<Self> {
        if !single_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a single directory name",
            ));
        }
        if Self::open(displayed_parent)?.identity() != self.identity() {
            return Err(io::Error::other("listed parent changed"));
        }
        let fd = fs::openat(
            &self.fd,
            name,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )?;
        let child = Self::from_directory_fd(fd)?;
        if child.identity() != expected {
            return Err(io::Error::other("listed directory changed"));
        }
        Ok(child)
    }

    pub fn identity(&self) -> FileIdentity {
        self.identity
    }

    /// Hold the exact observed entry while a transfer waits. Call on a worker.
    /// Like the directory handle, this keeps the inode alive but does not lock
    /// the namespace or authorize a later mutation without revalidation.
    pub fn pin_listed_item(
        &self,
        displayed_parent: &Path,
        name: &OsStr,
        expected: FileIdentity,
        kind: FileKind,
    ) -> io::Result<OwnedFd> {
        if !single_name(name) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let expected_type = match kind {
            FileKind::Directory => FileType::Directory,
            FileKind::Regular => FileType::RegularFile,
            FileKind::Symlink => FileType::Symlink,
            FileKind::Other => return Err(io::ErrorKind::Unsupported.into()),
        };
        if Self::open(displayed_parent)?.identity() != self.identity() {
            return Err(io::Error::other("listed parent changed"));
        }
        let fd = fs::openat(
            &self.fd,
            name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let stat = fs::fstat(&fd)?;
        if stat.st_dev != expected.device
            || stat.st_ino != expected.inode
            || FileType::from_raw_mode(stat.st_mode) != expected_type
        {
            return Err(io::Error::other("listed item changed"));
        }
        Ok(fd)
    }

    /// Hold a listed document on a worker, following a selected symlink only
    /// after its own identity matches the listing. O_PATH never reads a FIFO
    /// or device. Re-pin and compare identities before launching an external
    /// application, which will resolve the path independently.
    pub fn pin_listed_document(
        &self,
        displayed_parent: &Path,
        name: &OsStr,
        expected: FileIdentity,
        kind: FileKind,
    ) -> io::Result<PinnedDocument> {
        if !matches!(kind, FileKind::Regular | FileKind::Symlink) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let listed = self.pin_listed_item(displayed_parent, name, expected, kind)?;
        let target = if kind == FileKind::Symlink {
            Some(fs::openat(
                &self.fd,
                name,
                OFlags::PATH | OFlags::CLOEXEC,
                Mode::empty(),
            )?)
        } else {
            None
        };
        let document = fs::fstat(target.as_ref().unwrap_or(&listed))?;
        if FileType::from_raw_mode(document.st_mode) != FileType::RegularFile {
            return Err(io::ErrorKind::Unsupported.into());
        }
        if Self::open(displayed_parent)?.identity() != self.identity() {
            return Err(io::Error::other("listed parent changed"));
        }
        let entry = fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if entry.st_dev != expected.device
            || entry.st_ino != expected.inode
            || FileType::from_raw_mode(entry.st_mode)
                != if kind == FileKind::Symlink {
                    FileType::Symlink
                } else {
                    FileType::RegularFile
                }
        {
            return Err(io::Error::other("listed document changed"));
        }
        let current = fs::statat(&self.fd, name, AtFlags::empty())?;
        if current.st_dev != document.st_dev
            || current.st_ino != document.st_ino
            || FileType::from_raw_mode(current.st_mode) != FileType::RegularFile
        {
            return Err(io::Error::other("document link target changed"));
        }
        Ok(PinnedDocument {
            _listed: listed,
            _target: target,
            identity: FileIdentity {
                device: document.st_dev,
                inode: document.st_ino,
            },
        })
    }

    /// Require the displayed path to still resolve to this directory before
    /// writing. The actual mkdir stays anchored even if that path subsequently
    /// moves again. Run on a worker; opening the path can block.
    pub fn create_directory_at(
        &self,
        displayed_path: &Path,
        name: &OsStr,
    ) -> Result<(), MakeDirectoryError> {
        let current = Self::open(displayed_path).map_err(MakeDirectoryError::Io)?;
        if current.identity() != self.identity() {
            return Err(MakeDirectoryError::ParentChanged);
        }
        self.create_directory(name)
    }

    /// Create an immediate child and sync the held parent directory. A sync
    /// error happens after mkdir and must not be handled as a failed creation.
    /// This does not sync ancestors or guarantee recovery after a crash.
    pub fn create_directory_synced_at(
        &self,
        displayed_path: &Path,
        name: &OsStr,
    ) -> Result<MakeDirectoryOutcome, MakeDirectoryError> {
        self.create_directory_then_sync(displayed_path, name, |parent| {
            parent.sync_created_child(displayed_path, name, FileType::Directory)
        })
    }

    fn create_directory_then_sync(
        &self,
        displayed_path: &Path,
        name: &OsStr,
        sync: impl FnOnce(&Self) -> io::Result<()>,
    ) -> Result<MakeDirectoryOutcome, MakeDirectoryError> {
        self.create_directory_at(displayed_path, name)?;
        Ok(match sync(self) {
            Ok(()) => MakeDirectoryOutcome::Created,
            Err(error) => MakeDirectoryOutcome::CreatedSyncUnconfirmed(error),
        })
    }

    /// Sync this held directory's namespace on an operation worker. Success
    /// concerns the held directory, independent of its current pathname.
    pub fn sync_entries(&self) -> io::Result<()> {
        // The held fd can be O_PATH; reopen "." relative to it for fsync.
        let fd = fs::openat(
            &self.fd,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        fs::fsync(&fd)?;
        Ok(())
    }

    fn sync_created_child(
        &self,
        displayed_path: &Path,
        name: &OsStr,
        kind: FileType,
    ) -> io::Result<()> {
        self.sync_entries()?;
        if Self::open(displayed_path)?.identity() != self.identity() {
            return Err(io::Error::other("creation parent changed"));
        }
        let named = fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(named.st_mode) != kind {
            return Err(io::Error::other("created entry changed type"));
        }
        Ok(())
    }

    /// Create only a single immediate child. Never replace an existing item
    /// or recursively create missing parents. The process umask still applies.
    /// If the parent is renamed, the operation remains bound to this handle.
    pub fn create_directory(&self, name: &OsStr) -> Result<(), MakeDirectoryError> {
        if !single_name(name) {
            return Err(MakeDirectoryError::InvalidName);
        }
        fs::mkdirat(&self.fd, name, Mode::RWXU | Mode::RWXG | Mode::RWXO)
            .map_err(|e| MakeDirectoryError::Io(e.into()))
    }

    /// Require the displayed path to still resolve to this directory before
    /// creating a single empty regular file without replacing existing entries.
    pub fn create_file_at(
        &self,
        displayed_path: &Path,
        name: &OsStr,
    ) -> Result<(), MakeDirectoryError> {
        let current = Self::open(displayed_path).map_err(MakeDirectoryError::Io)?;
        if current.identity() != self.identity() {
            return Err(MakeDirectoryError::ParentChanged);
        }
        self.create_file(name)
    }

    /// Create one empty regular file and sync the held parent directory.
    /// A sync error happens after creation and must not be retried blindly.
    pub fn create_file_synced_at(
        &self,
        displayed_path: &Path,
        name: &OsStr,
    ) -> Result<MakeDirectoryOutcome, MakeDirectoryError> {
        self.create_file_then_sync(displayed_path, name, Self::sync_entries)
    }

    fn create_file_then_sync(
        &self,
        displayed_path: &Path,
        name: &OsStr,
        sync: impl FnOnce(&Self) -> io::Result<()>,
    ) -> Result<MakeDirectoryOutcome, MakeDirectoryError> {
        self.create_file_at(displayed_path, name)?;
        Ok(match sync(self) {
            Ok(()) => MakeDirectoryOutcome::Created,
            Err(error) => MakeDirectoryOutcome::CreatedSyncUnconfirmed(error),
        })
    }

    /// Create a single empty regular file relative to this pinned handle.
    /// Never overwrites an existing entry or follows a dangling symlink.
    pub fn create_file(&self, name: &OsStr) -> Result<(), MakeDirectoryError> {
        self.open_new_file(name)?;
        Ok(())
    }

    fn open_new_file(&self, name: &OsStr) -> Result<OwnedFd, MakeDirectoryError> {
        if !single_name(name) {
            return Err(MakeDirectoryError::InvalidName);
        }
        let mode = Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::WGRP | Mode::ROTH | Mode::WOTH;
        fs::openat(
            &self.fd,
            name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            mode,
        )
        .map_err(|e| MakeDirectoryError::Io(e.into()))
    }

    /// Create a single empty file and keep its original descriptor through
    /// inode and namespace sync and the exact-name check.
    pub fn create_file_recorded_at(
        &self,
        displayed_path: &Path,
        name: &OsStr,
    ) -> Result<(MakeDirectoryOutcome, Option<FileIdentity>), MakeDirectoryError> {
        let current = Self::open(displayed_path).map_err(MakeDirectoryError::Io)?;
        if current.identity() != self.identity() {
            return Err(MakeDirectoryError::ParentChanged);
        }
        let created = self.open_new_file(name)?;
        let checked = (|| -> io::Result<FileIdentity> {
            fs::fsync(&created)?;
            self.sync_entries()?;
            if Self::open(displayed_path)?.identity() != self.identity() {
                return Err(io::Error::other("creation parent changed"));
            }
            let held = fs::fstat(&created)?;
            let named = fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW)?;
            if FileType::from_raw_mode(named.st_mode) != FileType::RegularFile
                || (held.st_dev, held.st_ino) != (named.st_dev, named.st_ino)
            {
                return Err(io::Error::other("new file changed before verification"));
            }
            Ok(FileIdentity {
                device: held.st_dev,
                inode: held.st_ino,
            })
        })();
        Ok(match checked {
            Ok(identity) => (MakeDirectoryOutcome::Created, Some(identity)),
            Err(error) => (MakeDirectoryOutcome::CreatedSyncUnconfirmed(error), None),
        })
    }

    /// Require the displayed path to still resolve to this directory before
    /// creating a single symbolic link without replacing existing entries.
    pub fn create_symlink_at(
        &self,
        displayed_path: &Path,
        name: &OsStr,
        target: &OsStr,
    ) -> Result<(), MakeDirectoryError> {
        let current = Self::open(displayed_path).map_err(MakeDirectoryError::Io)?;
        if current.identity() != self.identity() {
            return Err(MakeDirectoryError::ParentChanged);
        }
        self.create_symlink(name, target)
    }

    /// Create one symbolic link and sync the held parent directory.
    /// A sync error happens after creation and must not be retried blindly.
    pub fn create_symlink_synced_at(
        &self,
        displayed_path: &Path,
        name: &OsStr,
        target: &OsStr,
    ) -> Result<MakeDirectoryOutcome, MakeDirectoryError> {
        self.create_symlink_at(displayed_path, name, target)?;
        Ok(
            match self
                .sync_created_child(displayed_path, name, FileType::Symlink)
                .and_then(|()| {
                    let current = fs::readlinkat(&self.fd, name, Vec::new())?;
                    if current.as_bytes() != target.as_bytes() {
                        return Err(io::Error::other("created link target changed"));
                    }
                    Ok(())
                }) {
                Ok(()) => MakeDirectoryOutcome::Created,
                Err(error) => MakeDirectoryOutcome::CreatedSyncUnconfirmed(error),
            },
        )
    }

    /// Create a single symbolic link relative to this pinned handle.
    /// Never overwrites an existing entry.
    pub fn create_symlink(&self, name: &OsStr, target: &OsStr) -> Result<(), MakeDirectoryError> {
        if !single_name(name) || target.is_empty() || target.as_bytes().contains(&0) {
            return Err(MakeDirectoryError::InvalidName);
        }
        fs::symlinkat(target, &self.fd, name).map_err(|e| MakeDirectoryError::Io(e.into()))
    }

    /// Verify a listed symbolic link and resolve its existing target path so
    /// the UI can open the target's parent directory and select it.
    pub fn resolve_symlink_target(
        &self,
        displayed_parent: &Path,
        name: &OsStr,
        expected: FileIdentity,
    ) -> io::Result<ResolvedSymlinkTarget> {
        let _pinned = self.pin_listed_item(displayed_parent, name, expected, FileKind::Symlink)?;
        let raw_target = fs::readlinkat(&self.fd, name, Vec::new())?;
        let target_os = OsStr::from_bytes(raw_target.as_bytes());
        let target_path = Path::new(target_os);
        let candidate = if target_path.is_absolute() {
            target_path.to_path_buf()
        } else {
            displayed_parent.join(target_path)
        };
        let canonical = std::fs::canonicalize(&candidate)?;
        let (Some(parent), Some(leaf)) = (canonical.parent(), canonical.file_name()) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "symlink target is the filesystem root",
            ));
        };
        Ok(ResolvedSymlinkTarget {
            parent: parent.to_path_buf(),
            name: leaf.to_os_string(),
            target: canonical,
        })
    }
}

/// Whether a native name is one normal component. No filesystem access.
#[must_use]
pub fn single_name(name: &OsStr) -> bool {
    matches!(Path::new(name).components().next(), Some(Component::Normal(part)) if part == name)
        && !name.as_encoded_bytes().contains(&0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;

    #[test]
    fn document_pins_follow_only_the_observed_regular_target_and_keep_it_alive() {
        use std::{
            fs as stdfs,
            os::unix::fs::{MetadataExt, symlink},
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("jwm-document-pin-{}-{now}", std::process::id()));
        stdfs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let regular = root.join("document");
        let alias = root.join("link");
        let directory = root.join("directory");
        let fifo = root.join("fifo");
        stdfs::write(&regular, b"first document").unwrap();
        stdfs::create_dir(&directory).unwrap();
        fs::mknodat(CWD, &fifo, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0).unwrap();
        symlink("document", &alias).unwrap();
        let identity = |path: &Path| {
            let metadata = stdfs::symlink_metadata(path).unwrap();
            FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            }
        };
        let parent = DirectoryHandle::open(&root).unwrap();
        let first = identity(&regular);
        let link = identity(&alias);
        let held = parent
            .pin_listed_document(&root, OsStr::new("link"), link, FileKind::Symlink)
            .unwrap();
        assert_eq!(held.identity(), first);
        stdfs::remove_file(&regular).unwrap();
        stdfs::write(&regular, b"replacement document").unwrap();
        assert_ne!(identity(&regular), held.identity());
        assert!(
            parent
                .pin_listed_document(&root, OsStr::new("document"), first, FileKind::Regular)
                .is_err()
        );
        let latest = parent
            .pin_listed_document(&root, OsStr::new("link"), link, FileKind::Symlink)
            .unwrap();
        assert_eq!(latest.identity(), identity(&regular));
        for name in ["directory", "fifo"] {
            stdfs::remove_file(&alias).unwrap();
            symlink(name, &alias).unwrap();
            assert!(
                parent
                    .pin_listed_document(
                        &root,
                        OsStr::new("link"),
                        identity(&alias),
                        FileKind::Symlink
                    )
                    .is_err()
            );
        }
        stdfs::remove_file(&alias).unwrap();
        symlink("absent", &alias).unwrap();
        assert!(
            parent
                .pin_listed_document(
                    &root,
                    OsStr::new("link"),
                    identity(&alias),
                    FileKind::Symlink
                )
                .is_err()
        );
        assert!(
            parent
                .pin_listed_document(&root, OsStr::new("link"), link, FileKind::Symlink)
                .is_err()
        );
        stdfs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mkdir_sync_runs_only_after_creation_and_keeps_unconfirmed_folder() {
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("jwm-mkdir-sync-{}-{now}", std::process::id()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let _cleanup = Cleanup(root.clone());
        let shown = root.join("shown");
        let moved = root.join("moved");
        let name = OsStr::new("child");
        std::fs::create_dir(&shown).unwrap();
        let parent = DirectoryHandle::open(&shown).unwrap();
        let result = parent
            .create_directory_then_sync(&shown, name, |held| {
                assert_eq!(held.identity(), parent.identity());
                assert!(shown.join(name).is_dir());
                std::fs::rename(&shown, &moved).unwrap();
                std::fs::create_dir(&shown).unwrap();
                Err(io::Error::other("injected sync failure"))
            })
            .unwrap();
        assert!(matches!(
            result,
            MakeDirectoryOutcome::CreatedSyncUnconfirmed(error)
                if error.to_string() == "injected sync failure"
        ));
        assert!(moved.join(name).is_dir());
        assert!(!shown.join(name).exists());
        assert!(matches!(
            parent.create_directory_then_sync(&shown, name, |_| panic!("replaced parent")),
            Err(MakeDirectoryError::ParentChanged)
        ));
        assert!(matches!(
            parent.create_directory_then_sync(&moved, name, |_| panic!("existing child")),
            Err(MakeDirectoryError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists
        ));
    }
}
