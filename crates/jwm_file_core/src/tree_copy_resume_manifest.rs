//! Deterministic, native-byte witnesses for bounded resumable tree copies.
use crate::{
    Cancellation, DirectoryHandle, FileKind, NamespaceObservation, TreeCopyEntry, TreeCopyPlan,
    checksum::Sha256,
    tree_copy_links::{MemberLinks, TreeLinkGroups},
};
use rustix::{
    fd::OwnedFd,
    fs::{self, FileType, Mode, OFlags, ResolveFlags},
};
use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read},
    os::unix::ffi::OsStrExt,
    path::Path,
};

const WITHIN: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_SYMLINKS)
    .union(ResolveFlags::NO_XDEV);
fn changed() -> io::Error {
    io::Error::other("tree resume witness changed")
}
fn check(cancel: &Cancellation) -> io::Result<()> {
    cancel
        .check()
        .map_err(|_| io::Error::new(io::ErrorKind::Interrupted, "tree resume cancelled"))
}
fn pin(root: &DirectoryHandle, relative: &Path, read: bool) -> io::Result<OwnedFd> {
    let flags = if read { OFlags::RDONLY } else { OFlags::PATH };
    fs::openat2(
        root,
        relative,
        flags | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        WITHIN,
    )
    .map_err(Into::into)
}
fn observation(fd: &OwnedFd) -> io::Result<NamespaceObservation> {
    NamespaceObservation::from_stat(&fs::fstat(fd)?).ok_or_else(changed)
}
pub(crate) fn observe_member(
    root: &DirectoryHandle,
    relative: &Path,
) -> io::Result<NamespaceObservation> {
    observation(&pin(root, relative, false)?)
}
fn bytes(hash: &mut Sha256, value: &[u8]) {
    hash.update(&(value.len() as u64).to_le_bytes());
    hash.update(value);
}
fn witness(hash: &mut Sha256, value: &NamespaceObservation, directory: bool) {
    for n in [
        value.metadata.file.device,
        value.metadata.file.inode,
        u64::from(if directory {
            (value.mode & !0o7777) | 0o700
        } else {
            value.mode
        }),
        u64::from(value.uid),
        u64::from(value.gid),
    ] {
        hash.update(&n.to_le_bytes());
    }
    if !directory {
        for n in [
            value.metadata.size,
            value.metadata.mtime_seconds as u64,
            u64::from(value.metadata.mtime_nanos),
            value.metadata.ctime_seconds as u64,
            u64::from(value.metadata.ctime_nanos),
            value.links,
        ] {
            hash.update(&n.to_le_bytes());
        }
    }
}
fn root(plan: &TreeCopyPlan) -> io::Result<DirectoryHandle> {
    let root = DirectoryHandle::open_without_symlinks(&plan.root)?;
    if root.identity() != plan.identity {
        return Err(changed());
    }
    Ok(root)
}
fn kind_matches(entry: &TreeCopyEntry, actual: &NamespaceObservation) -> bool {
    matches!(
        (entry.kind, FileType::from_raw_mode(actual.mode)),
        (FileKind::Directory, FileType::Directory)
            | (FileKind::Regular, FileType::RegularFile)
            | (FileKind::Symlink, FileType::Symlink)
    )
}
/// Re-observe the complete bounded source topology and all metadata/link bytes.
pub(crate) fn source_manifest(plan: &TreeCopyPlan, cancel: &Cancellation) -> io::Result<[u8; 32]> {
    source_manifest_using(plan, cancel, None)
}

