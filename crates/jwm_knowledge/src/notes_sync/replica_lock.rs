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

impl Drop for ReplicaLock {
    fn drop(&mut self) {
        // A concurrent fork can transiently retain this open description
        // despite CLOEXEC. Normal release must not depend on the last
        // inherited descriptor closing. Abnormal process death still uses
        // the kernel's ordinary last-close semantics.
        while let Err(Errno::INTR) = flock(&self.directory, FlockOperation::Unlock) {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_release_does_not_depend_on_an_inherited_description_closing() {
        let path = std::env::temp_dir().join(format!(
            "notes-replica-drop-{}",
            crate::markdown::new_id().unwrap()
        ));
        std::fs::create_dir(&path).unwrap();
        let root = File::open(&path).unwrap();
        let lock = ReplicaLock::try_acquire(&root).unwrap();
        // Model a concurrent fork before CLOEXEC closes this description.
        let inherited = lock.directory.try_clone().unwrap();
        assert!(matches!(
            ReplicaLock::try_acquire(&root),
            Err(ReplicaLockError::Busy)
        ));
        drop(lock);
        let next = ReplicaLock::try_acquire(&root)
            .expect("normal release must unlock its own description");
        drop(inherited);
        assert!(matches!(
            ReplicaLock::try_acquire(&root),
            Err(ReplicaLockError::Busy)
        ));
        drop(next);
        std::fs::remove_dir(&path).unwrap();
    }
}
