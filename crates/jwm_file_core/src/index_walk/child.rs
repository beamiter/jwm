//! Observe one raw name beneath a directory recorded by the index walk.

use super::{MAX_PATH, WITHIN_ROOT, identity, invalid, kind, open_entry};
use crate::{Cancellation, DirectoryHandle, FileIdentity, FileKind, ListError};
use rustix::{
    fd::{AsFd, OwnedFd},
    fs::{self, Mode, OFlags},
    io::Errno,
};
use std::{
    ffi::{CStr, CString, OsString},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

/// A watched parent relative to the selected root, with one raw child basename.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexChildKey {
    /// An empty path denotes the selected root.
    pub directory: PathBuf,
    pub directory_identity: FileIdentity,
    pub name: OsString,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IndexChildState {
    /// The basename was absent in the verified parent.
    Missing,
    Present {
        kind: FileKind,
        identity: FileIdentity,
    },
}

pub(crate) fn is_index_basename(bytes: &[u8]) -> bool {
    !matches!(bytes, b"" | b"." | b"..") && !bytes.contains(&b'/') && !bytes.contains(&0)
}

/// Re-observe one child's metadata on a worker. Resolution stays within the
/// selected root and mount. A leaf symlink is reported by its own kind.
/// Only matching absences under the verified parent return `Missing`.
/// A later content read must verify its own handle.
pub fn observe_index_child(
    root: &Path,
    root_identity: FileIdentity,
    key: &IndexChildKey,
    cancel: &Cancellation,
) -> Result<IndexChildState, ListError> {
    observe(root, root_identity, key, cancel, || {})
}

pub(super) fn observe(
    root: &Path,
    root_identity: FileIdentity,
    key: &IndexChildKey,
    cancel: &Cancellation,
    between_observations: impl FnOnce(),
) -> Result<IndexChildState, ListError> {
    let directory = key.directory.as_os_str().as_bytes();
    let name = key.name.as_bytes();
    if !root.is_absolute()
        || !is_index_basename(name)
        || (!directory.is_empty() && !directory.split(|byte| *byte == b'/').all(is_index_basename))
        || directory
            .len()
            .saturating_add(usize::from(!directory.is_empty()))
            .saturating_add(name.len())
            > MAX_PATH
    {
        return Err(invalid(root, "invalid index child path"));
    }
    let name = CString::new(name).map_err(|_| invalid(root, "invalid index child basename"))?;
    let parent_token = if directory.is_empty() {
        Path::new(".")
    } else {
        &key.directory
    };
    let failure = |source| ListError::ReadDirectory {
        path: root.to_path_buf(),
        source,
    };
    let stale = || failure(Errno::STALE.into());
    let open_root = || {
        let held = DirectoryHandle::open_without_symlinks(root).map_err(failure)?;
        if held.identity() != root_identity {
            return Err(stale());
        }
        Ok(held)
    };
    let open_parent = |root: &DirectoryHandle| {
        let parent = fs::openat2(
            &root.fd,
            parent_token,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            WITHIN_ROOT,
        )
        .map_err(|error| failure(error.into()))?;
        let stat = fs::fstat(&parent).map_err(|error| failure(error.into()))?;
        if identity(&stat) != key.directory_identity {
            return Err(stale());
        }
        Ok(parent)
    };

    cancel.check()?;
    let held_root = open_root()?;
    let held_parent = open_parent(&held_root)?;
    let (observed, _held_child) =
        child_state(&held_parent, &name).map_err(|error| failure(error.into()))?;
    between_observations();
    cancel.check()?;
    // Keep the first pins alive while reopening both named directories, so
    // recycling an unlinked inode cannot make a replacement match the receipt.
    let named_root = open_root()?;
    let named_parent = open_parent(&named_root)?;
    let (current, _named_child) =
        child_state(&named_parent, &name).map_err(|error| failure(error.into()))?;
    if current != observed {
        return Err(stale());
    }
    cancel.check()?;
    Ok(current)
}

fn child_state(parent: &OwnedFd, name: &CStr) -> Result<(IndexChildState, Option<OwnedFd>), Errno> {
    let child = match open_entry(parent.as_fd(), name) {
        Ok(child) => child,
        Err(Errno::NOENT) => return Ok((IndexChildState::Missing, None)),
        Err(error) => return Err(error),
    };
    let stat = fs::fstat(&child)?;
    Ok((
        IndexChildState::Present {
            kind: kind(&stat),
            identity: identity(&stat),
        },
        Some(child),
    ))
}
