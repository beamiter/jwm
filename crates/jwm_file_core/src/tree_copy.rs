//! Bounded copy into private staging followed by one no-replace publication.
use crate::copy::CopyProgress;
use crate::{
    Cancellation, CopyDestination, CopyError, CopySource, DirectoryHandle, FileIdentity, FileKind,
    TreeCopyPlan, TreeCopyTargetError, check_tree_copy_target,
    tree_copy_links::{TreeLinkGroups, link_staged_member},
    tree_copy_payload::{self as payload, Payload, PayloadError, pinned_child_dir},
    tree_copy_stage::{STAGED_ROOT, Stage, StageCreateError},
};
use rustix::{
    fs::{self, AtFlags, FileType, Mode, OFlags},
    io::Errno,
};
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
};

#[derive(Debug)]
pub enum TreeCopyError {
    InvalidName,
    Target(TreeCopyTargetError),
    TargetNotPrivate,
    SourceChanged,
    StagingChanged,
    ByteBudget,
    DestinationExists,
    SiblingNamesExhausted,
    Cancelled,
    File(CopyError),
    Io(io::Error),
    CleanupIncomplete {
        cause: Box<TreeCopyError>,
        staging_name: OsString,
    },
}

impl From<StageCreateError> for TreeCopyError {
    fn from(error: StageCreateError) -> Self {
        if error.target_not_private {
            return Self::TargetNotPrivate;
        }
        let cause = Self::Io(error.error);
        if let Some(staging_name) = error.residue {
            Self::CleanupIncomplete {
                cause: Box::new(cause),
                staging_name,
            }
        } else {
            cause
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct TreeCopyReceipt {
    /// Identity of the held staged root before its atomic publication.
    pub identity: FileIdentity,
    pub files: usize,
    pub directories: usize,
    pub bytes: u64,
    /// A name under the destination or an absolute path to a separate staging wrapper.
    pub staging_remains: Option<OsString>,
}

struct Created {
    relative: PathBuf,
    parent: FileIdentity,
    child: FileIdentity,
    kind: FileType,
}

pub(crate) struct TreeCopyOptions<'a> {
    pub(crate) keep_both: bool,
    pub(crate) progress: &'a dyn Fn(CopyProgress),
    pub(crate) before_publish: Option<crate::copy::PublicationCheckpoint<'a>>,
}

fn from_payload(error: PayloadError) -> TreeCopyError {
    match error {
        PayloadError::Changed => TreeCopyError::SourceChanged,
        PayloadError::ByteBudget => TreeCopyError::ByteBudget,
        PayloadError::Cancelled => TreeCopyError::Cancelled,
        PayloadError::Io(error) => TreeCopyError::Io(error),
    }
}

fn from_target(error: TreeCopyTargetError) -> TreeCopyError {
    if matches!(
        error,
        TreeCopyTargetError::Plan(crate::TreeCopyPlanError::Walk(crate::ListError::Cancelled))
    ) {
        TreeCopyError::Cancelled
    } else {
        TreeCopyError::Target(error)
    }
}

fn check(cancel: &Cancellation) -> Result<(), TreeCopyError> {
    cancel.check().map_err(|_| TreeCopyError::Cancelled)
}

fn parts(path: &Path) -> Result<(&Path, &OsStr), TreeCopyError> {
    let name = path.file_name().ok_or(TreeCopyError::InvalidName)?;
    let parent = path.parent().ok_or(TreeCopyError::InvalidName)?;
    if !crate::mkdir::single_name(name) {
        return Err(TreeCopyError::InvalidName);
    }
    Ok((parent, name))
}

fn child(parent: &DirectoryHandle, name: &OsStr) -> Result<(FileIdentity, FileType), Errno> {
    let stat = fs::statat(&parent.fd, name, AtFlags::SYMLINK_NOFOLLOW)?;
    Ok((
        FileIdentity {
            device: stat.st_dev,
            inode: stat.st_ino,
        },
        FileType::from_raw_mode(stat.st_mode),
    ))
}

fn remove_created(tree: &DirectoryHandle, created: &[Created]) -> bool {
    // Never enumerate arbitrary children, follow paths, or delete a
    // substituted item. Failed cleanup leaves private staging for review.
    let mut all = true;
    for item in created.iter().rev() {
        let Ok((relative_parent, name)) = parts(&item.relative) else {
            all = false;
            continue;
        };
        let Ok(parent) = pinned_child_dir(tree, relative_parent) else {
            all = false;
            continue;
        };
        if parent.identity() != item.parent || child(&parent, name) != Ok((item.child, item.kind)) {
            all = false;
            continue;
        }
        let flags = if item.kind == FileType::Directory {
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        if let Err(error) = fs::unlinkat(&parent.fd, name, flags) {
            if error == Errno::ACCESS {
                let _ = fs::chmodat(
                    fs::CWD,
                    crate::copy::fd_path(&parent.fd),
                    Mode::RWXU,
                    AtFlags::empty(),
                );
                if fs::unlinkat(&parent.fd, name, flags).is_ok() {
                    continue;
                }
            }
            all = false;
        }
    }
    all
}

fn fill_tree(
    plan: &TreeCopyPlan,
    measurement: &Payload,
    tree: &DirectoryHandle,
    staging_path: &Path,
    cancel: &Cancellation,
    created: &mut Vec<Created>,
    progress: &dyn Fn(CopyProgress),
) -> Result<(usize, usize, u64), TreeCopyError> {
    let source = DirectoryHandle::open_without_symlinks(&plan.root).map_err(TreeCopyError::Io)?;
    if source.identity() != plan.identity {
        return Err(TreeCopyError::SourceChanged);
    }
    let mut source_dirs = HashMap::from([(PathBuf::new(), plan.identity)]);
    let mut stage_dirs = HashMap::from([(PathBuf::new(), tree.identity())]);
    let (mut files, mut dirs, mut bytes) = (0usize, 1usize, 0u64);
    let groups = TreeLinkGroups::new(&plan.entries);
    for (index, (entry, witness)) in plan.entries.iter().zip(&measurement.observed).enumerate() {
        check(cancel)?;
        let (relative_parent, name) = parts(&entry.relative)?;
        let origin = pinned_child_dir(&source, relative_parent).map_err(from_payload)?;
        let target = pinned_child_dir(tree, relative_parent).map_err(from_payload)?;
        if source_dirs.get(relative_parent) != Some(&origin.identity())
            || stage_dirs.get(relative_parent) != Some(&target.identity())
        {
            return Err(TreeCopyError::SourceChanged);
        }
        let kind = if let Some(group) = groups.get(index).filter(|group| group.first != index) {
            let leader = &created[group.first];
            if child(&origin, name) != Ok((entry.identity, leader.kind)) {
                return Err(TreeCopyError::SourceChanged);
            }
            link_staged_member(tree, &leader.relative, leader.child, &target, name)
                .map_err(TreeCopyError::Io)?;
            files += 1;
            if entry.kind == FileKind::Regular {
                let length = witness.ok_or(TreeCopyError::SourceChanged)?[0];
                bytes += u64::try_from(length).map_err(|_| TreeCopyError::ByteBudget)?;
                progress(CopyProgress::Staging {
                    completed: bytes,
                    total: measurement.bytes,
                });
            }
            leader.kind
        } else {
            match (entry.kind, witness) {
                (FileKind::Directory, None) => {
                    if child(&origin, name) != Ok((entry.identity, FileType::Directory)) {
                        return Err(TreeCopyError::SourceChanged);
                    }
                    fs::mkdirat(&target.fd, name, Mode::RWXU)
                        .map_err(|e| TreeCopyError::Io(e.into()))?;
                    dirs += 1;
                    FileType::Directory
                }
                (FileKind::Regular, Some(observed)) => {
                    let report_file = |event| {
                        if let CopyProgress::Staging { completed, .. } = event {
                            progress(CopyProgress::Staging {
                                completed: bytes.saturating_add(completed).min(measurement.bytes),
                                total: measurement.bytes,
                            });
                        }
                    };
                    let result = target
                        .copy_with_observation_progress(
                            CopySource {
                                parent: &origin,
                                displayed_parent: &plan.root.join(relative_parent),
                                name,
                                expected_file: entry.identity,
                            },
                            CopyDestination {
                                displayed_parent: &staging_path.join(relative_parent),
                                name,
                            },
                            cancel,
                            Some(*observed),
                            Some(&report_file),
                        )
                        .map_err(|error| match error {
                            CopyError::Cancelled => TreeCopyError::Cancelled,
                            other => TreeCopyError::File(other),
                        })?;
                    files += 1;
                    bytes += result.bytes;
                    progress(CopyProgress::Staging {
                        completed: bytes,
                        total: measurement.bytes,
                    });
                    FileType::RegularFile
                }
                (FileKind::Symlink, Some(_)) => {
                    target
                        .copy_symlink_no_replace(
                            CopySource {
                                parent: &origin,
                                displayed_parent: &plan.root.join(relative_parent),
                                name,
                                expected_file: entry.identity,
                            },
                            CopyDestination {
                                displayed_parent: &staging_path.join(relative_parent),
                                name,
                            },
                            cancel,
                        )
                        .map_err(TreeCopyError::File)?;
                    files += 1;
                    FileType::Symlink
                }
                _ => return Err(TreeCopyError::SourceChanged),
            }
        };
        let (id, actual) = child(&target, name).map_err(|e| TreeCopyError::Io(e.into()))?;
        if actual != kind {
            return Err(TreeCopyError::SourceChanged);
        }
        if kind == FileType::Directory {
            source_dirs.insert(entry.relative.clone(), entry.identity);
            stage_dirs.insert(entry.relative.clone(), id);
        }
        created.push(Created {
            relative: entry.relative.clone(),
            parent: target.identity(),
            child: id,
            kind,
        });
    }
    if bytes != measurement.bytes || created.len() != plan.entries.len() {
        return Err(TreeCopyError::SourceChanged);
    }
    Ok((files, dirs, bytes))
}

fn same_destination(target: &DirectoryHandle, path: &Path) -> Result<(), TreeCopyError> {
    let current = DirectoryHandle::open_without_symlinks(path)
        .map_err(|error| TreeCopyError::Target(TreeCopyTargetError::TargetUnavailable(error)))?;
    if current.identity() != target.identity() {
        return Err(TreeCopyError::Target(TreeCopyTargetError::TargetChanged));
    }
    Ok(())
}

fn validate_staging(
    tree: &DirectoryHandle,
    path: &Path,
    created: &[Created],
    cancel: &Cancellation,
) -> Result<(), TreeCopyError> {
    let observed = crate::plan_tree_copy(path, tree.identity(), cancel).map_err(|error| {
        if matches!(
            error,
            crate::TreeCopyPlanError::Walk(crate::ListError::Cancelled)
        ) {
            TreeCopyError::Cancelled
        } else {
            TreeCopyError::StagingChanged
        }
    })?;
    if observed.entries.len() != created.len()
        || observed.entries.iter().zip(created).any(|(now, saved)| {
            now.relative != saved.relative
                || now.identity != saved.child
                || !matches!(
                    (now.kind, saved.kind),
                    (FileKind::Regular, FileType::RegularFile)
                        | (FileKind::Directory, FileType::Directory)
                        | (FileKind::Symlink, FileType::Symlink)
                )
        })
    {
        return Err(TreeCopyError::StagingChanged);
    }
    let mut counts = HashMap::new();
    for saved in created
        .iter()
        .filter(|saved| saved.kind != FileType::Directory)
    {
        *counts.entry(saved.child).or_insert(0u64) += 1;
    }
    for saved in created
        .iter()
        .filter(|saved| saved.kind != FileType::Directory)
    {
        check(cancel)?;
        if crate::tree_copy_resume_manifest::observe_member(tree, &saved.relative)
            .map_err(TreeCopyError::Io)?
            .links
            != counts[&saved.child]
        {
            return Err(TreeCopyError::StagingChanged);
        }
    }
    Ok(())
}

pub(super) fn preserve_directory_metadata(
    plan: &TreeCopyPlan,
    tree: &DirectoryHandle,
) -> Result<(), TreeCopyError> {
    let origin = DirectoryHandle::open_without_symlinks(&plan.root).map_err(TreeCopyError::Io)?;
    if origin.identity() != plan.identity {
        return Err(TreeCopyError::SourceChanged);
    }
    let directories = plan
        .entries
        .iter()
        .rev()
        .filter(|entry| entry.kind == FileKind::Directory)
        .map(|entry| entry.relative.as_path())
        .chain(std::iter::once(Path::new("")));
    for relative in directories {
        let source = pinned_child_dir(&origin, relative).map_err(from_payload)?;
        let target = pinned_child_dir(tree, relative).map_err(from_payload)?;
        let mut meta = fs::fstat(&source.fd).map_err(|error| TreeCopyError::Io(error.into()))?;
        // Moving the staged root across parent directories updates its `..`
        // entry, which requires owner write permission on Linux. Keep `u+w`
        // until publication completes, then restore the exact source mode.
        if relative.as_os_str().is_empty() && meta.st_mode & 0o200 == 0 {
            meta.st_mode |= 0o200;
        }
        let output = std::fs::File::from(
            fs::openat(
                &target.fd,
                ".",
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|error| TreeCopyError::Io(error.into()))?,
        );
        crate::copy::preserve_metadata(&output, &meta).map_err(TreeCopyError::Io)?;
        output.sync_all().map_err(TreeCopyError::Io)?;
    }
    Ok(())
}

pub(super) fn restore_read_only_root_metadata(
    plan: &TreeCopyPlan,
    tree: &DirectoryHandle,
) -> Result<(), TreeCopyError> {
    let origin = DirectoryHandle::open_without_symlinks(&plan.root).map_err(TreeCopyError::Io)?;
    let meta = fs::fstat(&origin.fd).map_err(|error| TreeCopyError::Io(error.into()))?;
    if meta.st_mode & 0o200 != 0 {
        return Ok(());
    }
    let output = std::fs::File::from(
        fs::openat(
            &tree.fd,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| TreeCopyError::Io(error.into()))?,
    );
    crate::copy::preserve_metadata(&output, &meta).map_err(TreeCopyError::Io)?;
    output.sync_all().map_err(TreeCopyError::Io)?;
    Ok(())
}

/// Copy to the observed destination's one explicitly chosen child name.
/// Successful publication is one Linux rename without replacement. No
/// source is removed. Ordinary modes and timestamps are preserved, and interruption or
/// power loss may leave private staging. Call off the UI thread.
pub fn copy_tree_no_replace(
    plan: &TreeCopyPlan,
    target: &DirectoryHandle,
    displayed_target: &Path,
    name: &OsStr,
    cancel: &Cancellation,
) -> Result<TreeCopyReceipt, TreeCopyError> {
    copy_tree_no_replace_with_progress(plan, target, displayed_target, name, cancel, &|_| {})
}

/// Report staged logical bytes and the final publication phase on the worker.
/// Reaching the staged total does not establish publication or copy success.
pub fn copy_tree_no_replace_with_progress(
    plan: &TreeCopyPlan,
    target: &DirectoryHandle,
    displayed_target: &Path,
    name: &OsStr,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
) -> Result<TreeCopyReceipt, TreeCopyError> {
    copy_tree_with_naming(
        plan,
        target,
        displayed_target,
        name,
        cancel,
        TreeCopyOptions {
            keep_both: false,
            progress,
            before_publish: None,
        },
    )
    .map(|(_, receipt)| receipt)
}

/// Copy once into staging, then choose a free native sibling name by bounded
/// no-replace publication attempts. The returned name is the published leaf.
pub fn copy_tree_keep_both_with_progress(
    plan: &TreeCopyPlan,
    target: &DirectoryHandle,
    displayed_target: &Path,
    source_name: &OsStr,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
) -> Result<(OsString, TreeCopyReceipt), TreeCopyError> {
    copy_tree_with_naming(
        plan,
        target,
        displayed_target,
        source_name,
        cancel,
        TreeCopyOptions {
            keep_both: true,
            progress,
            before_publish: None,
        },
    )
}

/// Persist the exact staged root and selected output name before publication.
/// A rejected callback prevents the publish syscall and uses normal cleanup.
pub fn copy_tree_no_replace_checkpointed_with_progress(
    plan: &TreeCopyPlan,
    target: &DirectoryHandle,
    displayed_target: &Path,
    name: &OsStr,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
    before_publish: &dyn Fn(&OsStr, FileIdentity) -> io::Result<()>,
) -> Result<TreeCopyReceipt, TreeCopyError> {
    copy_tree_with_naming(
        plan,
        target,
        displayed_target,
        name,
        cancel,
        TreeCopyOptions {
            keep_both: false,
            progress,
            before_publish: Some(before_publish),
        },
    )
    .map(|(_, receipt)| receipt)
}

pub fn copy_tree_keep_both_checkpointed_with_progress(
    plan: &TreeCopyPlan,
    target: &DirectoryHandle,
    displayed_target: &Path,
    source_name: &OsStr,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
    before_publish: &dyn Fn(&OsStr, FileIdentity) -> io::Result<()>,
) -> Result<(OsString, TreeCopyReceipt), TreeCopyError> {
    copy_tree_with_naming(
        plan,
        target,
        displayed_target,
        source_name,
        cancel,
        TreeCopyOptions {
            keep_both: true,
            progress,
            before_publish: Some(before_publish),
        },
    )
}

pub(crate) fn copy_tree_with_naming(
    plan: &TreeCopyPlan,
    target: &DirectoryHandle,
    displayed_target: &Path,
    name: &OsStr,
    cancel: &Cancellation,
    options: TreeCopyOptions<'_>,
) -> Result<(OsString, TreeCopyReceipt), TreeCopyError> {
    let TreeCopyOptions {
        keep_both,
        progress,
        before_publish,
    } = options;
    progress(CopyProgress::Preparing);
    if !crate::mkdir::single_name(name) || name.len() > 255 {
        return Err(TreeCopyError::InvalidName);
    }
    check(cancel)?;
    check_tree_copy_target(plan, target, displayed_target, cancel).map_err(from_target)?;
    if keep_both {
        let mut available = false;
        for attempt in 1..=crate::copy_names::COPY_NAMES {
            check(cancel)?;
            let candidate = crate::copy_names::sibling_directory_name(name, attempt);
            match child(target, &candidate) {
                Ok(_) => {}
                Err(Errno::NOENT) => {
                    available = true;
                    break;
                }
                Err(error) => return Err(TreeCopyError::Io(error.into())),
            }
        }
        if !available {
            return Err(TreeCopyError::SiblingNamesExhausted);
        }
    } else {
        match child(target, name) {
            Ok(_) => return Err(TreeCopyError::DestinationExists),
            Err(Errno::NOENT) => {}
            Err(e) => return Err(TreeCopyError::Io(e.into())),
        }
    }
    let measurement = payload::measure(plan, cancel).map_err(from_payload)?;
    progress(CopyProgress::Staging {
        completed: 0,
        total: measurement.bytes,
    });
    same_destination(target, displayed_target)?;
    check(cancel)?;
    let stage = Stage::create(target).map_err(TreeCopyError::from)?;
    let staging_name = stage.name().to_owned();
    let tree = match stage.make_tree() {
        Ok(tree) => tree,
        Err(e) => {
            let cause = TreeCopyError::Io(e);
            return Err(if stage.remove_empty_wrapper().is_err() {
                TreeCopyError::CleanupIncomplete {
                    cause: Box::new(cause),
                    staging_name,
                }
            } else {
                cause
            });
        }
    };
    let staging_path = displayed_target.join(stage.name()).join(STAGED_ROOT);
    let published_identity = tree.identity();
    let publish = |name: &OsStr| stage.publish(&tree, name);
    let mut created = Vec::with_capacity(plan.entries.len());
    let operation = (|| {
        let counts = fill_tree(
            plan,
            &measurement,
            &tree,
            &staging_path,
            cancel,
            &mut created,
            progress,
        )?;
        progress(CopyProgress::Finalizing);
        validate_staging(&tree, &staging_path, &created, cancel)?;
        check_tree_copy_target(plan, target, displayed_target, cancel).map_err(from_target)?;
        measurement
            .validate_current(plan, cancel)
            .map_err(from_payload)?;
        preserve_directory_metadata(plan, &tree)?;
        same_destination(target, displayed_target)?;
        check(cancel)?;
        let published_name = if keep_both {
            let mut published = None;
            for attempt in 1..=crate::copy_names::COPY_NAMES {
                check(cancel)?;
                let candidate = crate::copy_names::sibling_directory_name(name, attempt);
                match child(target, &candidate) {
                    Ok(_) => continue,
                    Err(Errno::NOENT) => {}
                    Err(error) => return Err(TreeCopyError::Io(error.into())),
                }
                if let Some(before_publish) = before_publish {
                    before_publish(&candidate, published_identity).map_err(|error| {
                        TreeCopyError::File(CopyError::PublicationCheckpoint(error))
                    })?;
                }
                validate_staging(&tree, &staging_path, &created, cancel)?;
                check_tree_copy_target(plan, target, displayed_target, cancel)
                    .map_err(from_target)?;
                measurement
                    .validate_current(plan, cancel)
                    .map_err(from_payload)?;
                same_destination(target, displayed_target)?;
                check(cancel)?;
                match publish(&candidate) {
                    Ok(()) => {
                        published = Some(candidate);
                        break;
                    }
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(TreeCopyError::Io(error)),
                }
            }
            published.ok_or(TreeCopyError::SiblingNamesExhausted)?
        } else {
            if let Some(before_publish) = before_publish {
                before_publish(name, published_identity).map_err(|error| {
                    TreeCopyError::File(CopyError::PublicationCheckpoint(error))
                })?;
                validate_staging(&tree, &staging_path, &created, cancel)?;
                check_tree_copy_target(plan, target, displayed_target, cancel)
                    .map_err(from_target)?;
                measurement
                    .validate_current(plan, cancel)
                    .map_err(from_payload)?;
                same_destination(target, displayed_target)?;
                check(cancel)?;
            }
            publish(name).map_err(|error| {
                if error.kind() == io::ErrorKind::AlreadyExists {
                    TreeCopyError::DestinationExists
                } else {
                    TreeCopyError::Io(error)
                }
            })?;
            name.to_owned()
        };
        let _ = restore_read_only_root_metadata(plan, &tree);
        Ok((published_name, counts))
    })();
    match operation {
        Ok((name, (files, directories, bytes))) => {
            let staging_remains = stage.remove_empty_wrapper().err().map(|_| staging_name);
            Ok((
                name,
                TreeCopyReceipt {
                    identity: published_identity,
                    files,
                    directories,
                    bytes,
                    staging_remains,
                },
            ))
        }
        Err(cause) => {
            if stage.check_wrapper().is_ok()
                && remove_created(&tree, &created)
                && stage.remove_empty_tree(&tree).is_ok()
                && stage.remove_empty_wrapper().is_ok()
            {
                return Err(cause);
            }
            Err(TreeCopyError::CleanupIncomplete {
                cause: Box::new(cause),
                staging_name,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        copy::publication_probe::{Point, with_probe},
        plan_tree_copy,
    };
    use std::{
        fs as files,
        os::unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, PermissionsExt},
        },
        time::{SystemTime, UNIX_EPOCH},
    };

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let base =
                std::env::temp_dir().join(format!("jwm-tree-copy-{}-{stamp}", std::process::id()));
            files::DirBuilder::new().mode(0o700).create(&base).unwrap();
            for name in ["source", "target"] {
                files::DirBuilder::new()
                    .mode(0o755)
                    .create(base.join(name))
                    .unwrap();
            }
            Self(base)
        }

        fn source(&self) -> PathBuf {
            self.0.join("source")
        }

        fn target(&self) -> PathBuf {
            self.0.join("target")
        }

        fn observe(&self) -> (TreeCopyPlan, DirectoryHandle) {
            let source = self.source();
            let target = self.target();
            let source_id = DirectoryHandle::open_without_symlinks(&source)
                .unwrap()
                .identity();
            (
                plan_tree_copy(&source, source_id, &Cancellation::default()).unwrap(),
                DirectoryHandle::open_without_symlinks(&target).unwrap(),
            )
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = files::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn tree_checkpoint_refusal_never_publishes_or_advances_the_candidate() {
        use std::cell::Cell;
        for keep_both in [false, true] {
            let fixture = Fixture::new();
            files::write(fixture.source().join("leaf"), b"source payload").unwrap();
            let (plan, target) = fixture.observe();
            let calls = Cell::new(0);
            let checkpoint = |name: &OsStr, identity: FileIdentity| {
                calls.set(calls.get() + 1);
                assert!(!fixture.target().join(name).exists());
                assert_ne!(identity.inode, 0);
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "checkpoint refused",
                ))
            };
            let result = if keep_both {
                copy_tree_keep_both_checkpointed_with_progress(
                    &plan,
                    &target,
                    &fixture.target(),
                    OsStr::new("output"),
                    &Cancellation::default(),
                    &|_| {},
                    &checkpoint,
                )
                .map(|(_, receipt)| receipt)
            } else {
                copy_tree_no_replace_checkpointed_with_progress(
                    &plan,
                    &target,
                    &fixture.target(),
                    OsStr::new("output"),
                    &Cancellation::default(),
                    &|_| {},
                    &checkpoint,
                )
            };
            assert!(
                matches!(result,Err(TreeCopyError::File(CopyError::PublicationCheckpoint(error))) if error.kind()==io::ErrorKind::AlreadyExists)
            );
            assert_eq!(calls.get(), 1);
            assert_eq!(files::read_dir(fixture.target()).unwrap().count(), 0);
            assert_eq!(
                files::read(fixture.source().join("leaf")).unwrap(),
                b"source payload"
            );
        }
    }

    #[test]
    fn tree_checkpoints_record_each_actual_name_before_conflicting_publication() {
        use std::cell::RefCell;
        let fixture = Fixture::new();
        files::write(fixture.source().join("leaf"), b"source payload").unwrap();
        let (plan, target) = fixture.observe();
        let candidates = RefCell::new(Vec::new());
        let (name, receipt) = copy_tree_keep_both_checkpointed_with_progress(
            &plan,
            &target,
            &fixture.target(),
            OsStr::new("output"),
            &Cancellation::default(),
            &|_| {},
            &|name, identity| {
                let mut candidates = candidates.borrow_mut();
                if candidates.is_empty() {
                    files::write(fixture.target().join(name), b"conflict sentinel").unwrap();
                }
                candidates.push((name.to_owned(), identity));
                Ok(())
            },
        )
        .unwrap();
        let candidates = candidates.into_inner();
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].1, candidates[1].1);
        assert_eq!(candidates[1], (name.clone(), receipt.identity));
        assert_eq!(
            files::read(fixture.target().join(&candidates[0].0)).unwrap(),
            b"conflict sentinel"
        );
        assert_eq!(
            files::read(fixture.target().join(name).join("leaf")).unwrap(),
            b"source payload"
        );
    }

