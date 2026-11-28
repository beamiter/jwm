use crate::FileIdentity;
use rustix::fd::OwnedFd;
use rustix::fs::{self, CWD, Mode, OFlags, ResolveFlags};
use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::{Component, Path};

/// A handle to the selected parent directory, not a path for later resolution.
/// Relative mutations do not get redirected if the original path is replaced.
#[derive(Debug)]
pub struct DirectoryHandle {
    pub(crate) fd: OwnedFd,
    identity: FileIdentity,
}

#[derive(Debug)]
pub enum MakeDirectoryError {
    InvalidName,
    ParentChanged,
    Io(io::Error),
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
        self.create_directory_then_sync(displayed_path, name, Self::sync_entries)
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

    fn sync_entries(&self) -> io::Result<()> {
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
}

pub(crate) fn single_name(name: &OsStr) -> bool {
    matches!(Path::new(name).components().next(), Some(Component::Normal(part)) if part == name)
        && !name.as_encoded_bytes().contains(&0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;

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