pub(crate) fn relocated_source_manifest(
    plan: &TreeCopyPlan,
    original_root: &Path,
    original_parent: crate::FileIdentity,
    original_observation: NamespaceObservation,
    cancel: &Cancellation,
) -> io::Result<[u8; 32]> {
    source_manifest_using(
        plan,
        cancel,
        Some((original_root, original_parent, original_observation)),
    )
}
fn source_manifest_using(
    plan: &TreeCopyPlan,
    cancel: &Cancellation,
    relocated: Option<(&Path, crate::FileIdentity, NamespaceObservation)>,
) -> io::Result<[u8; 32]> {
    check(cancel)?;
    let current =
        crate::plan_tree_copy(&plan.root, plan.identity, cancel).map_err(|_| changed())?;
    if current.entries != plan.entries {
        return Err(changed());
    }
    let source = root(plan)?;
    let logical_root = relocated.map_or(plan.root.as_path(), |binding| binding.0);
    let parent =
        DirectoryHandle::open_without_symlinks(logical_root.parent().ok_or_else(changed)?)?;
    if relocated.is_some_and(|binding| parent.identity() != binding.1) {
        return Err(changed());
    }
    let mut hash = Sha256::new();
    hash.update(b"jwm-tree-source-v1\0");
    bytes(&mut hash, logical_root.as_os_str().as_bytes());
    for n in [parent.identity().device, parent.identity().inode] {
        hash.update(&n.to_le_bytes());
    }
    let initial_root = NamespaceObservation::from_stat(&fs::fstat(&source)?).ok_or_else(changed)?;
    let logical_observation = if let Some((_, _, expected)) = relocated {
        let mut adjusted = initial_root;
        adjusted.metadata.ctime_seconds = expected.metadata.ctime_seconds;
        adjusted.metadata.ctime_nanos = expected.metadata.ctime_nanos;
        if adjusted != expected {
            return Err(changed());
        }
        expected
    } else {
        initial_root
    };
    witness(&mut hash, &logical_observation, false);
    hash.update(&(plan.entries.len() as u64).to_le_bytes());
    let mut observations = Vec::with_capacity(plan.entries.len());
    for entry in &plan.entries {
        check(cancel)?;
        let fd = pin(&source, &entry.relative, false)?;
        let observed = observation(&fd)?;
        if observed.metadata.file != entry.identity || !kind_matches(entry, &observed) {
            return Err(changed());
        }
        observations.push(observed);
        bytes(&mut hash, entry.relative.as_os_str().as_bytes());
        witness(&mut hash, &observed, false);
        if entry.kind == FileKind::Symlink {
            bytes(&mut hash, fs::readlinkat(&fd, "", Vec::new())?.to_bytes());
        }
        if observation(&fd)? != observed || observe_member(&source, &entry.relative)? != observed {
            return Err(changed());
        }
    }
    let final_plan =
        crate::plan_tree_copy(&plan.root, plan.identity, cancel).map_err(|_| changed())?;
    if final_plan.entries != plan.entries {
        return Err(changed());
    }
    for (entry, expected) in plan.entries.iter().zip(observations) {
        check(cancel)?;
        if observe_member(&source, &entry.relative)? != expected {
            return Err(changed());
        }
    }
    if NamespaceObservation::from_stat(&fs::fstat(&source)?) != Some(initial_root) {
        return Err(changed());
    }
    check(cancel)?;
    Ok(hash.finalize())
}