    #[test]
    fn tree_copy_revalidates_source_and_destination_after_checkpoint() {
        for replace_source in [true, false] {
            let fixture = Fixture::new();
            files::write(fixture.source().join("leaf"), b"source payload").unwrap();
            let (plan, target) = fixture.observe();
            let result = copy_tree_no_replace_checkpointed_with_progress(
                &plan,
                &target,
                &fixture.target(),
                OsStr::new("output"),
                &Cancellation::default(),
                &|_| {},
                &|_, _| {
                    let original = if replace_source {
                        fixture.source()
                    } else {
                        fixture.target()
                    };
                    files::rename(&original, fixture.0.join("held")).unwrap();
                    files::DirBuilder::new()
                        .mode(0o700)
                        .create(&original)
                        .unwrap();
                    Ok(())
                },
            );
            assert!(result.is_err());
            assert!(!fixture.target().join("output").exists());
            if replace_source {
                assert_eq!(
                    files::read(fixture.0.join("held/leaf")).unwrap(),
                    b"source payload"
                );
            } else {
                assert_eq!(files::read_dir(fixture.0.join("held")).unwrap().count(), 0);
                assert_eq!(
                    files::read(fixture.source().join("leaf")).unwrap(),
                    b"source payload"
                );
            }
        }
    }

