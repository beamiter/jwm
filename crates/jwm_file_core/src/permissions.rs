//! Safe Unix permission editing for owned local regular files and directories.
//! Never follows the final path component and verifies file identity before
//! and after applying mode bits.
use crate::{DirectoryHandle, FileIdentity, copy::fd_path};
use rustix::{
    fs::{self, AtFlags, FileType, Mode, OFlags},
    io::Errno,
    process::geteuid,
};
use std::{fmt, io, path::Path};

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

/// Update standard Unix `rwx` bits (`0o0777`) on an owned regular file or
/// directory while preserving existing special mode bits (`0o7000`).
/// Runs synchronously; call on a worker thread.
pub fn set_permissions_at(
    path: &Path,
    expected: FileIdentity,
    rwx_bits: u32,
) -> Result<u32, PermissionError> {
    if !path.is_absolute() || rwx_bits > 0o777 {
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
    let final_mode = (before.st_mode & 0o7000) | (rwx_bits & 0o0777);
    let mode = Mode::from_raw_mode(final_mode);

    // `pin` was already opened with O_PATH | O_NOFOLLOW and verified as a
    // regular file or directory; `/proc/self/fd/N` is a procfs magic link, so
    // reopen it without O_NOFOLLOW and recheck identity before fchmod.
    let mut open_flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
    if kind == FileType::Directory {
        open_flags |= OFlags::DIRECTORY;
    }
    match fs::open(fd_path(&pin), open_flags, Mode::empty()) {
        Ok(real_fd) => {
            let live = fs::fstat(&real_fd).map_err(|error| PermissionError::Io(error.into()))?;
            if live.st_dev != expected.device || live.st_ino != expected.inode {
                return Err(PermissionError::Changed);
            }
            fs::fchmod(&real_fd, mode).map_err(|error| PermissionError::Io(error.into()))?;
        }
        Err(Errno::ACCESS) => {
            // Owned files with mode 0000 cannot be opened O_RDONLY. Pin parent,
            // verify the exact leaf identity without following symlinks, and
            // apply chmodat relative to the held parent directory.
            let (Some(parent_path), Some(leaf)) = (path.parent(), path.file_name()) else {
                return Err(PermissionError::InvalidMode);
            };
            let parent = DirectoryHandle::open(parent_path).map_err(PermissionError::Io)?;
            let entry = fs::statat(&parent.fd, leaf, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|error| PermissionError::Io(error.into()))?;
            if entry.st_dev != expected.device
                || entry.st_ino != expected.inode
                || FileType::from_raw_mode(entry.st_mode) != kind
            {
                return Err(PermissionError::Changed);
            }
            fs::chmodat(&parent.fd, leaf, mode, AtFlags::empty())
                .map_err(|error| PermissionError::Io(error.into()))?;
        }
        Err(error) => return Err(PermissionError::Io(error.into())),
    }

    let after = fs::fstat(&pin).map_err(|error| PermissionError::Io(error.into()))?;
    if after.st_dev != expected.device || after.st_ino != expected.inode {
        return Err(PermissionError::Changed);
    }
    Ok(after.st_mode & 0o7777)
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
    }
}