pub(crate) fn empty_prefix(hard_links: bool) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(if hard_links {
        b"jwm-tree-prefix-v2\0"
    } else {
        b"jwm-tree-prefix-v1\0"
    });
    h.finalize()
}
/// Each receipt binds the exact newly staged inode; directory clocks/link counts
/// are omitted because adding later children legitimately changes them.
pub(crate) fn extend_prefix(
    previous: [u8; 32],
    index: usize,
    entry: &TreeCopyEntry,
    staged: &NamespaceObservation,
    grouped: bool,
) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"jwm-tree-member-v1\0");
    h.update(&previous);
    h.update(&(index as u64).to_le_bytes());
    bytes(&mut h, entry.relative.as_os_str().as_bytes());
    if grouped {
        // Linking a later known name changes nlink and ctime on the first inode.
        // Verify the current link count separately against the observed membership.
        let mut stable = *staged;
        stable.metadata.ctime_seconds = 0;
        stable.metadata.ctime_nanos = 0;
        stable.links = 0;
        witness(&mut h, &stable, false);
    } else {
        witness(&mut h, staged, entry.kind == FileKind::Directory);
    }
    h.finalize()
}
fn verify_member(
    source: &DirectoryHandle,
    staged: &DirectoryHandle,
    entry: &TreeCopyEntry,
    expected_links: u64,
    verify_payload: bool,
    cancel: &Cancellation,
) -> io::Result<NamespaceObservation> {
    let origin = pin(source, &entry.relative, false)?;
    let target = pin(staged, &entry.relative, false)?;
    let before = observation(&origin)?;
    let copied = observation(&target)?;
    if before.metadata.file != entry.identity
        || !kind_matches(entry, &before)
        || !kind_matches(entry, &copied)
    {
        return Err(changed());
    }
    match entry.kind {
        FileKind::Directory => {
            if (!matches!(copied.mode & 0o7777, 0o700 | 0o2700)
                && copied.mode & 0o7777 != before.mode & 0o777)
                || copied.uid != rustix::process::geteuid().as_raw()
            {
                return Err(changed());
            }
        }
        FileKind::Symlink => {
            if copied.uid != rustix::process::geteuid().as_raw() || copied.links != expected_links {
                return Err(changed());
            }
            if fs::readlinkat(&origin, "", Vec::new())? != fs::readlinkat(&target, "", Vec::new())?
            {
                return Err(changed());
            }
        }
        FileKind::Regular => {
            if copied.mode & 0o7777 != before.mode & 0o777
                || copied.uid != rustix::process::geteuid().as_raw()
                || copied.links != expected_links
                || before.metadata.size != copied.metadata.size
            {
                return Err(changed());
            }
            if verify_payload {
                let mut a = File::from(pin(source, &entry.relative, true)?);
                let mut b = File::from(pin(staged, &entry.relative, true)?);
                if NamespaceObservation::from_stat(&fs::fstat(&a)?) != Some(before)
                    || NamespaceObservation::from_stat(&fs::fstat(&b)?) != Some(copied)
                {
                    return Err(changed());
                }
                let mut x = [0; 65536];
                let mut y = [0; 65536];
                loop {
                    check(cancel)?;
                    let n = a.read(&mut x)?;
                    b.read_exact(&mut y[..n])?;
                    if x[..n] != y[..n] {
                        return Err(changed());
                    }
                    if n == 0 {
                        if b.read(&mut y[..1])? != 0 {
                            return Err(changed());
                        }
                        break;
                    }
                }
                if NamespaceObservation::from_stat(&fs::fstat(&a)?) != Some(before)
                    || NamespaceObservation::from_stat(&fs::fstat(&b)?) != Some(copied)
                {
                    return Err(changed());
                }
            }
        }
        _ => return Err(changed()),
    }
    if observation(&origin)? != before
        || observation(&target)? != copied
        || observe_member(source, &entry.relative)? != before
        || observe_member(staged, &entry.relative)? != copied
    {
        return Err(changed());
    }
    Ok(copied)
}
/// Validate one just-published member and advance the same canonical chain used
/// by a full restart scan. Normal execution performs no prefix-wide rescan.
pub(crate) fn extend_staged_prefix(
    plan: &TreeCopyPlan,
    staged: &DirectoryHandle,
    index: usize,
    expected_identity: crate::FileIdentity,
    previous: [u8; 32],
    links: Option<MemberLinks>,
    cancel: &Cancellation,
) -> io::Result<[u8; 32]> {
    check(cancel)?;
    let entry = plan.entries.get(index).ok_or_else(changed)?;
    let source = root(plan)?;
    let observed = verify_member(
        &source,
        staged,
        entry,
        links.map_or(1, |member| member.ordinal),
        links.is_none_or(|member| member.first == index),
        cancel,
    )?;
    if observed.metadata.file != expected_identity {
        return Err(changed());
    }
    check(cancel)?;
    Ok(extend_prefix(
        previous,
        index,
        entry,
        &observed,
        links.is_some(),
    ))
}

