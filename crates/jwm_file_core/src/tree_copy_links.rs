//! Hard-link membership within one observed directory tree.
use crate::{DirectoryHandle, FileIdentity, FileKind, NamespaceObservation, TreeCopyEntry};
use rustix::fs::{self, AtFlags, CWD, FileType, Mode, OFlags, ResolveFlags};
use std::{collections::HashMap, ffi::OsStr, io, path::Path};

#[derive(Clone, Copy)]
pub(crate) struct MemberLinks {
    pub first: usize,
    /// Link count after this member is published, including it.
    pub ordinal: u64,
}

pub(crate) struct TreeLinkGroups {
    members: Vec<Option<MemberLinks>>,
    has_groups: bool,
}

impl TreeLinkGroups {
    pub(crate) fn new(entries: &[TreeCopyEntry]) -> Self {
        let mut members = vec![None; entries.len()];
        let mut groups = HashMap::<FileIdentity, MemberLinks>::new();
        let mut has_groups = false;
        for (index, entry) in entries.iter().enumerate() {
            if !matches!(entry.kind, FileKind::Regular | FileKind::Symlink) {
                continue;
            }
            let group = groups.entry(entry.identity).or_insert(MemberLinks {
                first: index,
                ordinal: 0,
            });
            group.ordinal += 1;
            if group.first != index {
                has_groups = true;
                members[group.first] = Some(MemberLinks {
                    first: group.first,
                    ordinal: 1,
                });
                members[index] = Some(*group);
            }
        }
        Self {
            members,
            has_groups,
        }
    }

    pub(crate) fn has_groups(&self) -> bool {
        self.has_groups
    }

    pub(crate) fn get(&self, index: usize) -> Option<MemberLinks> {
        self.members[index]
    }
}

pub(crate) fn link_staged_member(
    root: &DirectoryHandle,
    relative: &Path,
    expected: FileIdentity,
    parent: &DirectoryHandle,
    name: &OsStr,
) -> io::Result<()> {
    let pin = fs::openat2(
        &root.fd,
        relative,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?;
    let saved = fs::fstat(&pin)?;
    if saved.st_dev != expected.device
        || saved.st_ino != expected.inode
        || !matches!(
            FileType::from_raw_mode(saved.st_mode),
            FileType::RegularFile | FileType::Symlink
        )
    {
        return Err(io::Error::other("hard-link leader changed"));
    }
    // Follow the procfs descriptor link to the pinned inode, including when the inode is itself a symlink.
    fs::linkat(
        CWD,
        crate::copy::fd_path(&pin),
        &parent.fd,
        name,
        AtFlags::SYMLINK_FOLLOW,
    )?;
    Ok(())
}

pub(crate) fn follows_link_removal(
    before: NamespaceObservation,
    after: NamespaceObservation,
) -> bool {
    if after.links.checked_add(1) != Some(before.links)
        || (after.metadata.ctime_seconds, after.metadata.ctime_nanos)
            < (before.metadata.ctime_seconds, before.metadata.ctime_nanos)
    {
        return false;
    }
    let mut normalized = after;
    normalized.links = before.links;
    normalized.metadata.ctime_seconds = before.metadata.ctime_seconds;
    normalized.metadata.ctime_nanos = before.metadata.ctime_nanos;
    normalized == before
}
