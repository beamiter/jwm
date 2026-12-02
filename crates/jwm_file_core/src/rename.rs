use crate::{DirectoryHandle, FileIdentity, FileKind, NamespaceObservation};
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, Mode, OFlags, RenameFlags},
};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::path::Path;

#[derive(Debug)]
pub enum RenameError {
    InvalidName,
    ParentChanged,
    SourceChanged,
    Io(io::Error),
}

impl fmt::Display for RenameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName => f.write_str("expected a single file or directory name"),
            Self::ParentChanged => f.write_str("directory changed before rename"),
            Self::SourceChanged => f.write_str("selected item changed before rename"),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for RenameError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

/// An in-memory, same-directory rename result. Keep the original inode
/// alive so its device/inode pair cannot be recycled while undo is offered.
#[derive(Debug)]
pub struct RenameReceipt {
    pin: OwnedFd,
    directory: FileIdentity,
    previous: OsString,
    current: OsString,
    file: FileIdentity,
    kind: FileKind,
}

impl RenameReceipt {
    pub fn previous_name(&self) -> &OsStr {
        &self.previous
    }

    pub fn current_name(&self) -> &OsStr {
        &self.current
    }

    pub fn item_identity(&self) -> FileIdentity {
        self.file
    }

    pub fn item_kind(&self) -> FileKind {
        self.kind
    }

    pub fn directory_identity(&self) -> FileIdentity {
        self.directory
    }

    /// Observe the current named output through the original pre-rename pin.
    /// The caller must separately confirm namespace sync before saving this as
    /// durable reversal evidence. Missing or replaced output yields no witness.
    pub fn observe_current(&self, parent: &DirectoryHandle) -> io::Result<NamespaceObservation> {
        if parent.identity() != self.directory {
            return Err(io::Error::other("rename parent changed before observation"));
        }
        let observed =
            crate::namespace_reversal::observe_named_pin(parent, &self.current, &self.pin)?;
        if observed.metadata.file != self.file {
            return Err(io::Error::other("rename output identity changed"));
        }
        Ok(observed)
    }

    /// Reverse a rename if the bound directory and item still match and the
    /// original name is free. Does not overwrite, remove a replacement, or
    /// reconstruct paths from display text. Concurrent namespace changes
    /// can still race the final check as with an ordinary rename.
    pub fn undo(
        &self,
        directory: &DirectoryHandle,
        displayed_path: &Path,
    ) -> Result<(), RenameError> {
        self.undo_verified(directory, displayed_path).map(|_| ())
    }

    /// Reverse the rename and verify the original name still denotes the
    /// pinned item afterward. False means the rename happened but its output
    /// could not be verified, so callers must retire the receipt. An error
    /// means this call did not perform the reverse rename.
    pub fn undo_verified(
        &self,
        directory: &DirectoryHandle,
        displayed_path: &Path,
    ) -> Result<bool, RenameError> {
        if directory.identity() != self.directory {
            return Err(RenameError::ParentChanged);
        }
        let stat = fs::fstat(&self.pin).map_err(|e| RenameError::Io(e.into()))?;
        if stat.st_ino != self.file.inode || stat.st_dev != self.file.device {
            return Err(RenameError::SourceChanged);
        }
        directory.rename_child_no_replace(
            displayed_path,
            &self.current,
            self.file,
            &self.previous,
        )?;
        Ok(
            fs::statat(&directory.fd, &self.previous, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(
                |stat| stat.st_ino == self.file.inode && stat.st_dev == self.file.device,
            ),
        )
    }
}

impl DirectoryHandle {
    /// Rename as usual, returning an undo token only if the result still
    /// refers to the same pinned item observed before the rename.
    pub fn rename_child_recorded(
        &self,
        displayed_path: &Path,
        old: &OsStr,
        expected: FileIdentity,
        new: &OsStr,
    ) -> Result<Option<RenameReceipt>, RenameError> {
        if !crate::mkdir::single_name(old) || !crate::mkdir::single_name(new) || old == new {
            return Err(RenameError::InvalidName);
        }
        let pin = fs::openat(
            &self.fd,
            old,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| {
            if e == rustix::io::Errno::NOENT {
                RenameError::SourceChanged
            } else {
                RenameError::Io(e.into())
            }
        })?;
        let before = fs::fstat(&pin).map_err(|e| RenameError::Io(e.into()))?;
        if before.st_ino != expected.inode || before.st_dev != expected.device {
            return Err(RenameError::SourceChanged);
        }
        self.rename_child_no_replace(displayed_path, old, expected, new)?;
        Ok(self.completed_rename_receipt(old, expected, new, pin))
    }

    /// Reuse the caller's original O_PATH pin after a successful rename.
    /// A missing or replaced output removes undo authority without changing
    /// the successful mutation's outcome.
    pub(crate) fn completed_rename_receipt(
        &self,
        old: &OsStr,
        expected: FileIdentity,
        new: &OsStr,
        pin: OwnedFd,
    ) -> Option<RenameReceipt> {
        let pinned = fs::fstat(&pin).ok()?;
        if pinned.st_ino != expected.inode || pinned.st_dev != expected.device {
            return None;
        }
        let kind = match fs::FileType::from_raw_mode(pinned.st_mode) {
            fs::FileType::RegularFile => FileKind::Regular,
            fs::FileType::Directory => FileKind::Directory,
            fs::FileType::Symlink => FileKind::Symlink,
            _ => FileKind::Other,
        };
        let unchanged = fs::statat(&self.fd, new, AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|after| after.st_ino == expected.inode && after.st_dev == expected.device);
        // An unprovable receipt is not a rollback; the initial operation above
        // did succeed, so never report a rename failure simply for missing undo.
        unchanged.then(|| RenameReceipt {
            pin,
            directory: self.identity(),
            previous: old.to_owned(),
            current: new.to_owned(),
            file: expected,
            kind,
        })
    }