    #[test]
    fn keep_both_folder_stages_once_and_preserves_native_collisions() {
        use std::cell::Cell;
        let f = Fixture::new();
        files::create_dir(f.source().join("nested")).unwrap();
        files::write(f.source().join("nested/leaf"), b"payload").unwrap();
        let (plan, _) = f.observe();
        let target = DirectoryHandle::open_without_symlinks(&f.0).unwrap();
        let original = OsStr::from_bytes(b"folder-\x80.v1");
        for attempt in 1..=1 {
            let name = crate::copy_names::sibling_directory_name(original, attempt);
            files::write(f.0.join(name), b"sentinel").unwrap();
        }
        let preparing = Cell::new(0);
        let finalizing = Cell::new(0);
        let (name, receipt) = copy_tree_keep_both_with_progress(
            &plan,
            &target,
            &f.0,
            original,
            &Cancellation::default(),
            &|event| {
                if event == CopyProgress::Preparing {
                    preparing.set(preparing.get() + 1);
                }
                if event == CopyProgress::Finalizing {
                    finalizing.set(finalizing.get() + 1);
                    // A competing destination arrives after the payload was
                    // staged. It must be retained without staging again.
                    files::write(
                        f.0.join(crate::copy_names::sibling_directory_name(original, 2)),
                        b"sentinel",
                    )
                    .unwrap();
                }
            },
        )
        .unwrap();
        assert_eq!(name.as_bytes(), b"folder-\x80.v1 (copy 3)");
        assert_eq!(
            receipt,
            TreeCopyReceipt {
                identity: DirectoryHandle::open_without_symlinks(&f.0.join(&name))
                    .unwrap()
                    .identity(),
                files: 1,
                directories: 2,
                bytes: 7,
                staging_remains: None
            }
        );
        assert_eq!(preparing.get(), 1);
        assert_eq!(finalizing.get(), 1);
        assert_eq!(
            files::read(f.0.join(name).join("nested/leaf")).unwrap(),
            b"payload"
        );
        for attempt in 1..=2 {
            assert_eq!(
                files::read(f.0.join(crate::copy_names::sibling_directory_name(original, attempt)))
                    .unwrap(),
                b"sentinel"
            );
        }
        assert_eq!(files::read_dir(&f.0).unwrap().count(), 5);
    }

