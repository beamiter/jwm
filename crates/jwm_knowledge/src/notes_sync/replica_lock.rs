use rustix::{
    fs::{FlockOperation, Mode, OFlags, flock, openat},
    io::Errno,
};
use std::{fs::File, io, os::unix::fs::MetadataExt};

/// Exclusive advisory lock on the already authorized notebook directory.
///
/// This Linux-local lock is keyed by the directory inode, not its path, host
/// alias, or peer ID. It creates no control file to unlink. The caller must
/// retain its authorized directory witness and independently revalidate the
/// named route before any publication. Editors outside Notes need not honor it.
pub struct ReplicaLock {
    directory: File,
}

#[derive(Debug)]
pub enum ReplicaLockError {
    Busy,
    Io(io::Error),
}

impl ReplicaLock {
    pub fn try_acquire(authorized_root: &File) -> Result<Self, ReplicaLockError> {
        // dup/try_clone would reuse the same open file description as the
        // caller. flock needs an independent open description per contender.
        let directory = File::from(
            openat(
                authorized_root,
                ".",
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::empty(),
            )
            .map_err(|error| ReplicaLockError::Io(error.into()))?,
        );
        flock(&directory, FlockOperation::NonBlockingLockExclusive).map_err(|error| {
            if error == Errno::WOULDBLOCK {
                ReplicaLockError::Busy
            } else {
                ReplicaLockError::Io(error.into())
            }
        })?;
        Ok(Self { directory })
    }

    /// Match a newly authorized directory, not merely a previously pinned FD.
    pub fn matches_root(&self, current_root: &File) -> io::Result<bool> {
        let held = self.directory.metadata()?;
        let current = current_root.metadata()?;
        Ok(current.is_dir() && (held.dev(), held.ino()) == (current.dev(), current.ino()))
    }
}
