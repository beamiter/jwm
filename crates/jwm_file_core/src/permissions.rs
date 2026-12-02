//! Safe Unix permission editing for owned local regular files and directories.
//! Never follows the final path component and verifies file identity before
//! and after applying mode bits.
use crate::{FileIdentity, copy::fd_path};
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, FileType, Mode, OFlags},
    io::Errno,
    process::geteuid,
};
use std::{
    fmt, io,
    path::{Path, PathBuf},
};

#[cfg(test)]
mod acceptance;

#[derive(Debug)]
pub enum PermissionError {
    InvalidMode,
    Unsupported,
    NotOwned,
    Changed,
    Io(io::Error),
}

impl fmt::Display for PermissionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidMode => f.write_str("权限位无效"),
            Self::Unsupported => f.write_str("仅支持修改普通文件和目录的权限"),
            Self::NotOwned => f.write_str("只有文件所有者可以修改权限"),
            Self::Changed => f.write_str("目标项目已变化，请重新打开属性后再试"),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for PermissionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

/// Effective Unix user ID of the current process.
pub fn current_effective_uid() -> u32 {
    geteuid().as_raw()
}

/// One verified owned inode, retained through permission editing and sync.
#[derive(Debug)]
pub struct PermissionTarget {
    pin: OwnedFd,
    displayed_path: PathBuf,
    recorded_path: PathBuf,
    identity: FileIdentity,
    mode: u32,
    kind: FileType,
}

#[derive(Debug)]
pub enum PermissionEvidence {
    Synced,
    /// The permission syscall returned an error that may follow a change.
    ChangeUnconfirmed(io::Error),
    /// The selected inode was changed, but its exact sync was not confirmed.
    SyncUnconfirmed(io::Error),
    /// The selected inode or its post-condition could not be verified.
    ObservationUnconfirmed(io::Error),
}

/// Native observation retained even after a permission change becomes uncertain.
/// Keeping this receipt pins the original inode, including at mode 0000.
#[derive(Debug)]
pub struct PermissionReceipt {
    target: PermissionTarget,
    pub before_mode: u32,
    pub requested_mode: u32,
    pub actual_mode: Option<u32>,
    pub evidence: PermissionEvidence,
}

impl PermissionReceipt {
    pub fn identity(&self) -> FileIdentity {
        self.target.identity
    }
    pub fn recorded_path(&self) -> &Path {
        &self.target.recorded_path
    }
    pub fn is_synced(&self) -> bool {
        matches!(self.evidence, PermissionEvidence::Synced)
    }
}

impl PermissionTarget {
    pub fn open(path: &Path, expected: FileIdentity) -> Result<Self, PermissionError> {
        if !path.is_absolute() {
            return Err(PermissionError::InvalidMode);
        }
        let pin = fs::open(
            path,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| PermissionError::Io(error.into()))?;
        let before = fs::fstat(&pin).map_err(|error| PermissionError::Io(error.into()))?;
        if before.st_dev != expected.device || before.st_ino != expected.inode {
            return Err(PermissionError::Changed);
        }
        let kind = FileType::from_raw_mode(before.st_mode);
        if !matches!(kind, FileType::RegularFile | FileType::Directory) {
            return Err(PermissionError::Unsupported);
        }
        if before.st_uid != geteuid().as_raw() {
            return Err(PermissionError::NotOwned);
        }
        let recorded_path = std::fs::read_link(fd_path(&pin)).map_err(PermissionError::Io)?;
        if !recorded_path.is_absolute() {
            return Err(PermissionError::Changed);
        }
        Ok(Self {
            pin,
            displayed_path: path.to_path_buf(),
            recorded_path,
            identity: expected,
            mode: before.st_mode & 0o7777,
            kind,
        })
    }

    pub fn identity(&self) -> FileIdentity {
        self.identity
    }
    pub fn before_mode(&self) -> u32 {
        self.mode
    }
    pub fn recorded_path(&self) -> &Path {
        &self.recorded_path
    }

    /// Change only rwx bits, then sync the exact selected inode when a readable
    /// descriptor is available. No path is reopened for the chmod itself.
    pub fn apply(self, rwx_bits: u32) -> Result<PermissionReceipt, PermissionError> {
        self.apply_with_sync(rwx_bits, |fd| fs::fsync(fd).map_err(io::Error::from))
    }