    #[test]
    fn keep_both_folder_exhaustion_and_cancel_leave_no_partial_publication() {
        use std::cell::Cell;
        let f = Fixture::new();
        files::write(f.source().join("leaf"), b"source").unwrap();
        let (plan, target) = f.observe();
        for attempt in 1..=crate::copy_names::COPY_NAMES {
            files::write(
                f.target().join(crate::copy_names::sibling_directory_name(
                    OsStr::new("source"),
                    attempt,
                )),
                b"keep",
            )
            .unwrap();
        }
        let staged = Cell::new(false);
        let result = copy_tree_keep_both_with_progress(
            &plan,
            &target,
            &f.target(),
            OsStr::new("source"),
            &Cancellation::default(),
            &|event| {
                if matches!(
                    event,
                    CopyProgress::Staging { .. } | CopyProgress::Finalizing
                ) {
                    staged.set(true);
                }
            },
        );
        assert!(matches!(result, Err(TreeCopyError::SiblingNamesExhausted)));
        assert!(
            !staged.get(),
            "known exhaustion must not materialize a tree"
        );
        assert_eq!(files::read_dir(f.target()).unwrap().count(), 32);
        let cancel = Cancellation::default();
        let result = copy_tree_keep_both_with_progress(
            &plan,
            &target,
            &f.target(),
            OsStr::new("other"),
            &cancel,
            &|event| {
                if event == CopyProgress::Finalizing {
                    cancel.cancel();
                }
            },
        );
        assert!(matches!(result, Err(TreeCopyError::Cancelled)));
        assert_eq!(files::read_dir(f.target()).unwrap().count(), 32);
        assert_eq!(files::read(f.source().join("leaf")).unwrap(), b"source");
    }