    /// Rename a selected child in place, with atomic no-replace on Linux.
    /// A mismatch observed before the operation is rejected; other processes
    /// may still change the namespace between the identity check and rename.
    pub fn rename_child_no_replace(
        &self,
        displayed_path: &Path,
        old: &OsStr,
        expected_child: FileIdentity,
        new: &OsStr,
    ) -> Result<(), RenameError> {
        if !crate::mkdir::single_name(old) || !crate::mkdir::single_name(new) || old == new {
            return Err(RenameError::InvalidName);
        }
        let current = Self::open(displayed_path).map_err(RenameError::Io)?;
        if current.identity() != self.identity() {
            return Err(RenameError::ParentChanged);
        }
        let stat = fs::statat(&self.fd, old, AtFlags::SYMLINK_NOFOLLOW).map_err(|e| {
            if e == rustix::io::Errno::NOENT {
                RenameError::SourceChanged
            } else {
                RenameError::Io(e.into())
            }
        })?;
        if expected_child.device != stat.st_dev || expected_child.inode != stat.st_ino {
            return Err(RenameError::SourceChanged);
        }
        fs::renameat_with(&self.fd, old, &self.fd, new, RenameFlags::NOREPLACE)
            .map_err(|error| RenameError::Io(error.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::{
        ffi::OsStringExt,
        fs::{DirBuilderExt, MetadataExt, symlink},
        net::UnixListener,
    };

    #[test]
    fn receipt_metadata_preserves_raw_previous_name_identity_and_all_item_kinds() {
        let root = std::env::temp_dir().join(format!(
            "jwm-rename-receipt-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let directory = DirectoryHandle::open_without_symlinks(&root).unwrap();
        for (index, kind) in [
            FileKind::Regular,
            FileKind::Directory,
            FileKind::Symlink,
            FileKind::Other,
        ]
        .into_iter()
        .enumerate()
        {
            let mut bytes = format!("raw-{index}-").into_bytes();
            bytes.push(0x80);
            let old = OsString::from_vec(bytes);
            let new = OsString::from(format!("renamed-{index}"));
            let path = root.join(&old);
            let _socket = match kind {
                FileKind::Regular => {
                    std::fs::write(&path, b"payload").unwrap();
                    None
                }
                FileKind::Directory => {
                    std::fs::create_dir(&path).unwrap();
                    None
                }
                FileKind::Symlink => {
                    symlink("missing", &path).unwrap();
                    None
                }
                FileKind::Other => Some(UnixListener::bind(&path).unwrap()),
            };
            let before = std::fs::symlink_metadata(&path).unwrap();
            let identity = FileIdentity {
                device: before.dev(),
                inode: before.ino(),
            };
            let receipt = directory
                .rename_child_recorded(&root, &old, identity, &new)
                .unwrap()
                .unwrap();
            assert_eq!(receipt.previous_name(), old);
            assert_eq!(receipt.current_name(), new);
            assert_eq!(receipt.item_identity(), identity);
            assert_eq!(receipt.item_kind(), kind);
            directory.sync_entries().unwrap();
            let observation = receipt.observe_current(&directory).unwrap();
            assert_eq!(observation.metadata.file, identity);
            assert_eq!(
                Some(observation.metadata),
                crate::CopyObservation::from_stat(
                    &fs::statat(&directory.fd, &new, AtFlags::SYMLINK_NOFOLLOW).unwrap()
                )
            );
            assert!(receipt.undo_verified(&directory, &root).unwrap());
            let restored = std::fs::symlink_metadata(&path).unwrap();
            assert_eq!(restored.ino(), identity.inode);
            assert_eq!(restored.dev(), identity.device);
        }
    }

    #[test]
    fn output_observation_refuses_a_different_parent_and_replaced_current_name() {
        let root = std::env::temp_dir().join(format!(
            "jwm-rename-observation-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let parent = DirectoryHandle::open(&root).unwrap();
        std::fs::write(root.join("before"), b"pinned original").unwrap();
        let metadata = std::fs::symlink_metadata(root.join("before")).unwrap();
        let expected = FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        let receipt = parent
            .rename_child_recorded(&root, OsStr::new("before"), expected, OsStr::new("after"))
            .unwrap()
            .unwrap();
        parent.sync_entries().unwrap();
        assert_eq!(
            receipt.observe_current(&parent).unwrap().metadata.file,
            expected
        );
        let other = root.join("other-parent");
        std::fs::create_dir(&other).unwrap();
        std::fs::hard_link(root.join("after"), other.join("after")).unwrap();
        let other = DirectoryHandle::open(&other).unwrap();
        assert!(
            receipt.observe_current(&other).is_err(),
            "even a hard link to the same inode cannot substitute another parent"
        );
        std::fs::rename(root.join("after"), root.join("preserved-original")).unwrap();
        std::fs::write(root.join("after"), b"foreign replacement").unwrap();
        assert!(receipt.observe_current(&parent).is_err());
        assert!(matches!(
            receipt.undo_verified(&parent, &root),
            Err(RenameError::SourceChanged)
        ));
        assert_eq!(
            std::fs::read(root.join("after")).unwrap(),
            b"foreign replacement"
        );
        assert_eq!(
            std::fs::read(root.join("preserved-original")).unwrap(),
            b"pinned original"
        );
    }
}
