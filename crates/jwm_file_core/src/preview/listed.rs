//! Short, read-only observations for one row in a committed local listing.
use super::{PreviewError, ensure_active, io_error};
use crate::{Cancellation, DirectoryHandle, FileIdentity, FileKind, NamespaceObservation};
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, Dir, FileType, Mode, OFlags},
};
use std::{
    ffi::{OsStr, OsString},
    os::unix::ffi::OsStringExt,
    path::Path,
};

/// Count a bounded prefix of the selected directory, never its descendants.
pub const DIRECTORY_PREVIEW_LIMIT: usize = 1_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChildCounts {
    pub files: usize,
    pub folders: usize,
    pub links: usize,
    pub other: usize,
    pub skipped: usize,
    pub truncated: bool,
}

#[derive(Debug)]
pub struct ListedDetails {
    pub observation: NamespaceObservation,
    /// Blocks reported for the selected regular file, including shared blocks.
    pub allocated_bytes: Option<u64>,
    /// Raw target of the pinned link, without resolving or following it.
    pub symlink_target: Option<OsString>,
    /// None for non-directories and directories we cannot enumerate.
    pub children: Option<ChildCounts>,
}

fn count_children(pin: &OwnedFd, cancel: &Cancellation) -> Result<ChildCounts, PreviewError> {
    let fd = fs::openat(
        pin,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(io_error)?;
    let mut result = ChildCounts::default();
    let mut seen = 0;
    for next in Dir::new(fd).map_err(io_error)? {
        ensure_active(cancel)?;
        let Ok(item) = next else {
            result.skipped += 1;
            break;
        };
        let name = item.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        if seen == DIRECTORY_PREVIEW_LIMIT {
            result.truncated = true;
            break;
        }
        seen += 1;
        let kind = match item.file_type() {
            FileType::Unknown => {
                let Ok(stat) = fs::statat(pin, name, AtFlags::SYMLINK_NOFOLLOW) else {
                    result.skipped += 1;
                    continue;
                };
                FileType::from_raw_mode(stat.st_mode)
            }
            known => known,
        };
        match kind {
            FileType::RegularFile => result.files += 1,
            FileType::Directory => result.folders += 1,
            FileType::Symlink => result.links += 1,
            _ => result.other += 1,
        }
    }
    ensure_active(cancel)?;
    Ok(result)
}

impl DirectoryHandle {
    /// Examine one listed name on a worker thread. The item's kind and
    /// identity must still match. Both counts and link text come from the
    /// pinned entry. Recheck the namespace before returning any observations.
    pub fn listed_details(
        &self,
        displayed_parent: &Path,
        name: &OsStr,
        expected: FileIdentity,
        kind: FileKind,
        cancel: &Cancellation,
    ) -> Result<ListedDetails, PreviewError> {
        ensure_active(cancel)?;
        if !crate::mkdir::single_name(name) {
            return Err(PreviewError::InvalidName);
        }
        let (stat, pin) = if kind == FileKind::Other {
            // Metadata only. Never open devices, sockets or FIFOs for I/O.
            let stat = fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW).map_err(io_error)?;
            if matches!(
                FileType::from_raw_mode(stat.st_mode),
                FileType::Directory | FileType::RegularFile | FileType::Symlink
            ) {
                return Err(PreviewError::Changed);
            }
            (stat, None)
        } else {
            let pin = self
                .pin_listed_item(displayed_parent, name, expected, kind)
                .map_err(PreviewError::Io)?;
            (fs::fstat(&pin).map_err(io_error)?, Some(pin))
        };
        let observation = NamespaceObservation::from_stat(&stat).ok_or(PreviewError::Changed)?;
        if observation.metadata.file != expected {
            return Err(PreviewError::Changed);
        }
        ensure_active(cancel)?;
        let mut details = ListedDetails {
            observation,
            allocated_bytes: None,
            symlink_target: None,
            children: None,
        };
        match (kind, pin.as_ref()) {
            (FileKind::Directory, Some(fd)) => match count_children(fd, cancel) {
                Ok(counts) => details.children = Some(counts),
                Err(PreviewError::Io(_)) => {}
                Err(error) => return Err(error),
            },
            (FileKind::Symlink, Some(fd)) => {
                let target = fs::readlinkat(fd, "", Vec::new()).map_err(io_error)?;
                details.symlink_target = Some(OsString::from_vec(target.into_bytes()));
            }
            (FileKind::Regular, _) => {
                details.allocated_bytes = crate::directory_usage::allocated_bytes(&stat);
            }
            _ => {}
        }
        ensure_active(cancel)?;
        if self
            .observe_namespace_child(name)
            .map_err(PreviewError::Io)?
            != Some(observation)
            || Self::open(displayed_parent)
                .map_err(PreviewError::Io)?
                .identity()
                != self.identity()
        {
            return Err(PreviewError::Changed);
        }
        ensure_active(cancel)?;
        Ok(details)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, symlink},
        },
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
                .join(format!("jwm-listed-details-{}-{nonce}", std::process::id()));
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
    fn counts_only_immediate_names_and_reports_truncation_at_the_next_entry() {
        let root = Fixture::new();
        let child = root.0.join("child");
        fs::create_dir_all(child.join("folder")).unwrap();
        fs::write(child.join("folder/nested"), b"nested").unwrap();
        fs::write(child.join(".hidden"), b"x").unwrap();
        symlink("folder", child.join("link")).unwrap();
        let parent = DirectoryHandle::open(&root.0).unwrap();
        let id = DirectoryHandle::open(&child).unwrap().identity();
        let read = |cancel: &Cancellation| {
            parent.listed_details(
                &root.0,
                OsStr::new("child"),
                id,
                FileKind::Directory,
                cancel,
            )
        };
        let cancel = Cancellation::default();
        let counts = || read(&cancel).unwrap().children.unwrap();
        assert_eq!(
            counts(),
            ChildCounts {
                files: 1,
                folders: 1,
                links: 1,
                ..Default::default()
            }
        );
        for i in 3..DIRECTORY_PREVIEW_LIMIT {
            fs::File::create(child.join(i.to_string())).unwrap();
        }
        assert!(!counts().truncated);
        fs::File::create(child.join("last")).unwrap();
        let summary = counts();
        assert!(summary.truncated);
        assert_eq!(
            summary.files + summary.folders + summary.links,
            DIRECTORY_PREVIEW_LIMIT
        );
        cancel.cancel();
        assert!(matches!(read(&cancel), Err(PreviewError::Cancelled)));

        fs::rename(&child, root.0.join("retained")).unwrap();
        symlink("retained", &child).unwrap();
        assert!(read(&Cancellation::default()).is_err());
    }

    #[test]
    fn observes_sparse_files_and_raw_links_without_following_replaced_parents() {
        let root = Fixture::new();
        let path = root.0.join("view");
        fs::create_dir(&path).unwrap();
        let raw = OsStr::from_bytes(b"target-\xff");
        fs::File::create(path.join(raw))
            .unwrap()
            .set_len(1 << 30)
            .unwrap();
        fs::hard_link(path.join(raw), path.join("alias")).unwrap();
        symlink(raw, path.join("link")).unwrap();
        let parent = DirectoryHandle::open(&path).unwrap();
        let read = |name: &OsStr, kind| {
            let id = parent
                .observe_namespace_child(name)
                .unwrap()
                .unwrap()
                .metadata
                .file;
            parent.listed_details(&path, name, id, kind, &Cancellation::default())
        };
        let data = read(raw, FileKind::Regular).unwrap();
        assert_eq!(data.observation.links, 2);
        assert!(data.allocated_bytes.unwrap() < data.observation.metadata.size);
        assert_eq!(
            read(OsStr::new("link"), FileKind::Symlink)
                .unwrap()
                .symlink_target
                .as_deref(),
            Some(raw)
        );
        assert!(read(raw, FileKind::Other).is_err());
        assert!(read(OsStr::new("link"), FileKind::Regular).is_err());
        fs::rename(&path, root.0.join("retained")).unwrap();
        fs::create_dir(&path).unwrap();
        fs::hard_link(root.0.join("retained").join(raw), path.join(raw)).unwrap();
        assert!(read(raw, FileKind::Regular).is_err());
    }
}