    #[test]
    fn keep_both_folder_rejects_changed_source_and_descendant_target() {
        let f = Fixture::new();
        files::write(f.source().join("leaf"), b"source").unwrap();
        let (plan, target) = f.observe();
        let result = copy_tree_keep_both_with_progress(
            &plan,
            &target,
            &f.target(),
            OsStr::new("source"),
            &Cancellation::default(),
            &|event| {
                if event == CopyProgress::Finalizing {
                    files::rename(f.source().join("leaf"), f.source().join("held")).unwrap();
                    files::write(f.source().join("leaf"), b"foreign").unwrap();
                }
            },
        );
        assert!(result.is_err());
        assert_eq!(files::read_dir(f.target()).unwrap().count(), 0);
        let source = DirectoryHandle::open_without_symlinks(&f.source()).unwrap();
        let fresh =
            plan_tree_copy(&f.source(), source.identity(), &Cancellation::default()).unwrap();
        let result = copy_tree_keep_both_with_progress(
            &fresh,
            &source,
            &f.source(),
            OsStr::new("source"),
            &Cancellation::default(),
            &|_| {},
        );
        assert!(matches!(
            result,
            Err(TreeCopyError::Target(
                TreeCopyTargetError::TargetInsideSource
            ))
        ));
    }

    #[test]
    fn tree_progress_counts_logical_sparse_bytes_and_finalizes_before_publication() {
        use std::cell::RefCell;
        let fixture = Fixture::new();
        let source = fixture.source();
        let target = fixture.target();
        files::write(source.join("first"), vec![b'a'; 128 * 1024]).unwrap();
        files::File::create(source.join("sparse"))
            .unwrap()
            .set_len(512 * 1024)
            .unwrap();
        files::write(source.join("empty"), []).unwrap();
        std::os::unix::fs::symlink("first", source.join("link")).unwrap();
        let (plan, held) = fixture.observe();
        let events = RefCell::new(Vec::new());
        let output = target.join("copied");
        let receipt = copy_tree_no_replace_with_progress(
            &plan,
            &held,
            &target,
            OsStr::new("copied"),
            &Cancellation::default(),
            &|event| {
                assert!(
                    !output.exists(),
                    "staging progress cannot claim publication"
                );
                events.borrow_mut().push(event);
            },
        )
        .unwrap();
        assert_eq!(receipt.bytes, 640 * 1024);
        let events = events.into_inner();
        assert_eq!(events.first(), Some(&CopyProgress::Preparing));
        assert_eq!(events.last(), Some(&CopyProgress::Finalizing));
        let mut previous = 0;
        for event in events {
            if let CopyProgress::Staging { completed, total } = event {
                assert_eq!(total, receipt.bytes);
                assert!(completed >= previous && completed <= total);
                previous = completed;
            }
        }
        assert_eq!(previous, receipt.bytes);
        assert_eq!(
            files::metadata(output.join("sparse")).unwrap().len(),
            512 * 1024
        );
    }