    fn readable(&self) -> io::Result<OwnedFd> {
        let mut flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
        if self.kind == FileType::Directory {
            flags |= OFlags::DIRECTORY;
        }
        let fd = fs::open(fd_path(&self.pin), flags, Mode::empty())?;
        let live = fs::fstat(&fd)?;
        if live.st_dev != self.identity.device || live.st_ino != self.identity.inode {
            return Err(io::Error::other("permission sync descriptor changed"));
        }
        Ok(fd)
    }

    fn apply_with_sync(
        self,
        rwx_bits: u32,
        sync: impl FnOnce(&OwnedFd) -> io::Result<()>,
    ) -> Result<PermissionReceipt, PermissionError> {
        if rwx_bits > 0o777 {
            return Err(PermissionError::InvalidMode);
        }
        let before = fs::fstat(&self.pin).map_err(|error| PermissionError::Io(error.into()))?;
        if before.st_dev != self.identity.device || before.st_ino != self.identity.inode {
            return Err(PermissionError::Changed);
        }
        if before.st_uid != geteuid().as_raw() {
            return Err(PermissionError::NotOwned);
        }
        let before_mode = before.st_mode & 0o7777;
        if before_mode != self.mode {
            return Err(PermissionError::Changed);
        }
        let requested_mode = (before_mode & 0o7000) | rwx_bits;
        let mode = Mode::from_raw_mode(requested_mode);
        let real = match self.readable() {
            Ok(fd) => Some(fd),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => None,
            Err(error) => return Err(PermissionError::Io(error)),
        };
        let changed = if let Some(real) = real.as_ref() {
            #[cfg(test)]
            acceptance::before_apply(acceptance::ApplyVia::ReadableFd);
            fs::fchmod(real, mode)
        } else {
            // Only the already verified O_PATH inode is resolved here. The
            // original parent/leaf can be concurrently replaced or symlinked.
            #[cfg(test)]
            acceptance::before_apply(acceptance::ApplyVia::AccessFallback);
            fs::chmodat(fs::CWD, fd_path(&self.pin), mode, AtFlags::empty())
        };
        if let Err(error) = changed
            && matches!(
                error,
                Errno::ACCESS | Errno::PERM | Errno::ROFS | Errno::INVAL
            )
        {
            return Err(PermissionError::Io(error.into()));
        }
        // A mode-0000 restore may acquire a readable fd only after chmod. It
        // still reopens the held inode, never the mutable original pathname.
        let synced = match real {
            Some(real) => sync(&real),
            None => self.readable().and_then(|real| sync(&real)),
        };
        let after = fs::fstat(&self.pin).map_err(io::Error::from);
        let actual_mode = after
            .as_ref()
            .ok()
            .filter(|after| {
                after.st_dev == self.identity.device && after.st_ino == self.identity.inode
            })
            .map(|after| after.st_mode & 0o7777);
        let owner_matches = after
            .as_ref()
            .is_ok_and(|after| after.st_uid == before.st_uid);
        let evidence = if let Err(error) = changed {
            PermissionEvidence::ChangeUnconfirmed(error.into())
        } else if let Err(error) = after {
            PermissionEvidence::ObservationUnconfirmed(error)
        } else if let Err(error) = synced {
            PermissionEvidence::SyncUnconfirmed(error)
        } else if !owner_matches {
            PermissionEvidence::ObservationUnconfirmed(io::Error::other("permission owner changed"))
        } else if actual_mode != Some(requested_mode) {
            PermissionEvidence::ObservationUnconfirmed(io::Error::other(
                "permission post-condition changed",
            ))
        } else if !fs::statat(fs::CWD, &self.displayed_path, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(
            |after| {
                after.st_dev == self.identity.device
                    && after.st_ino == self.identity.inode
                    && after.st_mode & 0o7777 == requested_mode
            },
        ) {
            PermissionEvidence::ObservationUnconfirmed(io::Error::other(
                "selected permission path changed",
            ))
        } else {
            PermissionEvidence::Synced
        };
        Ok(PermissionReceipt {
            target: self,
            before_mode,
            requested_mode,
            actual_mode,
            evidence,
        })
    }
}

/// Backward-compatible rwx editing. The mode result retains its original
/// observation semantics. Call PermissionTarget::apply for explicit durability.
pub fn set_permissions_at(
    path: &Path,
    expected: FileIdentity,
    rwx_bits: u32,
) -> Result<u32, PermissionError> {
    if !path.is_absolute() || rwx_bits > 0o777 {
        return Err(PermissionError::InvalidMode);
    }
    let receipt = PermissionTarget::open(path, expected)?.apply(rwx_bits)?;
    match receipt.evidence {
        PermissionEvidence::ChangeUnconfirmed(error) => Err(PermissionError::Io(error)),
        PermissionEvidence::ObservationUnconfirmed(error) if receipt.actual_mode.is_none() => {
            Err(PermissionError::Io(error))
        }
        _ => receipt.actual_mode.ok_or(PermissionError::Changed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs as stdfs,
        os::unix::fs::{MetadataExt, PermissionsExt, symlink},
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "jwm-permissions-{label}-{}-{nonce}",
                std::process::id()
            ));
            stdfs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            if let Ok(entries) = stdfs::read_dir(&self.0) {
                for entry in entries.flatten() {
                    let _ =
                        stdfs::set_permissions(entry.path(), stdfs::Permissions::from_mode(0o700));
                }
            }
            let _ = stdfs::remove_dir_all(&self.0);
        }
    }

    fn identity(path: &Path) -> FileIdentity {
        let meta = stdfs::symlink_metadata(path).unwrap();
        FileIdentity {
            device: meta.dev(),
            inode: meta.ino(),
        }
    }

    #[test]
    fn updates_regular_directory_and_mode_zero_and_refuses_symlinks_or_stale_identity() {
        let root = TempDir::new("basic");
        let script = root.0.join("run.sh");
        stdfs::write(&script, b"#!/bin/sh\n").unwrap();
        stdfs::set_permissions(&script, stdfs::Permissions::from_mode(0o644)).unwrap();
        let id = identity(&script);

        let updated = set_permissions_at(&script, id, 0o755).unwrap();
        assert_eq!(updated & 0o777, 0o755);
        assert_eq!(stdfs::metadata(&script).unwrap().mode() & 0o777, 0o755);

        let zero = root.0.join("locked.txt");
        stdfs::write(&zero, b"locked").unwrap();
        stdfs::set_permissions(&zero, stdfs::Permissions::from_mode(0o000)).unwrap();
        let zero_id = identity(&zero);
        let restored = set_permissions_at(&zero, zero_id, 0o600).unwrap();
        assert_eq!(restored & 0o777, 0o600);

        let folder = root.0.join("subdir");
        stdfs::create_dir(&folder).unwrap();
        let folder_id = identity(&folder);
        let folder_mode = set_permissions_at(&folder, folder_id, 0o700).unwrap();
        assert_eq!(folder_mode & 0o777, 0o700);

        let link = root.0.join("alias.sh");
        symlink(&script, &link).unwrap();
        assert!(matches!(
            set_permissions_at(&link, identity(&link), 0o644),
            Err(PermissionError::Unsupported)
        ));

        let wrong_id = FileIdentity {
            device: id.device,
            inode: id.inode.wrapping_add(1),
        };
        assert!(matches!(
            set_permissions_at(&script, wrong_id, 0o600),
            Err(PermissionError::Changed)
        ));
        assert!(matches!(
            set_permissions_at(&script, id, 0o7777),
            Err(PermissionError::InvalidMode)
        ));
        let prepared = PermissionTarget::open(&script, id).unwrap();
        assert_eq!(prepared.identity(), id);
        assert_eq!(prepared.before_mode(), 0o755);
        let receipt = prepared
            .apply_with_sync(0o640, |fd| {
                let observed = fs::fstat(fd).unwrap();
                assert_eq!(observed.st_dev, id.device);
                assert_eq!(observed.st_ino, id.inode);
                Err(io::Error::other("injected exact-inode sync failure"))
            })
            .unwrap();
        assert_eq!(receipt.identity(), id);
        assert_eq!(receipt.before_mode, 0o755);
        assert_eq!(receipt.requested_mode, 0o640);
        assert_eq!(receipt.actual_mode, Some(0o640));
        assert!(matches!(
            receipt.evidence,
            PermissionEvidence::SyncUnconfirmed(_)
        ));
        assert!(!receipt.is_synced());
        let restored = PermissionTarget::open(&script, id)
            .unwrap()
            .apply(0o600)
            .unwrap();
        assert!(restored.is_synced());
        assert_eq!(restored.actual_mode, Some(0o600));
        let prepared = PermissionTarget::open(&script, id).unwrap();
        stdfs::set_permissions(&script, stdfs::Permissions::from_mode(0o640)).unwrap();
        assert!(matches!(
            prepared.apply(0o777),
            Err(PermissionError::Changed)
        ));
        assert_eq!(
            stdfs::symlink_metadata(&script).unwrap().mode() & 0o7777,
            0o640
        );
        assert_eq!(identity(&script), id);
    }
}