/// Accept only the exact known prefix membership, never unrelated stage objects.
pub(crate) fn staged_prefix(
    plan: &TreeCopyPlan,
    staged: &DirectoryHandle,
    completed: usize,
    hard_links: bool,
    cancel: &Cancellation,
) -> io::Result<[u8; 32]> {
    staged_prefix_allow_next(plan, staged, completed, None, hard_links, cancel)
}
pub(crate) fn staged_prefix_allow_next(
    plan: &TreeCopyPlan,
    staged: &DirectoryHandle,
    completed: usize,
    allowed_next: Option<crate::FileIdentity>,
    hard_links: bool,
    cancel: &Cancellation,
) -> io::Result<[u8; 32]> {
    check(cancel)?;
    if completed > plan.entries.len() {
        return Err(changed());
    }
    let stage_path = std::fs::read_link(crate::copy::fd_path(&staged.fd))?;
    let actual =
        crate::plan_tree_copy(&stage_path, staged.identity(), cancel).map_err(|_| changed())?;
    let has_next = actual.entries.len() == completed.saturating_add(1);
    if (actual.entries.len() != completed && !(has_next && allowed_next.is_some()))
        || actual
            .entries
            .iter()
            .zip(&plan.entries)
            .any(|(a, b)| a.relative != b.relative || a.kind != b.kind)
    {
        return Err(changed());
    }
    if has_next
        && (completed == plan.entries.len()
            || Some(actual.entries[completed].identity) != allowed_next)
    {
        return Err(changed());
    }
    let source = root(plan)?;
    let groups = hard_links.then(|| TreeLinkGroups::new(&plan.entries));
    let mut counts = HashMap::new();
    if let Some(groups) = &groups {
        for (index, entry) in actual.entries.iter().enumerate() {
            if let Some(member) = groups.get(index) {
                if actual.entries[member.first].identity != entry.identity {
                    return Err(changed());
                }
                counts.insert(member.first, member.ordinal);
            }
        }
    }
    let mut digest = empty_prefix(hard_links);
    for (index, entry) in plan.entries[..completed].iter().enumerate() {
        check(cancel)?;
        let member = groups.as_ref().and_then(|groups| groups.get(index));
        let copied = verify_member(
            &source,
            staged,
            entry,
            member.map_or(1, |member| counts[&member.first]),
            member.is_none_or(|member| member.first == index),
            cancel,
        )?;
        if copied.metadata.file != actual.entries[index].identity {
            return Err(changed());
        }
        digest = extend_prefix(digest, index, entry, &copied, member.is_some());
    }
    let final_plan =
        crate::plan_tree_copy(&stage_path, staged.identity(), cancel).map_err(|_| changed())?;
    if final_plan.entries != actual.entries {
        return Err(changed());
    }
    check(cancel)?;
    Ok(digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::{
            ffi::OsStringExt,
            fs::{DirBuilderExt, PermissionsExt, symlink},
        },
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "jwm-tree-manifest-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            for name in ["source", "stage"] {
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(path.join(name))
                    .unwrap();
            }
            Self(path)
        }
        fn plan(&self) -> TreeCopyPlan {
            let source = DirectoryHandle::open(&self.0.join("source")).unwrap();
            crate::plan_tree_copy(
                &self.0.join("source"),
                source.identity(),
                &Cancellation::default(),
            )
            .unwrap()
        }
        fn stage(&self) -> DirectoryHandle {
            DirectoryHandle::open(&self.0.join("stage")).unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn manifest_binds_raw_names_link_bytes_and_full_source_metadata() {
        let f = Fixture::new();
        let raw = std::ffi::OsString::from_vec(b"raw-\xff".to_vec());
        fs::write(f.0.join("source").join(&raw), b"original").unwrap();
        fs::set_permissions(
            f.0.join("source").join(&raw),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        symlink(&raw, f.0.join("source/link")).unwrap();
        let plan = f.plan();
        let cancel = Cancellation::default();
        let before = source_manifest(&plan, &cancel).unwrap();
        assert_eq!(source_manifest(&plan, &cancel).unwrap(), before);
        let member = f.0.join("source").join(raw);
        let mode = fs::metadata(&member).unwrap().permissions().mode();
        fs::set_permissions(member, fs::Permissions::from_mode(mode ^ 0o100)).unwrap();
        assert_ne!(source_manifest(&plan, &cancel).unwrap(), before);
        fs::remove_file(f.0.join("source/link")).unwrap();
        symlink("different", f.0.join("source/link")).unwrap();
        if let Ok(changed) = source_manifest(&plan, &cancel) {
            assert_ne!(changed, before);
        }
    }
    #[test]
    fn prefix_rejects_unknown_members_and_changed_bytes_and_binds_candidate_inode() {
        let f = Fixture::new();
        let cancel = Cancellation::default();
        fs::write(f.0.join("source/a"), b"payload").unwrap();
        fs::write(f.0.join("source/b"), b"next").unwrap();
        fs::copy(f.0.join("source/a"), f.0.join("stage/a")).unwrap();
        let plan = f.plan();
        let stage = f.stage();
        let first = staged_prefix(&plan, &stage, 1, false, &cancel).unwrap();
        let first_id = observe_member(&stage, Path::new("a"))
            .unwrap()
            .metadata
            .file;
        assert_eq!(
            extend_staged_prefix(
                &plan,
                &stage,
                0,
                first_id,
                empty_prefix(false),
                None,
                &cancel
            )
            .unwrap(),
            first
        );
        let mut wrong_first = first_id;
        wrong_first.inode = wrong_first.inode.wrapping_add(1);
        assert!(
            extend_staged_prefix(
                &plan,
                &stage,
                0,
                wrong_first,
                empty_prefix(false),
                None,
                &cancel
            )
            .is_err()
        );
        fs::copy(f.0.join("source/b"), f.0.join("stage/b")).unwrap();
        assert!(staged_prefix(&plan, &stage, 1, false, &cancel).is_err());
        let next = observe_member(&stage, Path::new("b")).unwrap();
        assert_eq!(
            staged_prefix_allow_next(&plan, &stage, 1, Some(next.metadata.file), false, &cancel)
                .unwrap(),
            first
        );
        let mut wrong = next.metadata.file;
        wrong.inode = wrong.inode.wrapping_add(1);
        assert!(staged_prefix_allow_next(&plan, &stage, 1, Some(wrong), false, &cancel).is_err());
        assert_eq!(
            extend_staged_prefix(&plan, &stage, 1, next.metadata.file, first, None, &cancel)
                .unwrap(),
            staged_prefix(&plan, &stage, 2, false, &cancel).unwrap()
        );
        fs::write(f.0.join("stage/a"), b"PAYLOAD").unwrap();
        assert!(staged_prefix(&plan, &stage, 2, false, &cancel).is_err());
    }
    #[test]
    fn directory_prefix_ignores_child_clock_changes_but_binds_identity_and_mode() {
        let f = Fixture::new();
        let cancel = Cancellation::default();
        for prefix in ["source", "stage"] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(f.0.join(prefix).join("a"))
                .unwrap();
        }
        fs::write(f.0.join("source/a/child"), b"child").unwrap();
        let plan = f.plan();
        let stage = f.stage();
        let before = staged_prefix(&plan, &stage, 1, false, &cancel).unwrap();
        fs::copy(f.0.join("source/a/child"), f.0.join("stage/a/child")).unwrap();
        let next = observe_member(&stage, Path::new("a/child")).unwrap();
        assert_eq!(
            staged_prefix_allow_next(&plan, &stage, 1, Some(next.metadata.file), false, &cancel)
                .unwrap(),
            before
        );
        fs::set_permissions(f.0.join("stage/a"), fs::Permissions::from_mode(0o2700)).unwrap();
        assert_eq!(
            staged_prefix_allow_next(&plan, &stage, 1, Some(next.metadata.file), false, &cancel)
                .unwrap(),
            before
        );
        fs::set_permissions(f.0.join("stage/a"), fs::Permissions::from_mode(0o777)).unwrap();
        assert!(staged_prefix(&plan, &stage, 2, false, &cancel).is_err());
    }
}