    #[test]
    fn cancellation_from_tree_finalizing_callback_keeps_source_and_cleans_staging() {
        let fixture = Fixture::new();
        let target = fixture.target();
        files::write(fixture.source().join("leaf"), b"preserve source").unwrap();
        let (plan, held) = fixture.observe();
        let cancel = Cancellation::default();
        let result = copy_tree_no_replace_with_progress(
            &plan,
            &held,
            &target,
            OsStr::new("copied"),
            &cancel,
            &|event| {
                if event == CopyProgress::Finalizing {
                    cancel.cancel();
                }
            },
        );
        assert!(matches!(result, Err(TreeCopyError::Cancelled)));
        assert_eq!(
            files::read(fixture.source().join("leaf")).unwrap(),
            b"preserve source"
        );
        assert_eq!(files::read_dir(&target).unwrap().count(), 0);
        files::set_permissions(&target, files::Permissions::from_mode(0o1777)).unwrap();
        let occupied = target.join("occupied");
        files::write(&occupied, b"existing file").unwrap();
        assert!(matches!(
            copy_tree_no_replace(
                &plan,
                &held,
                &target,
                OsStr::new("occupied"),
                &Cancellation::default()
            ),
            Err(TreeCopyError::DestinationExists)
        ));
        let copied = copy_tree_no_replace(
            &plan,
            &held,
            &target,
            OsStr::new("published"),
            &Cancellation::default(),
        )
        .unwrap();
        assert!(copied.staging_remains.is_none());
        assert!(target.join("published").is_dir());
        assert_eq!(files::read(&occupied).unwrap(), b"existing file");
        assert_eq!(files::read_dir(&target).unwrap().count(), 2);
    }

    #[test]
    fn tree_copy_publishes_complete_native_tree_and_never_changes_source() {
        let f = Fixture::new();
        let source = f.source();
        let target = f.target();
        let raw = OsStr::from_bytes(b".raw%\x80.txt");
        files::create_dir_all(source.join("nested/empty")).unwrap();
        files::write(source.join("nested").join(raw), b"bytes").unwrap();
        files::write(source.join("zero"), b"").unwrap();
        let (plan, held) = f.observe();
        let receipt = copy_tree_no_replace(
            &plan,
            &held,
            &target,
            OsStr::new("published"),
            &Cancellation::default(),
        )
        .unwrap();
        assert_eq!(
            receipt,
            TreeCopyReceipt {
                identity: DirectoryHandle::open_without_symlinks(&target.join("published"))
                    .unwrap()
                    .identity(),
                files: 2,
                directories: 3,
                bytes: 5,
                staging_remains: None,
            }
        );
        assert!(target.join("published/nested/empty").is_dir());
        assert_eq!(
            files::read(target.join("published/nested").join(raw)).unwrap(),
            b"bytes"
        );
        assert_eq!(files::read(target.join("published/zero")).unwrap(), b"");
        assert_eq!(
            files::read(source.join("nested").join(raw)).unwrap(),
            b"bytes"
        );
        assert_eq!(files::read_dir(target).unwrap().count(), 1);
    }

    #[test]
    fn tree_copy_keeps_late_target_conflict_and_cleans_its_own_stage() {
        let f = Fixture::new();
        let target = f.target();
        files::write(f.source().join("leaf"), b"source").unwrap();
        let (plan, held) = f.observe();
        let late = target.join("published");
        let trigger = late.clone();
        let result = with_probe(
            move |point, name| {
                if point == Point::After && name == OsStr::new("leaf") {
                    files::create_dir(&trigger).unwrap();
                    files::write(trigger.join("keep"), b"original").unwrap();
                }
            },
            || {
                copy_tree_no_replace(
                    &plan,
                    &held,
                    &target,
                    OsStr::new("published"),
                    &Cancellation::default(),
                )
            },
        );
        assert!(matches!(result, Err(TreeCopyError::DestinationExists)));
        assert_eq!(files::read(late.join("keep")).unwrap(), b"original");
        assert_eq!(files::read(f.source().join("leaf")).unwrap(), b"source");
        assert_eq!(files::read_dir(target).unwrap().count(), 1);
    }

    #[test]
    fn tree_copy_cancellation_before_final_publication_has_no_visible_result() {
        let f = Fixture::new();
        let target = f.target();
        files::write(f.source().join("leaf"), b"original").unwrap();
        let (plan, held) = f.observe();
        let cancel = Cancellation::default();
        let stop = cancel.clone();
        let result = with_probe(
            move |point, name| {
                if point == Point::After && name == OsStr::new("leaf") {
                    stop.cancel();
                }
            },
            || copy_tree_no_replace(&plan, &held, &target, OsStr::new("published"), &cancel),
        );
        assert!(matches!(result, Err(TreeCopyError::Cancelled)));
        assert_eq!(files::read_dir(&target).unwrap().count(), 0);
        assert_eq!(files::read(f.source().join("leaf")).unwrap(), b"original");
    }

    #[test]
    fn tree_copy_refuses_source_changes_observed_after_staging() {
        let f = Fixture::new();
        let target = f.target();
        let source_file = f.source().join("leaf");
        files::write(&source_file, b"original").unwrap();
        let (plan, held) = f.observe();
        let changed = source_file.clone();
        let result = with_probe(
            move |point, name| {
                if point == Point::After && name == OsStr::new("leaf") {
                    files::write(&changed, b"edited").unwrap();
                }
            },
            || {
                copy_tree_no_replace(
                    &plan,
                    &held,
                    &target,
                    OsStr::new("published"),
                    &Cancellation::default(),
                )
            },
        );
        assert!(matches!(result, Err(TreeCopyError::SourceChanged)));
        assert_eq!(files::read_dir(&target).unwrap().count(), 0);
        assert_eq!(files::read(source_file).unwrap(), b"edited");
    }

    #[test]
    fn tree_copy_cleanup_leaves_untracked_stage_child_untouched() {
        let fixture = Fixture::new();
        let target = fixture.target();
        files::write(fixture.source().join("leaf"), b"source").unwrap();
        let (plan, held) = fixture.observe();
        let probe_target = target.clone();
        let result = with_probe(
            move |point, name| {
                if point == Point::After && name == OsStr::new("leaf") {
                    let mut candidates = files::read_dir(&probe_target).unwrap();
                    let wrapper = candidates.next().unwrap().unwrap().path();
                    assert!(candidates.next().is_none());
                    files::write(wrapper.join("tree/foreign"), b"preserve").unwrap();
                }
            },
            || {
                copy_tree_no_replace(
                    &plan,
                    &held,
                    &target,
                    OsStr::new("published"),
                    &Cancellation::default(),
                )
            },
        );
        let Err(TreeCopyError::CleanupIncomplete {
            cause,
            staging_name,
        }) = result
        else {
            panic!("untracked stage content must be retained");
        };
        assert!(matches!(*cause, TreeCopyError::StagingChanged));
        assert!(!target.join("published").exists());
        let residue = target.join(staging_name).join(STAGED_ROOT);
        assert!(!residue.join("leaf").exists());
        assert_eq!(files::read(residue.join("foreign")).unwrap(), b"preserve");
        assert_eq!(
            files::read(fixture.source().join("leaf")).unwrap(),
            b"source"
        );
    }

    #[test]
    fn tree_copy_stages_group_writable_targets_directly() {
        let fixture = Fixture::new();
        let source = fixture.source();
        let target = fixture.target();
        files::set_permissions(&target, files::Permissions::from_mode(0o775)).unwrap();
        files::write(source.join("leaf"), b"source").unwrap();
        let (plan, held) = fixture.observe();
        let name = OsStr::new("published");

        let result = copy_tree_no_replace_checkpointed_with_progress(
            &plan,
            &held,
            &target,
            name,
            &Cancellation::default(),
            &|_| {},
            &|_, _| {
                let staged = files::read_dir(&target)
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .find(|entry| {
                        entry
                            .file_name()
                            .unwrap()
                            .as_bytes()
                            .starts_with(b".jwm-files-copy-")
                    })
                    .unwrap();
                assert_eq!(files::read(staged.join("tree/leaf")).unwrap(), b"source");
                files::create_dir(target.join(name))?;
                files::write(target.join(name).join("leaf"), b"competing entry")
            },
        );
        assert!(matches!(result, Err(TreeCopyError::DestinationExists)));
        assert_eq!(
            files::read(target.join(name).join("leaf")).unwrap(),
            b"competing entry"
        );
        let (sibling, receipt) = copy_tree_keep_both_with_progress(
            &plan,
            &held,
            &target,
            name,
            &Cancellation::default(),
            &|_| {},
        )
        .unwrap();
        assert_ne!(sibling, name);
        assert!(receipt.staging_remains.is_none());
        assert_eq!(
            files::read(target.join(sibling).join("leaf")).unwrap(),
            b"source"
        );
        assert_eq!(files::read(source.join("leaf")).unwrap(), b"source");
        assert_eq!(files::read_dir(&fixture.0).unwrap().count(), 2);
        assert_eq!(
            files::metadata(target).unwrap().permissions().mode() & 0o777,
            0o775
        );
    }

    #[test]
    fn tree_copy_allows_world_writable_and_sticky_targets_with_group_writable_files() {
        for mode in [0o777, 0o1777] {
            let fixture = Fixture::new();
            let source = fixture.source();
            let target = fixture.target();
            files::write(source.join("leaf"), b"shared payload").unwrap();
            files::set_permissions(source.join("leaf"), files::Permissions::from_mode(0o664))
                .unwrap();
            files::set_permissions(&target, files::Permissions::from_mode(mode)).unwrap();
            let (plan, held) = fixture.observe();
            let receipt = copy_tree_no_replace(
                &plan,
                &held,
                &target,
                OsStr::new("published"),
                &Cancellation::default(),
            )
            .unwrap();
            assert!(receipt.staging_remains.is_none());
            assert_eq!(
                files::read(target.join("published/leaf")).unwrap(),
                b"shared payload"
            );
        }
    }

    #[test]
    fn tree_copy_allows_read_only_source_into_world_writable_target() {
        let fixture = Fixture::new();
        let source = fixture.source();
        let target = fixture.target();
        files::write(source.join("ro.txt"), b"read-only bytes").unwrap();
        files::set_permissions(source.join("ro.txt"), files::Permissions::from_mode(0o444))
            .unwrap();
        files::set_permissions(&source, files::Permissions::from_mode(0o555)).unwrap();
        files::set_permissions(&target, files::Permissions::from_mode(0o777)).unwrap();
        let (plan, held) = fixture.observe();
        let receipt = copy_tree_no_replace(
            &plan,
            &held,
            &target,
            OsStr::new("ro-copy"),
            &Cancellation::default(),
        );
        // Restore write bit so Fixture::drop can clean up even if an assertion fails.
        let _ = files::set_permissions(&source, files::Permissions::from_mode(0o700));
        let _ =
            files::set_permissions(target.join("ro-copy"), files::Permissions::from_mode(0o700));
        let receipt = receipt.unwrap();
        assert!(receipt.staging_remains.is_none());
        assert_eq!(
            files::read(target.join("ro-copy/ro.txt")).unwrap(),
            b"read-only bytes"
        );
    }

    #[test]
    fn tree_copy_accepts_sparse_payload_larger_than_one_gibibyte() {
        let f = Fixture::new();
        let target = f.target();
        files::File::create(f.source().join("large"))
            .unwrap()
            .set_len((1u64 << 30) + 1)
            .unwrap();
        let (plan, held) = f.observe();
        let result = copy_tree_no_replace(
            &plan,
            &held,
            &target,
            OsStr::new("published"),
            &Cancellation::default(),
        );
        let receipt = result.unwrap();
        assert_eq!(receipt.bytes, (1u64 << 30) + 1);
        assert_eq!(
            files::metadata(target.join("published/large"))
                .unwrap()
                .len(),
            receipt.bytes
        );
    }
}
