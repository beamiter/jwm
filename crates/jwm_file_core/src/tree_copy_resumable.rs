//! Opt-in durable member checkpoints for a literal directory copy.
mod member_regular;
use crate::{
    Cancellation, CopyDestination, CopyError, CopyProgress, CopySource, DirectoryHandle,
    FileIdentity, FileKind, NamespaceObservation, TreeCopyError, TreeCopyPlan, TreeCopyReceipt,
    scoped_flock::ScopedFlock,
    tree_copy_links::{MemberLinks, TreeLinkGroups, link_staged_member},
    tree_copy_payload::pinned_child_dir,
    tree_copy_resume_manifest::{
        extend_staged_prefix, source_manifest, staged_prefix, staged_prefix_allow_next,
    },
    tree_copy_stage::{STAGED_ROOT, Stage},
};
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags},
};
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TreeCopyStageCheckpoint {
    pub source_parent: FileIdentity,
    pub wrapper_name: OsString,
    pub wrapper_identity: FileIdentity,
    pub tree_identity: FileIdentity,
    pub work_identity: FileIdentity,
    pub manifest: [u8; 32],
    pub entries: u32,
    pub hard_links: bool,
    pub completed: u32,
    pub prefix_digest: [u8; 32],
    pub candidate: Option<FileIdentity>,
    pub member_regular: Option<Box<TreeCopyRegularStage>>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TreeCopyRegularStage {
    pub source_parent: FileIdentity,
    pub stage: crate::RegularCopyCheckpoint,
    pub gate: bool,
    pub synced: Option<NamespaceObservation>,
}
#[derive(Clone, Copy)]
pub struct TreeCopyCallbacks<'a> {
    pub progress: &'a dyn Fn(CopyProgress),
    pub checkpoint: &'a dyn Fn(&TreeCopyStageCheckpoint) -> io::Result<()>,
    pub before_publish: &'a dyn Fn(FileIdentity) -> io::Result<()>,
    pub after_sync: Option<&'a dyn Fn(FileIdentity) -> io::Result<()>>,
}
#[derive(Debug)]
pub enum TreeCopyPublication {
    Synced,
    PublishedUnconfirmed(io::Error),
    PublicationUnconfirmed(io::Error),
}
#[derive(Debug)]
pub struct DurableTreeCopyReceipt {
    pub receipt: TreeCopyReceipt,
    pub publication: TreeCopyPublication,
}

pub fn copy_tree_resumable(
    plan: &TreeCopyPlan,
    target: &DirectoryHandle,
    displayed_target: &Path,
    name: &OsStr,
    cancel: &Cancellation,
    callbacks: TreeCopyCallbacks<'_>,
) -> Result<DurableTreeCopyReceipt, TreeCopyError> {
    execute(
        Request {
            plan,
            target,
            displayed_target,
            name,
            cancel,
            callbacks,
        },
        None,
    )
}
pub fn resume_tree_copy(
    plan: &TreeCopyPlan,
    target: &DirectoryHandle,
    displayed_target: &Path,
    name: &OsStr,
    saved: &TreeCopyStageCheckpoint,
    cancel: &Cancellation,
    callbacks: TreeCopyCallbacks<'_>,
) -> Result<DurableTreeCopyReceipt, TreeCopyError> {
    execute(
        Request {
            plan,
            target,
            displayed_target,
            name,
            cancel,
            callbacks,
        },
        Some(saved),
    )
}
/// Explicitly revalidate a complete, previously gated tree. An existing
/// target produces a new current sync receipt, never a claim about past sync.
pub fn continue_tree_copy_publication(
    plan: &TreeCopyPlan,
    target: &DirectoryHandle,
    displayed_target: &Path,
    name: &OsStr,
    saved: &TreeCopyStageCheckpoint,
    cancel: &Cancellation,
    callbacks: TreeCopyCallbacks<'_>,
) -> Result<DurableTreeCopyReceipt, TreeCopyError> {
    if saved.completed != saved.entries
        || saved.candidate.is_some()
        || saved.member_regular.is_some()
        || usize::try_from(saved.entries).ok() != Some(plan.entries.len())
        || !crate::mkdir::single_name(name)
    {
        return Err(TreeCopyError::StagingChanged);
    }
    let r = Request {
        plan,
        target,
        displayed_target,
        name,
        cancel,
        callbacks,
    };
    r.routes(saved.source_parent)?;
    match child(target, name).map_err(io_error)? {
        None => {
            return resume_tree_copy(
                plan,
                target,
                displayed_target,
                name,
                saved,
                cancel,
                callbacks,
            );
        }
        Some(observed)
            if observed.metadata.file == saved.tree_identity
                && FileType::from_raw_mode(observed.mode) == FileType::Directory => {}
        Some(_) => return Err(TreeCopyError::DestinationExists),
    }
    (callbacks.progress)(CopyProgress::Verifying);
    let workspace = PublishedWorkspace::open(target, saved)?;
    let tree = directory(target, name).map_err(io_error)?;
    let before = validate_published(&r, &tree, workspace.as_ref(), saved)?;
    let bytes = plan
        .entries
        .iter()
        .filter(|entry| entry.kind == FileKind::Regular)
        .try_fold(0u64, |total, entry| {
            total
                .checked_add(
                    crate::tree_copy_resume_manifest::observe_member(&tree, &entry.relative)
                        .map_err(io_error)?
                        .metadata
                        .size,
                )
                .ok_or(TreeCopyError::ByteBudget)
        })?;
    (callbacks.progress)(CopyProgress::Finalizing);
    (callbacks.before_publish)(tree.identity())
        .map_err(|error| TreeCopyError::File(CopyError::PublicationCheckpoint(error)))?;
    let confirmed = (|| -> Result<(), TreeCopyError> {
        if validate_published(&r, &tree, workspace.as_ref(), saved)? != before {
            return Err(TreeCopyError::StagingChanged);
        }
        sync_published_members(&r, &tree)?;
        tree.sync_entries().map_err(io_error)?;
        if let Some(workspace) = &workspace {
            if let Some(work) = &workspace.work {
                work.sync_entries().map_err(io_error)?;
            }
            workspace.stage.wrapper().sync_entries().map_err(io_error)?;
        }
        target.sync_entries().map_err(io_error)?;
        if validate_published(&r, &tree, workspace.as_ref(), saved)? != before {
            return Err(TreeCopyError::StagingChanged);
        }
        if let Some(after_sync) = callbacks.after_sync {
            after_sync(tree.identity()).map_err(io_error)?;
        }
        Ok(())
    })();
    let publication = match confirmed {
        Ok(()) => TreeCopyPublication::Synced,
        Err(error) => {
            TreeCopyPublication::PublishedUnconfirmed(io::Error::other(format!("{error:?}")))
        }
    };
    let residue = workspace.and_then(|workspace| {
        if matches!(publication, TreeCopyPublication::Synced)
            // Keep wrappers whose recorded work directory is gone. The new
            // proof confirms the published tree and grants no cleanup authority.
            && workspace.work.is_some()
            && workspace.remove_empty(saved).is_ok()
        {
            let _ = target.sync_entries();
            None
        } else {
            Some(workspace.stage.name().to_owned())
        }
    });
    Ok(DurableTreeCopyReceipt {
        receipt: TreeCopyReceipt {
            identity: tree.identity(),
            files: plan
                .entries
                .iter()
                .filter(|entry| entry.kind != FileKind::Directory)
                .count(),
            directories: 1 + plan
                .entries
                .iter()
                .filter(|entry| entry.kind == FileKind::Directory)
                .count(),
            bytes,
            staging_remains: residue,
        },
        publication,
    })
}

struct PublishedWorkspace<'a> {
    stage: Stage<'a>,
    work: Option<DirectoryHandle>,
    _lock: ScopedFlock<OwnedFd>,
}

impl<'a> PublishedWorkspace<'a> {
    fn open(
        target: &'a DirectoryHandle,
        saved: &TreeCopyStageCheckpoint,
    ) -> Result<Option<Self>, TreeCopyError> {
        let stage = match Stage::reopen(target, &saved.wrapper_name, saved.wrapper_identity) {
            Ok(stage) => stage,
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && child(target, &saved.wrapper_name)
                        .map_err(io_error)?
                        .is_none() =>
            {
                return Ok(None);
            }
            Err(error) => return Err(io_error(error)),
        };
        let lock = ScopedFlock::lock(
            fs::openat(
                &stage.wrapper().fd,
                ".",
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(io_error)?,
            fs::FlockOperation::NonBlockingLockExclusive,
        )
        .map_err(io_error)?;
        let work = match names(stage.wrapper()).map_err(io_error)?.as_slice() {
            [] => None,
            [name] if name == OsStr::new("work") => {
                Some(directory(stage.wrapper(), name).map_err(io_error)?)
            }
            _ => return Err(TreeCopyError::StagingChanged),
        };
        Ok(Some(Self {
            stage,
            work,
            _lock: lock,
        }))
    }

    fn check(&self, saved: &TreeCopyStageCheckpoint) -> Result<(), TreeCopyError> {
        self.stage.check_wrapper().map_err(io_error)?;
        if self.stage.wrapper().identity() != saved.wrapper_identity {
            return Err(TreeCopyError::StagingChanged);
        }
        let names_in_wrapper = names(self.stage.wrapper()).map_err(io_error)?;
        let Some(work) = &self.work else {
            return if names_in_wrapper.is_empty() {
                Ok(())
            } else {
                Err(TreeCopyError::StagingChanged)
            };
        };
        if work.identity() != saved.work_identity
            || names_in_wrapper != [OsString::from("work")]
            || !names(work).map_err(io_error)?.is_empty()
            || directory(self.stage.wrapper(), OsStr::new("work"))
                .map_err(io_error)?
                .identity()
                != work.identity()
        {
            return Err(TreeCopyError::StagingChanged);
        }
        let metadata = fs::fstat(&work.fd).map_err(io_error)?;
        if metadata.st_uid != rustix::process::geteuid().as_raw()
            || !matches!(metadata.st_mode & 0o7777, 0o700 | 0o2700)
        {
            return Err(TreeCopyError::StagingChanged);
        }
        Ok(())
    }

    fn remove_empty(&self, saved: &TreeCopyStageCheckpoint) -> Result<(), TreeCopyError> {
        self.check(saved)?;
        fs::unlinkat(&self.stage.wrapper().fd, "work", AtFlags::REMOVEDIR).map_err(io_error)?;
        self.stage.remove_empty_wrapper().map_err(io_error)
    }
}

fn validate_published(
    r: &Request<'_>,
    tree: &DirectoryHandle,
    workspace: Option<&PublishedWorkspace<'_>>,
    saved: &TreeCopyStageCheckpoint,
) -> Result<NamespaceObservation, TreeCopyError> {
    let check_routes = || -> Result<(), TreeCopyError> {
        r.routes(saved.source_parent)?;
        crate::tree_copy_stage::check_destination_protection(r.target).map_err(io_error)?;
        if let Some(workspace) = workspace {
            workspace.check(saved)?;
        } else if child(r.target, &saved.wrapper_name)
            .map_err(io_error)?
            .is_some()
        {
            return Err(TreeCopyError::StagingChanged);
        }
        if tree.identity() != saved.tree_identity
            || directory(r.target, r.name).map_err(io_error)?.identity() != tree.identity()
        {
            return Err(TreeCopyError::StagingChanged);
        }
        Ok(())
    };
    check_routes()?;
    if source_manifest(r.plan, r.cancel).map_err(io_error)? != saved.manifest
        || staged_prefix(
            r.plan,
            tree,
            saved.completed as usize,
            saved.hard_links,
            r.cancel,
        )
        .map_err(io_error)?
            != saved.prefix_digest
    {
        return Err(TreeCopyError::StagingChanged);
    }
    let source = DirectoryHandle::open_without_symlinks(&r.plan.root).map_err(io_error)?;
    for relative in r
        .plan
        .entries
        .iter()
        .filter(|entry| entry.kind == FileKind::Directory)
        .map(|entry| entry.relative.as_path())
        .chain(std::iter::once(Path::new("")))
    {
        let origin =
            pinned_child_dir(&source, relative).map_err(|_| TreeCopyError::SourceChanged)?;
        let copied = pinned_child_dir(tree, relative).map_err(|_| TreeCopyError::StagingChanged)?;
        let origin = fs::fstat(&origin.fd).map_err(io_error)?;
        let copied = fs::fstat(&copied.fd).map_err(io_error)?;
        if copied.st_uid != rustix::process::geteuid().as_raw()
            || copied.st_mode & 0o7777 != origin.st_mode & 0o777
            || copied.st_mtime != origin.st_mtime
            || copied.st_mtime_nsec != origin.st_mtime_nsec
        {
            return Err(TreeCopyError::StagingChanged);
        }
    }
    let held = NamespaceObservation::from_stat(&fs::fstat(&tree.fd).map_err(io_error)?)
        .ok_or(TreeCopyError::StagingChanged)?;
    if child(r.target, r.name).map_err(io_error)? != Some(held) {
        return Err(TreeCopyError::StagingChanged);
    }
    if source_manifest(r.plan, r.cancel).map_err(io_error)? != saved.manifest {
        return Err(TreeCopyError::StagingChanged);
    }
    check_routes()?;
    Ok(held)
}

fn sync_published_members(r: &Request<'_>, tree: &DirectoryHandle) -> Result<(), TreeCopyError> {
    for entry in r.plan.entries.iter().rev() {
        check(r.cancel)?;
        match entry.kind {
            FileKind::Regular => {
                let parent = pinned_child_dir(
                    tree,
                    entry.relative.parent().ok_or(TreeCopyError::InvalidName)?,
                )
                .map_err(|_| TreeCopyError::StagingChanged)?;
                let fd = fs::openat2(
                    &parent.fd,
                    entry
                        .relative
                        .file_name()
                        .ok_or(TreeCopyError::InvalidName)?,
                    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                    fs::ResolveFlags::BENEATH
                        | fs::ResolveFlags::NO_SYMLINKS
                        | fs::ResolveFlags::NO_XDEV,
                )
                .map_err(io_error)?;
                fs::fsync(fd).map_err(io_error)?;
            }
            FileKind::Directory => pinned_child_dir(tree, &entry.relative)
                .map_err(|_| TreeCopyError::StagingChanged)?
                .sync_entries()
                .map_err(io_error)?,
            FileKind::Symlink => {}
            _ => return Err(TreeCopyError::SourceChanged),
        }
    }
    Ok(())
}

struct Request<'a> {
    plan: &'a TreeCopyPlan,
    target: &'a DirectoryHandle,
    displayed_target: &'a Path,
    name: &'a OsStr,
    cancel: &'a Cancellation,
    callbacks: TreeCopyCallbacks<'a>,
}
fn error(message: &'static str) -> TreeCopyError {
    TreeCopyError::Io(io::Error::other(message))
}
fn io_error(error: impl Into<io::Error>) -> TreeCopyError {
    TreeCopyError::Io(error.into())
}
fn check(cancel: &Cancellation) -> Result<(), TreeCopyError> {
    cancel.check().map_err(|_| TreeCopyError::Cancelled)
}
fn child(parent: &DirectoryHandle, name: &OsStr) -> io::Result<Option<NamespaceObservation>> {
    match fs::statat(&parent.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => NamespaceObservation::from_stat(&stat)
            .map(Some)
            .ok_or_else(|| io::Error::other("copy metadata unavailable")),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(error) => Err(error.into()),
    }
}
fn directory(parent: &DirectoryHandle, name: &OsStr) -> io::Result<DirectoryHandle> {
    DirectoryHandle::from_directory_fd(fs::openat2(
        &parent.fd,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        fs::ResolveFlags::BENEATH | fs::ResolveFlags::NO_SYMLINKS | fs::ResolveFlags::NO_XDEV,
    )?)
}
fn names(parent: &DirectoryHandle) -> io::Result<Vec<OsString>> {
    use std::os::unix::ffi::OsStrExt;
    let fd = fs::openat(
        &parent.fd,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let mut names = Vec::new();
    for item in fs::Dir::read_from(&fd)? {
        let item = item?;
        if !matches!(item.file_name().to_bytes(), b"." | b"..") {
            names.push(OsStr::from_bytes(item.file_name().to_bytes()).to_owned());
        }
    }
    names.sort();
    Ok(names)
}
impl Request<'_> {
    fn routes(&self, source_parent: FileIdentity) -> Result<(), TreeCopyError> {
        check(self.cancel)?;
        let parent = DirectoryHandle::open_without_symlinks(
            self.plan.root.parent().ok_or(TreeCopyError::InvalidName)?,
        )
        .map_err(io_error)?;
        let source = DirectoryHandle::open_without_symlinks(&self.plan.root).map_err(io_error)?;
        let target =
            DirectoryHandle::open_without_symlinks(self.displayed_target).map_err(io_error)?;
        if parent.identity() != source_parent
            || source.identity() != self.plan.identity
            || target.identity() != self.target.identity()
        {
            return Err(error("tree copy parent route changed"));
        }
        Ok(())
    }
    fn checkpoint(&self, stage: &TreeCopyStageCheckpoint) -> Result<(), TreeCopyError> {
        self.routes(stage.source_parent)?;
        (self.callbacks.checkpoint)(stage)
            .map_err(|e| TreeCopyError::File(CopyError::ProgressCheckpoint(e)))
    }
}
fn execute(
    request: Request<'_>,
    saved: Option<&TreeCopyStageCheckpoint>,
) -> Result<DurableTreeCopyReceipt, TreeCopyError> {
    let r = &request;
    if !crate::mkdir::single_name(r.name) {
        return Err(TreeCopyError::InvalidName);
    }
    (r.callbacks.progress)(CopyProgress::Preparing);
    crate::check_tree_copy_target(r.plan, r.target, r.displayed_target, r.cancel)
        .map_err(TreeCopyError::Target)?;
    if child(r.target, r.name).map_err(io_error)?.is_some() {
        return Err(TreeCopyError::DestinationExists);
    }
    let manifest = source_manifest(r.plan, r.cancel).map_err(io_error)?;
    if saved.is_none() {
        check_final_readback_access(r.plan, r.cancel)?;
    }
    let source_parent = DirectoryHandle::open_without_symlinks(
        r.plan.root.parent().ok_or(TreeCopyError::InvalidName)?,
    )
    .map_err(io_error)?
    .identity();
    r.routes(source_parent)?;
    let stage = match saved {
        Some(saved) => Stage::reopen(r.target, &saved.wrapper_name, saved.wrapper_identity)
            .map_err(io_error)?,
        None => Stage::create(r.target)?,
    };
    let _lock = crate::scoped_flock::ScopedFlock::lock(
        fs::openat(
            &stage.wrapper().fd,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io_error)?,
        fs::FlockOperation::NonBlockingLockExclusive,
    )
    .map_err(io_error)?;
    let (tree, work) = if saved.is_some() {
        (
            directory(stage.wrapper(), OsStr::new(STAGED_ROOT)).map_err(io_error)?,
            directory(stage.wrapper(), OsStr::new("work")).map_err(io_error)?,
        )
    } else {
        let tree = stage.make_tree().map_err(io_error)?;
        fs::mkdirat(&stage.wrapper().fd, "work", Mode::RWXU).map_err(io_error)?;
        (
            tree,
            directory(stage.wrapper(), OsStr::new("work")).map_err(io_error)?,
        )
    };
    let entries = u32::try_from(r.plan.entries.len()).map_err(|_| TreeCopyError::ByteBudget)?;
    let groups = TreeLinkGroups::new(&r.plan.entries);
    let mut state = match saved {
        Some(saved) => saved.clone(),
        None => TreeCopyStageCheckpoint {
            source_parent,
            wrapper_name: stage.name().to_owned(),
            wrapper_identity: stage.wrapper().identity(),
            tree_identity: tree.identity(),
            work_identity: work.identity(),
            manifest,
            entries,
            hard_links: groups.has_groups(),
            completed: 0,
            prefix_digest: crate::tree_copy_resume_manifest::empty_prefix(groups.has_groups()),
            candidate: None,
            member_regular: None,
        },
    };
    if state.source_parent != source_parent
        || state.manifest != manifest
        || state.entries != entries
        || state.completed > entries
        || (state.hard_links && !groups.has_groups())
        || state.tree_identity != tree.identity()
        || state.work_identity != work.identity()
    {
        return Err(error("saved tree copy binding changed"));
    }
    verify_namespace(r, &stage, &tree, &work, &state)?;
    verify_prefix(r, &tree, &state)?;
    tree.sync_entries().map_err(io_error)?;
    work.sync_entries().map_err(io_error)?;
    stage.wrapper().sync_entries().map_err(io_error)?;
    r.target.sync_entries().map_err(io_error)?;
    if saved.is_none() {
        r.checkpoint(&state)?;
    }
    let source = DirectoryHandle::open_without_symlinks(&r.plan.root).map_err(io_error)?;
    let mut maps = DirectoryMaps::new(
        r.plan,
        &source,
        &tree,
        state.completed,
        state.hard_links.then_some(groups),
        r.cancel,
    )?;
    if saved.is_some() && state.hard_links {
        verify_prefix(r, &tree, &state)?;
    }
    (r.callbacks.progress)(CopyProgress::Staging {
        completed: maps.prefix_bytes[state.completed as usize],
        total: maps.total,
    });
    while state.completed < entries {
        member(r, &stage, &source, &tree, &work, &mut state, &mut maps)?;
    }
    publish(r, &stage, &tree, &work, &state)
}

fn check_final_readback_access(
    plan: &TreeCopyPlan,
    cancel: &Cancellation,
) -> Result<(), TreeCopyError> {
    if rustix::process::geteuid().as_raw() == 0 {
        return Ok(());
    }
    // Copies acquire the caller as owner. Source access through group/other
    // permissions can become inaccessible to the caller after metadata is
    // applied. The legacy worker still supports these one-pass copies.
    let inaccessible = || {
        TreeCopyError::Io(io::Error::new(
            io::ErrorKind::Unsupported,
            "copied modes would prevent verification of the staged tree",
        ))
    };
    let source = DirectoryHandle::open_without_symlinks(&plan.root).map_err(io_error)?;
    if fs::fstat(&source.fd).map_err(io_error)?.st_mode & 0o500 != 0o500 {
        return Err(inaccessible());
    }
    for entry in &plan.entries {
        check(cancel)?;
        let required = match entry.kind {
            FileKind::Directory => 0o500,
            FileKind::Regular => 0o400,
            _ => continue,
        };
        if crate::tree_copy_resume_manifest::observe_member(&source, &entry.relative)
            .map_err(io_error)?
            .mode
            & required
            != required
        {
            return Err(inaccessible());
        }
    }
    Ok(())
}
fn verify_namespace(
    r: &Request<'_>,
    stage: &Stage<'_>,
    tree: &DirectoryHandle,
    work: &DirectoryHandle,
    state: &TreeCopyStageCheckpoint,
) -> Result<(), TreeCopyError> {
    r.routes(state.source_parent)?;
    stage.check_wrapper().map_err(io_error)?;
    if names(stage.wrapper()).map_err(io_error)? != [OsString::from("tree"), OsString::from("work")]
        || child(stage.wrapper(), OsStr::new("tree"))
            .map_err(io_error)?
            .map(|x| x.metadata.file)
            != Some(tree.identity())
        || child(stage.wrapper(), OsStr::new("work"))
            .map_err(io_error)?
            .map(|x| x.metadata.file)
            != Some(work.identity())
    {
        return Err(TreeCopyError::StagingChanged);
    }
    for dir in [stage.wrapper(), work] {
        let meta = fs::fstat(&dir.fd).map_err(io_error)?;
        if meta.st_uid != rustix::process::geteuid().as_raw()
            || !matches!(meta.st_mode & 0o7777, 0o700 | 0o2700)
        {
            return Err(TreeCopyError::StagingChanged);
        }
    }
    if state.member_regular.is_some() {
        member_regular::validate_namespace(r, work, state)?;
    } else {
        let work_names = names(work).map_err(io_error)?;
        if !work_names.is_empty() && work_names != [OsString::from("item")] {
            return Err(TreeCopyError::StagingChanged);
        }
        if let Some(item) = child(work, OsStr::new("item")).map_err(io_error)?
            && state.candidate != Some(item.metadata.file)
        {
            return Err(TreeCopyError::StagingChanged);
        }
    }
    Ok(())
}
fn verify_prefix(
    r: &Request<'_>,
    tree: &DirectoryHandle,
    state: &TreeCopyStageCheckpoint,
) -> Result<(), TreeCopyError> {
    if staged_prefix_allow_next(
        r.plan,
        tree,
        state.completed as usize,
        state.candidate,
        state.hard_links,
        r.cancel,
    )
    .map_err(io_error)?
        != state.prefix_digest
    {
        return Err(TreeCopyError::StagingChanged);
    }
    Ok(())
}
struct DirectoryMaps {
    prefix_bytes: Vec<u64>,
    total: u64,
    source: HashMap<PathBuf, FileIdentity>,
    staged: HashMap<PathBuf, FileIdentity>,
    groups: Option<TreeLinkGroups>,
    leaders: HashMap<usize, FileIdentity>,
}
impl DirectoryMaps {
    fn new(
        plan: &TreeCopyPlan,
        source: &DirectoryHandle,
        tree: &DirectoryHandle,
        completed: u32,
        groups: Option<TreeLinkGroups>,
        cancel: &Cancellation,
    ) -> Result<Self, TreeCopyError> {
        if source.identity() != plan.identity {
            return Err(TreeCopyError::SourceChanged);
        }
        let measured =
            crate::tree_copy_payload::measure(plan, cancel).map_err(|error| match error {
                crate::tree_copy_payload::PayloadError::Cancelled => TreeCopyError::Cancelled,
                crate::tree_copy_payload::PayloadError::Changed => TreeCopyError::SourceChanged,
                crate::tree_copy_payload::PayloadError::ByteBudget => TreeCopyError::ByteBudget,
                crate::tree_copy_payload::PayloadError::Io(error) => TreeCopyError::Io(error),
            })?;
        let mut prefix_bytes = Vec::with_capacity(plan.entries.len() + 1);
        prefix_bytes.push(0u64);
        let mut origins = HashMap::from([(PathBuf::new(), source.identity())]);
        let mut staged = HashMap::from([(PathBuf::new(), tree.identity())]);
        let mut leaders = HashMap::new();
        for (index, entry) in plan.entries.iter().enumerate() {
            let increment = if entry.kind == FileKind::Regular {
                u64::try_from(measured.observed[index].ok_or(TreeCopyError::SourceChanged)?[0])
                    .map_err(|_| TreeCopyError::ByteBudget)?
            } else {
                0
            };
            prefix_bytes.push(
                prefix_bytes[index]
                    .checked_add(increment)
                    .ok_or(TreeCopyError::ByteBudget)?,
            );

            if entry.kind == FileKind::Directory {
                origins.insert(entry.relative.clone(), entry.identity);
                if index < completed as usize {
                    staged.insert(
                        entry.relative.clone(),
                        pinned_child_dir(tree, &entry.relative)
                            .map_err(|_| TreeCopyError::StagingChanged)?
                            .identity(),
                    );
                }
            }
            if index < completed as usize
                && groups
                    .as_ref()
                    .and_then(|groups| groups.get(index))
                    .is_some_and(|group| group.first == index)
            {
                leaders.insert(
                    index,
                    crate::tree_copy_resume_manifest::observe_member(tree, &entry.relative)
                        .map_err(io_error)?
                        .metadata
                        .file,
                );
            }
        }
        Ok(Self {
            prefix_bytes,
            total: measured.bytes,
            source: origins,
            staged,
            groups,
            leaders,
        })
    }
    fn verify(
        &self,
        source: &DirectoryHandle,
        tree: &DirectoryHandle,
        path: &Path,
    ) -> Result<(), TreeCopyError> {
        let origin = pinned_child_dir(source, path).map_err(|_| TreeCopyError::SourceChanged)?;
        let staged = pinned_child_dir(tree, path).map_err(|_| TreeCopyError::StagingChanged)?;
        let stat = fs::fstat(&staged.fd).map_err(io_error)?;
        if self.source.get(path) != Some(&origin.identity())
            || self.staged.get(path) != Some(&staged.identity())
            || stat.st_uid != rustix::process::geteuid().as_raw()
            || !matches!(stat.st_mode & 0o7777, 0o700 | 0o2700)
        {
            return Err(TreeCopyError::StagingChanged);
        }
        Ok(())
    }
}

fn member(
    r: &Request<'_>,
    stage: &Stage<'_>,
    source: &DirectoryHandle,
    tree: &DirectoryHandle,
    work: &DirectoryHandle,
    state: &mut TreeCopyStageCheckpoint,
    maps: &mut DirectoryMaps,
) -> Result<(), TreeCopyError> {
    verify_namespace(r, stage, tree, work, state)?;
    let entry = &r.plan.entries[state.completed as usize];
    let index = state.completed as usize;
    let links = maps.groups.as_ref().and_then(|groups| groups.get(index));
    let relative_parent = entry.relative.parent().ok_or(TreeCopyError::InvalidName)?;
    let name = entry
        .relative
        .file_name()
        .ok_or(TreeCopyError::InvalidName)?;
    let origin =
        pinned_child_dir(source, relative_parent).map_err(|_| TreeCopyError::SourceChanged)?;
    let parent =
        pinned_child_dir(tree, relative_parent).map_err(|_| TreeCopyError::StagingChanged)?;
    maps.verify(source, tree, relative_parent)?;
    let base_bytes = maps.prefix_bytes[state.completed as usize];
    let total_bytes = maps.total;
    let report = |event| {
        if let CopyProgress::Staging { completed, .. } = event {
            (r.callbacks.progress)(CopyProgress::Staging {
                completed: base_bytes.saturating_add(completed).min(total_bytes),
                total: total_bytes,
            });
        }
    };
    if let Some(group) = links.filter(|group| group.first != index) {
        if !names(work).map_err(io_error)?.is_empty() || state.member_regular.is_some() {
            return Err(TreeCopyError::StagingChanged);
        }
        member_alias(r, stage, source, tree, state, maps, group)?;
    } else {
        if entry.kind == FileKind::Regular && state.candidate.is_none() {
            member_regular::run(
                member_regular::Context {
                    r,
                    stage,
                    source,
                    tree,
                    work,
                    maps,
                },
                state,
                &report,
            )?;
        }
        let current = child(&parent, name).map_err(io_error)?;
        if let Some(current) = current {
            if state.candidate != Some(current.metadata.file)
                || child(work, OsStr::new("item")).map_err(io_error)?.is_some()
            {
                return Err(TreeCopyError::StagingChanged);
            }
        } else {
            if state.candidate.is_none() {
                let work_path = r.displayed_target.join(stage.name()).join("work");
                let candidate = std::cell::Cell::new(None);
                let base = state.clone();
                let bind = |identity| -> io::Result<()> {
                    candidate.set(Some(identity));
                    let mut next = base.clone();
                    next.candidate = Some(identity);
                    maps.verify(source, tree, relative_parent)
                        .map_err(|e| io::Error::other(format!("{e:?}")))?;
                    r.checkpoint(&next)
                        .map_err(|e| io::Error::other(format!("{e:?}")))?;
                    maps.verify(source, tree, relative_parent)
                        .map_err(|e| io::Error::other(format!("{e:?}")))
                };
                match entry.kind {
                    FileKind::Directory => {
                        fs::mkdirat(&work.fd, "item", Mode::RWXU).map_err(io_error)?;
                        let item = directory(work, OsStr::new("item")).map_err(io_error)?;
                        item.sync_entries().map_err(io_error)?;
                        work.sync_entries().map_err(io_error)?;
                        bind(item.identity()).map_err(io_error)?;
                    }
                    FileKind::Regular => return Err(TreeCopyError::StagingChanged),
                    FileKind::Symlink => {
                        let receipt = work
                            .copy_symlink_no_replace_checkpointed_with_progress(
                                CopySource {
                                    parent: &origin,
                                    displayed_parent: &r.plan.root.join(relative_parent),
                                    name,
                                    expected_file: entry.identity,
                                },
                                CopyDestination {
                                    displayed_parent: &work_path,
                                    name: OsStr::new("item"),
                                },
                                r.cancel,
                                &report,
                                &|_, _| Ok(()),
                            )
                            .map_err(TreeCopyError::File)?;
                        work.sync_entries().map_err(io_error)?;
                        bind(receipt.identity).map_err(io_error)?;
                    }
                    _ => return Err(TreeCopyError::SourceChanged),
                }
                state.candidate = candidate.get();
            }
            verify_namespace(r, stage, tree, work, state)?;
            let item = child(work, OsStr::new("item"))
                .map_err(io_error)?
                .ok_or(TreeCopyError::StagingChanged)?;
            if state.candidate != Some(item.metadata.file) {
                return Err(TreeCopyError::StagingChanged);
            }
            validate_work_member(r, source, work, entry, item)?;
            r.routes(state.source_parent)?;
            stage.check_wrapper().map_err(io_error)?;
            maps.verify(source, tree, relative_parent)?;
            fs::renameat_with(&work.fd, "item", &parent.fd, name, RenameFlags::NOREPLACE)
                .map_err(io_error)?;
        }
    }
    work.sync_entries().map_err(io_error)?;
    parent.sync_entries().map_err(io_error)?;
    maps.verify(source, tree, relative_parent)?;
    let candidate = state.candidate.ok_or(TreeCopyError::StagingChanged)?;
    if child(&parent, name)
        .map_err(io_error)?
        .map(|value| value.metadata.file)
        != Some(candidate)
    {
        return Err(TreeCopyError::StagingChanged);
    }
    let completed = state.completed + 1;
    let digest = extend_staged_prefix(
        r.plan,
        tree,
        state.completed as usize,
        candidate,
        state.prefix_digest,
        links,
        r.cancel,
    )
    .map_err(io_error)?;
    if entry.kind == FileKind::Directory {
        maps.staged.insert(entry.relative.clone(), candidate);
    }
    if links.is_some_and(|group| group.first == index) {
        maps.leaders.insert(index, candidate);
    }
    state.completed = completed;
    state.prefix_digest = digest;
    state.candidate = None;
    (r.callbacks.progress)(CopyProgress::Staging {
        completed: maps.prefix_bytes[state.completed as usize],
        total: maps.total,
    });
    maps.verify(source, tree, relative_parent)?;
    r.checkpoint(state)?;
    maps.verify(source, tree, relative_parent)?;
    Ok(())
}

fn member_alias(
    r: &Request<'_>,
    stage: &Stage<'_>,
    source: &DirectoryHandle,
    tree: &DirectoryHandle,
    state: &mut TreeCopyStageCheckpoint,
    maps: &DirectoryMaps,
    group: MemberLinks,
) -> Result<(), TreeCopyError> {
    use crate::tree_copy_resume_manifest::observe_member;

    let entry = &r.plan.entries[state.completed as usize];
    let relative_parent = entry.relative.parent().ok_or(TreeCopyError::InvalidName)?;
    let name = entry
        .relative
        .file_name()
        .ok_or(TreeCopyError::InvalidName)?;
    let parent =
        pinned_child_dir(tree, relative_parent).map_err(|_| TreeCopyError::StagingChanged)?;
    if maps.staged.get(relative_parent) != Some(&parent.identity()) {
        return Err(TreeCopyError::StagingChanged);
    }
    let leader = &r.plan.entries[group.first].relative;
    let leader_parent = leader.parent().ok_or(TreeCopyError::InvalidName)?;
    let expected = *maps
        .leaders
        .get(&group.first)
        .ok_or(TreeCopyError::StagingChanged)?;
    if state
        .candidate
        .is_some_and(|candidate| candidate != expected)
    {
        return Err(TreeCopyError::StagingChanged);
    }
    let recheck = || -> Result<_, TreeCopyError> {
        r.routes(state.source_parent)?;
        stage.check_wrapper().map_err(io_error)?;
        maps.verify(source, tree, relative_parent)?;
        maps.verify(source, tree, leader_parent)?;
        let before = observe_member(source, &entry.relative).map_err(io_error)?;
        if before.metadata.file != entry.identity {
            return Err(TreeCopyError::SourceChanged);
        }
        let current = child(&parent, name).map_err(io_error)?;
        let found = observe_member(tree, leader).map_err(io_error)?;
        if found.metadata.file != expected
            || found.links != group.ordinal - u64::from(current.is_none())
            || current.is_some_and(|current| current != found)
        {
            return Err(TreeCopyError::StagingChanged);
        }
        Ok(current)
    };
    let current = recheck()?;
    if current.is_some() {
        if state.candidate != Some(expected) {
            return Err(TreeCopyError::StagingChanged);
        }
    } else {
        if state.candidate.is_none() {
            let mut next = state.clone();
            next.candidate = Some(expected);
            r.checkpoint(&next)?;
        }
        check(r.cancel)?;
        if recheck()?.is_some() {
            return Err(TreeCopyError::StagingChanged);
        }
        link_staged_member(tree, leader, expected, &parent, name).map_err(io_error)?;
        recheck()?.ok_or(TreeCopyError::StagingChanged)?;
        state.candidate = Some(expected);
    }
    Ok(())
}
fn validate_work_member(
    r: &Request<'_>,
    source: &DirectoryHandle,
    work: &DirectoryHandle,
    entry: &crate::TreeCopyEntry,
    item: NamespaceObservation,
) -> Result<(), TreeCopyError> {
    let source_before = crate::tree_copy_resume_manifest::observe_member(source, &entry.relative)
        .map_err(io_error)?;
    if source_before.metadata.file != entry.identity {
        return Err(TreeCopyError::SourceChanged);
    }
    if item.uid != rustix::process::geteuid().as_raw()
        || (entry.kind != FileKind::Directory && item.links != 1)
        || (entry.kind == FileKind::Regular && item.mode & 0o7777 != source_before.mode & 0o777)
    {
        return Err(TreeCopyError::StagingChanged);
    }
    match entry.kind {
        FileKind::Directory => {
            if FileType::from_raw_mode(item.mode) != FileType::Directory
                || !matches!(item.mode & 0o7777, 0o700 | 0o2700)
                || !names(&directory(work, OsStr::new("item")).map_err(io_error)?)
                    .map_err(io_error)?
                    .is_empty()
            {
                return Err(TreeCopyError::StagingChanged);
            }
        }
        FileKind::Symlink => {
            if FileType::from_raw_mode(item.mode) != FileType::Symlink
                || fs::readlinkat(&source.fd, &entry.relative, Vec::new()).map_err(io_error)?
                    != fs::readlinkat(&work.fd, "item", Vec::new()).map_err(io_error)?
            {
                return Err(TreeCopyError::StagingChanged);
            }
        }
        FileKind::Regular => {
            if FileType::from_raw_mode(item.mode) != FileType::RegularFile {
                return Err(TreeCopyError::StagingChanged);
            }
            let origin = pinned_child_dir(
                source,
                entry.relative.parent().ok_or(TreeCopyError::InvalidName)?,
            )
            .map_err(|_| TreeCopyError::SourceChanged)?;
            let work_path = std::fs::read_link(crate::copy::fd_path(&work.fd)).map_err(io_error)?;
            let result = crate::compare_regular_content(
                crate::ContentSelection {
                    parent: &origin,
                    displayed_parent: &r.plan.root.join(entry.relative.parent().unwrap()),
                    name: entry.relative.file_name().unwrap(),
                    identity: entry.identity,
                },
                crate::ContentSelection {
                    parent: work,
                    displayed_parent: &work_path,
                    name: OsStr::new("item"),
                    identity: item.metadata.file,
                },
                r.cancel,
            )
            .map_err(|_| error("tree member comparison failed"))?;
            if result != crate::ContentMatch::Equal {
                return Err(TreeCopyError::StagingChanged);
            }
        }
        _ => return Err(TreeCopyError::SourceChanged),
    }
    if crate::tree_copy_resume_manifest::observe_member(source, &entry.relative)
        .map_err(io_error)?
        != source_before
        || child(work, OsStr::new("item")).map_err(io_error)? != Some(item)
    {
        return Err(TreeCopyError::StagingChanged);
    }
    Ok(())
}
fn publish(
    r: &Request<'_>,
    stage: &Stage<'_>,
    tree: &DirectoryHandle,
    work: &DirectoryHandle,
    state: &TreeCopyStageCheckpoint,
) -> Result<DurableTreeCopyReceipt, TreeCopyError> {
    let mut bytes = 0u64;
    for entry in &r.plan.entries {
        if entry.kind == FileKind::Regular {
            bytes = bytes
                .checked_add(
                    crate::tree_copy_resume_manifest::observe_member(tree, &entry.relative)
                        .map_err(io_error)?
                        .metadata
                        .size,
                )
                .ok_or(TreeCopyError::ByteBudget)?;
        }
    }
    (r.callbacks.progress)(CopyProgress::Finalizing);
    verify_namespace(r, stage, tree, work, state)?;
    verify_prefix(r, tree, state)?;
    if state.candidate.is_some()
        || state.member_regular.is_some()
        || !names(work).map_err(io_error)?.is_empty()
    {
        return Err(TreeCopyError::StagingChanged);
    }
    if source_manifest(r.plan, r.cancel).map_err(io_error)? != state.manifest {
        return Err(TreeCopyError::SourceChanged);
    }
    if child(r.target, r.name).map_err(io_error)?.is_some() {
        return Err(TreeCopyError::DestinationExists);
    }
    (r.callbacks.before_publish)(tree.identity())
        .map_err(|e| TreeCopyError::File(CopyError::PublicationCheckpoint(e)))?;
    verify_namespace(r, stage, tree, work, state)?;
    verify_prefix(r, tree, state)?;
    if source_manifest(r.plan, r.cancel).map_err(io_error)? != state.manifest {
        return Err(TreeCopyError::SourceChanged);
    }
    crate::tree_copy::preserve_directory_metadata(r.plan, tree)?;
    // Metadata and contents are durable before root publication. Both affected
    // namespaces are synced again after the no-replace rename.
    work.sync_entries().map_err(io_error)?;
    stage.wrapper().sync_entries().map_err(io_error)?;
    verify_namespace(r, stage, tree, work, state)?;
    verify_prefix(r, tree, state)?;
    if source_manifest(r.plan, r.cancel).map_err(io_error)? != state.manifest {
        return Err(TreeCopyError::SourceChanged);
    }
    let before = NamespaceObservation::from_stat(&fs::fstat(&tree.fd).map_err(io_error)?)
        .ok_or(TreeCopyError::StagingChanged)?;
    let publication = match stage.publish(tree, r.name) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            return Err(TreeCopyError::DestinationExists);
        }
        Err(error) => TreeCopyPublication::PublicationUnconfirmed(error),
        Ok(()) => {
            let confirmed = (|| -> io::Result<()> {
                r.routes(state.source_parent)
                    .map_err(|e| io::Error::other(format!("{e:?}")))?;
                stage.check_wrapper()?;
                stage.wrapper().sync_entries()?;
                r.target.sync_entries()?;
                if child(r.target, r.name)?.map(|x| x.metadata.file) != Some(tree.identity()) {
                    return Err(io::Error::other("published tree root changed"));
                }
                let after = NamespaceObservation::from_stat(&fs::fstat(&tree.fd)?)
                    .ok_or_else(|| io::Error::other("published tree witness unavailable"))?;
                // Root rename changes ctime; remaining witness fields must match.
                let mut adjusted = after;
                adjusted.metadata.ctime_seconds = before.metadata.ctime_seconds;
                adjusted.metadata.ctime_nanos = before.metadata.ctime_nanos;
                if adjusted != before || child(r.target, r.name)? != Some(after) {
                    return Err(io::Error::other("published tree witness changed"));
                }
                if staged_prefix(
                    r.plan,
                    tree,
                    state.completed as usize,
                    state.hard_links,
                    r.cancel,
                )? != state.prefix_digest
                {
                    return Err(io::Error::other("published tree prefix changed"));
                }
                if source_manifest(r.plan, r.cancel)? != state.manifest {
                    return Err(io::Error::other(
                        "tree source manifest changed during publication",
                    ));
                }
                stage.check_wrapper()?;
                if let Some(after_sync) = r.callbacks.after_sync {
                    after_sync(tree.identity())?;
                }
                Ok(())
            })();
            match confirmed {
                Ok(()) => TreeCopyPublication::Synced,
                Err(error) => TreeCopyPublication::PublishedUnconfirmed(error),
            }
        }
    };
    let mut residue = Some(stage.name().to_owned());
    if matches!(publication, TreeCopyPublication::Synced)
        && stage.check_wrapper().is_ok()
        && names(work).is_ok_and(|names| names.is_empty())
        && child(stage.wrapper(), OsStr::new("work"))
            .ok()
            .flatten()
            .map(|x| x.metadata.file)
            == Some(work.identity())
        && fs::unlinkat(&stage.wrapper().fd, "work", AtFlags::REMOVEDIR).is_ok()
        && stage.remove_empty_wrapper().is_ok()
    {
        let _ = r.target.sync_entries();
        residue = None;
    }
    Ok(DurableTreeCopyReceipt {
        receipt: TreeCopyReceipt {
            identity: tree.identity(),
            files: r
                .plan
                .entries
                .iter()
                .filter(|e| e.kind != FileKind::Directory)
                .count(),
            directories: 1 + r
                .plan
                .entries
                .iter()
                .filter(|e| e.kind == FileKind::Directory)
                .count(),
            bytes,
            staging_remains: residue,
        },
        publication,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        fs as files,
        os::unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, symlink},
        },
        sync::atomic::{AtomicU64, Ordering},
    };
    struct Fixture {
        root: std::path::PathBuf,
        source: std::path::PathBuf,
        target_path: std::path::PathBuf,
        target: DirectoryHandle,
        plan: TreeCopyPlan,
    }
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "jwm-tree-resume-{}-{stamp}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            files::DirBuilder::new().mode(0o700).create(&root).unwrap();
            let source = root.join("source");
            let target_path = root.join("target");
            for dir in [&source, &target_path] {
                files::DirBuilder::new().mode(0o700).create(dir).unwrap();
            }
            files::create_dir(source.join("a-dir")).unwrap();
            files::write(source.join("a-dir/inner"), b"inner bytes").unwrap();
            files::write(source.join("b-file"), vec![0x6a; 8193]).unwrap();
            symlink(OsStr::from_bytes(b"../missing-\x80"), source.join("c-link")).unwrap();
            files::create_dir(source.join("d-empty")).unwrap();
            let source_handle = DirectoryHandle::open_without_symlinks(&source).unwrap();
            let plan =
                crate::plan_tree_copy(&source, source_handle.identity(), &Cancellation::default())
                    .unwrap();
            let target = DirectoryHandle::open_without_symlinks(&target_path).unwrap();
            Self {
                root,
                source,
                target_path,
                target,
                plan,
            }
        }
        fn pause(&self, completed: u32, candidate: bool) -> TreeCopyStageCheckpoint {
            let saved = RefCell::new(None);
            let result = copy_tree_resumable(
                &self.plan,
                &self.target,
                &self.target_path,
                OsStr::new("output"),
                &Cancellation::default(),
                TreeCopyCallbacks {
                    progress: &|_| {},
                    checkpoint: &|state| {
                        *saved.borrow_mut() = Some(state.clone());
                        if state.completed == completed && state.candidate.is_some() == candidate {
                            Err(io::Error::other("interrupted checkpoint acknowledgment"))
                        } else {
                            Ok(())
                        }
                    },
                    before_publish: &|_| panic!("pause before root publication"),
                    after_sync: None,
                },
            );
            assert!(result.is_err());
            saved.into_inner().unwrap()
        }
        fn verify(&self) {
            let out = self.target_path.join("output");
            assert_eq!(
                files::read(out.join("a-dir/inner")).unwrap(),
                b"inner bytes"
            );
            assert_eq!(files::read(out.join("b-file")).unwrap(), vec![0x6a; 8193]);
            assert_eq!(
                files::read_link(out.join("c-link")).unwrap(),
                files::read_link(self.source.join("c-link")).unwrap()
            );
            assert!(out.join("d-empty").is_dir());
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            for path in [
                self.source.join("a-dir"),
                self.target_path.join("output"),
                self.target_path.join("output/a-dir"),
            ] {
                let _ = files::set_permissions(path, files::Permissions::from_mode(0o700));
            }
            let _ = files::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn resumes_exact_hard_link_candidates_before_and_after_link_creation() {
        for already_linked in [false, true] {
            let mut fixture = Fixture::new();
            files::hard_link(
                fixture.source.join("b-file"),
                fixture.source.join("a-dir/alias"),
            )
            .unwrap();
            files::hard_link(fixture.source.join("c-link"), fixture.source.join("z-link")).unwrap();
            files::hard_link(fixture.source.join("b-file"), fixture.root.join("external")).unwrap();
            fixture.plan = crate::plan_tree_copy(
                &fixture.source,
                fixture.plan.identity,
                &Cancellation::default(),
            )
            .unwrap();
            let alias_index = fixture
                .plan
                .entries
                .iter()
                .position(|entry| entry.relative == Path::new("b-file"))
                .unwrap();
            let saved = fixture.pause(alias_index as u32, true);
            assert!(saved.hard_links);
            let staging = fixture.target_path.join(&saved.wrapper_name).join("tree");
            let initial = files::metadata(staging.join("a-dir/alias")).unwrap();
            assert_eq!(saved.candidate.unwrap().inode, initial.ino());
            assert_eq!(initial.nlink(), 1);
            if already_linked {
                files::hard_link(staging.join("a-dir/alias"), staging.join("b-file")).unwrap();
            }
            resume_tree_copy(
                &fixture.plan,
                &fixture.target,
                &fixture.target_path,
                OsStr::new("output"),
                &saved,
                &Cancellation::default(),
                TreeCopyCallbacks {
                    progress: &|_| {},
                    checkpoint: &|_| Ok(()),
                    before_publish: &|_| Ok(()),
                    after_sync: None,
                },
            )
            .unwrap();
            fixture.verify();
            for name in ["a-dir/alias", "b-file"] {
                let member =
                    files::metadata(fixture.target_path.join("output").join(name)).unwrap();
                assert_eq!((member.ino(), member.nlink()), (initial.ino(), 2));
            }
            let out = fixture.target_path.join("output");
            assert_eq!(
                files::symlink_metadata(out.join("c-link")).unwrap().ino(),
                files::symlink_metadata(out.join("z-link")).unwrap().ino()
            );
            assert_eq!(
                files::read_link(out.join("z-link")).unwrap().as_os_str(),
                OsStr::from_bytes(b"../missing-\x80")
            );
            let legacy = fixture.target_path.join("direct");
            crate::copy_tree_no_replace(
                &fixture.plan,
                &fixture.target,
                &fixture.target_path,
                OsStr::new("direct"),
                &Cancellation::default(),
            )
            .unwrap();
            assert_eq!(
                files::metadata(legacy.join("a-dir/alias")).unwrap().ino(),
                files::metadata(legacy.join("b-file")).unwrap().ino()
            );
            assert_eq!(
                files::symlink_metadata(legacy.join("c-link"))
                    .unwrap()
                    .ino(),
                files::symlink_metadata(legacy.join("z-link"))
                    .unwrap()
                    .ino()
            );
            assert_eq!(
                files::metadata(fixture.root.join("external"))
                    .unwrap()
                    .nlink(),
                3
            );
        }
    }

    #[test]
    fn resumes_durable_members_and_exact_work_or_already_linked_candidate() {
        for variant in 0..3 {
            let fixture = Fixture::new();
            let saved = fixture.pause(if variant == 0 { 2 } else { 1 }, variant != 0);
            let wrapper = fixture.target_path.join(&saved.wrapper_name);
            if variant == 2 {
                let entry = &fixture.plan.entries[saved.completed as usize];
                files::rename(
                    wrapper.join("work/item"),
                    wrapper.join("tree").join(&entry.relative),
                )
                .unwrap();
            }
            let receipt = resume_tree_copy(
                &fixture.plan,
                &fixture.target,
                &fixture.target_path,
                OsStr::new("output"),
                &saved,
                &Cancellation::default(),
                TreeCopyCallbacks {
                    progress: &|_| {},
                    checkpoint: &|_| Ok(()),
                    before_publish: &|_| Ok(()),
                    after_sync: None,
                },
            )
            .unwrap();
            assert!(matches!(receipt.publication, TreeCopyPublication::Synced));
            assert_eq!(receipt.receipt.identity, saved.tree_identity);
            assert_eq!(
                files::metadata(fixture.target_path.join("output"))
                    .unwrap()
                    .ino(),
                saved.tree_identity.inode
            );
            assert!(!wrapper.exists());
            fixture.verify();
        }
    }
    #[test]
    fn unknown_stage_entries_are_never_removed_and_postsync_rejection_is_uncertain() {
        let fixture = Fixture::new();
        let saved = fixture.pause(1, false);
        let wrapper = fixture.target_path.join(&saved.wrapper_name);
        let foreign = wrapper.join("tree/untracked");
        files::write(&foreign, b"keep foreign").unwrap();
        assert!(
            resume_tree_copy(
                &fixture.plan,
                &fixture.target,
                &fixture.target_path,
                OsStr::new("output"),
                &saved,
                &Cancellation::default(),
                TreeCopyCallbacks {
                    progress: &|_| {},
                    checkpoint: &|_| panic!("invalidstage"),
                    before_publish: &|_| panic!("invalidstage"),
                    after_sync: None
                }
            )
            .is_err()
        );
        assert_eq!(files::read(foreign).unwrap(), b"keep foreign");
        assert!(!fixture.target_path.join("output").exists());
        let other = Fixture::new();
        let synced = Cell::new(false);
        let receipt = copy_tree_resumable(
            &other.plan,
            &other.target,
            &other.target_path,
            OsStr::new("output"),
            &Cancellation::default(),
            TreeCopyCallbacks {
                progress: &|_| {},
                checkpoint: &|_| Ok(()),
                before_publish: &|_| Ok(()),
                after_sync: Some(&|_| {
                    synced.set(true);
                    Err(io::Error::other("proofjournal unavailable"))
                }),
            },
        )
        .unwrap();
        assert!(synced.get());
        assert!(matches!(
            receipt.publication,
            TreeCopyPublication::PublishedUnconfirmed(_)
        ));
        other.verify();
        assert!(receipt.receipt.staging_remains.is_some());
    }
    #[test]
    fn aggregate_progress_and_final_directory_modes_survive_inherited_setgid_staging() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = Fixture::new();
        files::set_permissions(
            fixture.source.join("a-dir"),
            files::Permissions::from_mode(0o500),
        )
        .unwrap();
        files::set_permissions(
            fixture.source.join("d-empty"),
            files::Permissions::from_mode(0o755),
        )
        .unwrap();
        files::set_permissions(&fixture.target_path, files::Permissions::from_mode(0o2700))
            .unwrap();
        let progress = RefCell::new(Vec::new());
        let finalizing = Cell::new(0);
        let receipt = copy_tree_resumable(
            &fixture.plan,
            &fixture.target,
            &fixture.target_path,
            OsStr::new("output"),
            &Cancellation::default(),
            TreeCopyCallbacks {
                progress: &|event| match event {
                    CopyProgress::Staging { completed, total } => {
                        progress.borrow_mut().push((completed, total))
                    }
                    CopyProgress::Finalizing => finalizing.set(finalizing.get() + 1),
                    _ => {}
                },
                checkpoint: &|_| Ok(()),
                before_publish: &|_| Ok(()),
                after_sync: None,
            },
        )
        .unwrap();
        assert!(matches!(receipt.publication, TreeCopyPublication::Synced));
        assert_eq!(finalizing.get(), 1);
        let progress = progress.into_inner();
        assert!(!progress.is_empty());
        assert!(progress.iter().all(|(_, total)| *total == 8204));
        assert!(progress.windows(2).all(|pair| pair[0].0 <= pair[1].0));
        assert_eq!(progress.last(), Some(&(8204, 8204)));
        assert_eq!(
            files::metadata(fixture.target_path.join("output/a-dir"))
                .unwrap()
                .mode()
                & 0o7777,
            0o500
        );
        assert_eq!(
            files::metadata(fixture.target_path.join("output/d-empty"))
                .unwrap()
                .mode()
                & 0o7777,
            0o755
        );
        fixture.verify();
    }
    #[test]
    fn continues_complete_private_root_after_gate_and_partial_final_directory_modes() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = Fixture::new();
        files::set_permissions(
            fixture.source.join("a-dir"),
            files::Permissions::from_mode(0o500),
        )
        .unwrap();
        let saved = RefCell::new(None);
        assert!(
            copy_tree_resumable(
                &fixture.plan,
                &fixture.target,
                &fixture.target_path,
                OsStr::new("output"),
                &Cancellation::default(),
                TreeCopyCallbacks {
                    progress: &|_| {},
                    checkpoint: &|state| {
                        *saved.borrow_mut() = Some(state.clone());
                        Ok(())
                    },
                    before_publish: &|_| Err(io::Error::other(
                        "exit after original publication gate"
                    )),
                    after_sync: None,
                }
            )
            .is_err()
        );
        let saved = saved.into_inner().unwrap();
        let wrapper = fixture.target_path.join(&saved.wrapper_name);
        files::set_permissions(
            wrapper.join("tree/a-dir"),
            files::Permissions::from_mode(0o500),
        )
        .unwrap();
        let confirmed = Cell::new(false);
        let receipt = continue_tree_copy_publication(
            &fixture.plan,
            &fixture.target,
            &fixture.target_path,
            OsStr::new("output"),
            &saved,
            &Cancellation::default(),
            TreeCopyCallbacks {
                progress: &|_| {},
                checkpoint: &|_| panic!("complete gated tree must not rewrite progress"),
                before_publish: &|identity| {
                    assert_eq!(identity, saved.tree_identity);
                    confirmed.set(true);
                    Ok(())
                },
                after_sync: None,
            },
        )
        .unwrap();
        assert!(confirmed.get());
        assert!(matches!(receipt.publication, TreeCopyPublication::Synced));
        assert_eq!(receipt.receipt.identity, saved.tree_identity);
        assert!(!wrapper.exists());
        fixture.verify();
    }

    #[test]
    fn published_root_requires_full_current_verification_and_records_new_sync_receipt() {
        for reject in [false, true] {
            let fixture = Fixture::new();
            let saved = RefCell::new(None);
            let original = copy_tree_resumable(
                &fixture.plan,
                &fixture.target,
                &fixture.target_path,
                OsStr::new("output"),
                &Cancellation::default(),
                TreeCopyCallbacks {
                    progress: &|_| {},
                    checkpoint: &|state| {
                        *saved.borrow_mut() = Some(state.clone());
                        Ok(())
                    },
                    before_publish: &|_| Ok(()),
                    after_sync: Some(&|_| {
                        Err(io::Error::other("original sync proof was not acknowledged"))
                    }),
                },
            )
            .unwrap();
            assert!(matches!(
                original.publication,
                TreeCopyPublication::PublishedUnconfirmed(_)
            ));
            let saved = saved.into_inner().unwrap();
            let wrapper = fixture.target_path.join(&saved.wrapper_name);
            assert!(!wrapper.join("tree").exists());
            if reject {
                files::write(fixture.target_path.join("output/b-file"), vec![0x7b; 8193]).unwrap();
            }
            let gate = Cell::new(false);
            let proof = Cell::new(false);
            let result = continue_tree_copy_publication(
                &fixture.plan,
                &fixture.target,
                &fixture.target_path,
                OsStr::new("output"),
                &saved,
                &Cancellation::default(),
                TreeCopyCallbacks {
                    progress: &|_| {},
                    checkpoint: &|_| panic!("no new member progress"),
                    before_publish: &|identity| {
                        assert_eq!(identity, saved.tree_identity);
                        gate.set(true);
                        Ok(())
                    },
                    after_sync: Some(&|identity| {
                        assert_eq!(identity, saved.tree_identity);
                        proof.set(true);
                        Ok(())
                    }),
                },
            );
            if reject {
                assert!(result.is_err());
                assert!(!gate.get());
                assert!(!proof.get());
                assert!(wrapper.is_dir());
                assert_eq!(
                    files::read(fixture.target_path.join("output/b-file")).unwrap(),
                    vec![0x7b; 8193]
                );
            } else {
                assert!(matches!(
                    result.unwrap().publication,
                    TreeCopyPublication::Synced
                ));
                assert!(gate.get());
                assert!(proof.get());
                assert!(!wrapper.exists());
                fixture.verify();
            }
        }
    }

    #[test]
    fn published_root_can_recover_without_its_wrapper_and_rejects_a_late_replacement() {
        for (remove_wrapper, reappears) in [(false, false), (true, false), (true, true)] {
            let fixture = Fixture::new();
            let saved = RefCell::new(None);
            let original = copy_tree_resumable(
                &fixture.plan,
                &fixture.target,
                &fixture.target_path,
                OsStr::new("output"),
                &Cancellation::default(),
                TreeCopyCallbacks {
                    progress: &|_| {},
                    checkpoint: &|state| {
                        *saved.borrow_mut() = Some(state.clone());
                        Ok(())
                    },
                    before_publish: &|_| Ok(()),
                    after_sync: Some(&|_| Err(io::Error::other("sync receipt unavailable"))),
                },
            )
            .unwrap();
            assert!(matches!(
                original.publication,
                TreeCopyPublication::PublishedUnconfirmed(_)
            ));
            let saved = saved.into_inner().unwrap();
            let wrapper = fixture.target_path.join(&saved.wrapper_name);
            let output = fixture.target_path.join("output");
            files::remove_dir(wrapper.join("work")).unwrap();
            if remove_wrapper {
                files::remove_dir(&wrapper).unwrap();
            }
            let receipt_written = Cell::new(false);
            let receipt = continue_tree_copy_publication(
                &fixture.plan,
                &fixture.target,
                &fixture.target_path,
                OsStr::new("output"),
                &saved,
                &Cancellation::default(),
                TreeCopyCallbacks {
                    progress: &|_| {},
                    checkpoint: &|_| panic!("revalidation cannot rewrite staging"),
                    before_publish: &|identity| {
                        assert_eq!(identity, saved.tree_identity);
                        if reappears {
                            files::create_dir(&wrapper)?;
                            files::write(wrapper.join("foreign"), b"unrelated")?;
                        }
                        Ok(())
                    },
                    after_sync: Some(&|identity| {
                        assert_eq!(identity, saved.tree_identity);
                        receipt_written.set(true);
                        Ok(())
                    }),
                },
            )
            .unwrap();
            assert_eq!(receipt.receipt.identity, saved.tree_identity);
            assert_eq!(
                files::metadata(&output).unwrap().ino(),
                saved.tree_identity.inode
            );
            assert_eq!(
                receipt.receipt.staging_remains,
                (!remove_wrapper).then(|| saved.wrapper_name.clone()),
            );
            assert_eq!(receipt_written.get(), !reappears);
            if reappears {
                assert!(matches!(
                    receipt.publication,
                    TreeCopyPublication::PublishedUnconfirmed(_)
                ));
                assert_eq!(files::read(wrapper.join("foreign")).unwrap(), b"unrelated");
            } else {
                assert!(matches!(receipt.publication, TreeCopyPublication::Synced));
                if remove_wrapper {
                    assert!(!wrapper.exists());
                } else {
                    assert_eq!(files::read_dir(&wrapper).unwrap().count(), 0);
                }
            }
            fixture.verify();
        }
    }

    #[test]
    fn nested_regular_data_gate_link_and_synced_handoff_resume_without_new_member_inode() {
        use std::os::unix::fs::PermissionsExt;
        for cut in 0..4 {
            let fixture = Fixture::new();
            if cut == 1 {
                files::set_permissions(&fixture.target_path, files::Permissions::from_mode(0o2700))
                    .unwrap();
            }

            files::set_permissions(
                fixture.source.join("a-dir/inner"),
                files::Permissions::from_mode(0o444),
            )
            .unwrap();
            let saved = RefCell::new(None::<TreeCopyStageCheckpoint>);
            let stopped = Cell::new(false);
            let result = copy_tree_resumable(
                &fixture.plan,
                &fixture.target,
                &fixture.target_path,
                OsStr::new("output"),
                &Cancellation::default(),
                TreeCopyCallbacks {
                    progress: &|_| {},
                    checkpoint: &|state| {
                        let nested = state.member_regular.as_ref();
                        let stop = match cut {
                            0 => nested.is_some_and(|nested| {
                                nested.stage.synced_bytes > 0 && !nested.gate
                            }),
                            1 => {
                                nested.is_some_and(|nested| nested.gate && nested.synced.is_none())
                            }
                            2 => nested.is_some_and(|nested| nested.synced.is_some()),
                            _ => {
                                state.candidate.is_some()
                                    && nested.is_none()
                                    && saved.borrow().as_ref().is_some_and(|previous| {
                                        previous
                                            .member_regular
                                            .as_ref()
                                            .is_some_and(|nested| nested.synced.is_some())
                                    })
                            }
                        };
                        // Linked and handoff cuts model failure before recording the
                        // proposed row. Data/gate cuts model commit-before-exit.
                        if stop {
                            if cut < 2 {
                                *saved.borrow_mut() = Some(state.clone());
                            }
                            stopped.set(true);
                            return Err(io::Error::other("nested crash boundary"));
                        }
                        *saved.borrow_mut() = Some(state.clone());
                        Ok(())
                    },
                    before_publish: &|_| Ok(()),
                    after_sync: None,
                },
            );
            assert!(result.is_err());
            assert!(stopped.get());
            let saved = saved.into_inner().unwrap();
            let nested = saved.member_regular.as_ref().unwrap();
            let payload = nested.stage.payload_identity;
            let receipt = resume_tree_copy(
                &fixture.plan,
                &fixture.target,
                &fixture.target_path,
                OsStr::new("output"),
                &saved,
                &Cancellation::default(),
                TreeCopyCallbacks {
                    progress: &|_| {},
                    checkpoint: &|_| Ok(()),
                    before_publish: &|_| Ok(()),
                    after_sync: None,
                },
            )
            .unwrap();
            assert!(matches!(receipt.publication, TreeCopyPublication::Synced));
            let output = files::metadata(fixture.target_path.join("output/a-dir/inner")).unwrap();
            assert_eq!(
                (output.dev(), output.ino()),
                (payload.device, payload.inode)
            );
            assert_eq!(output.mode() & 0o7777, 0o444);
            fixture.verify();
        }
    }

    #[test]
    fn cancelled_nested_copy_preserves_its_recorded_member_stage() {
        let fixture = Fixture::new();
        let cancel = Cancellation::default();
        let saved = RefCell::new(None);
        let result = copy_tree_resumable(
            &fixture.plan,
            &fixture.target,
            &fixture.target_path,
            OsStr::new("output"),
            &cancel,
            TreeCopyCallbacks {
                progress: &|_| {},
                checkpoint: &|stage| {
                    *saved.borrow_mut() = Some(stage.clone());
                    if stage
                        .member_regular
                        .as_ref()
                        .is_some_and(|member| member.stage.synced_bytes > 0 && !member.gate)
                    {
                        cancel.cancel();
                    }
                    Ok(())
                },
                before_publish: &|_| panic!("cancelled copy published the root"),
                after_sync: None,
            },
        );
        assert!(result.is_err() && cancel.check().is_err());
        let saved = saved.into_inner().unwrap();
        let nested = saved.member_regular.as_ref().unwrap();
        let payload = fixture
            .target_path
            .join(&saved.wrapper_name)
            .join("work")
            .join(&nested.stage.staging_name)
            .join("payload");
        assert_eq!(
            files::metadata(&payload).unwrap().ino(),
            nested.stage.payload_identity.inode
        );
        let receipt = resume_tree_copy(
            &fixture.plan,
            &fixture.target,
            &fixture.target_path,
            OsStr::new("output"),
            &saved,
            &Cancellation::default(),
            TreeCopyCallbacks {
                progress: &|_| {},
                checkpoint: &|_| Ok(()),
                before_publish: &|_| Ok(()),
                after_sync: None,
            },
        )
        .unwrap();
        assert!(matches!(receipt.publication, TreeCopyPublication::Synced));
        fixture.verify();
    }

    #[test]
    fn corrupted_nested_synced_prefix_is_retained_and_never_becomes_member_candidate() {
        let fixture = Fixture::new();
        let saved = RefCell::new(None);
        assert!(
            copy_tree_resumable(
                &fixture.plan,
                &fixture.target,
                &fixture.target_path,
                OsStr::new("output"),
                &Cancellation::default(),
                TreeCopyCallbacks {
                    progress: &|_| {},
                    checkpoint: &|state| {
                        *saved.borrow_mut() = Some(state.clone());
                        if state
                            .member_regular
                            .as_ref()
                            .is_some_and(|nested| nested.stage.synced_bytes > 0 && !nested.gate)
                        {
                            Err(io::Error::other("stopped durable nested prefix"))
                        } else {
                            Ok(())
                        }
                    },
                    before_publish: &|_| Ok(()),
                    after_sync: None,
                }
            )
            .is_err()
        );
        let saved = saved.into_inner().unwrap();
        let nested = saved.member_regular.as_ref().unwrap();
        let payload = fixture
            .target_path
            .join(&saved.wrapper_name)
            .join("work")
            .join(&nested.stage.staging_name)
            .join("payload");
        files::write(&payload, b"wrong bytes").unwrap();
        let changed = files::read(&payload).unwrap();
        assert!(
            resume_tree_copy(
                &fixture.plan,
                &fixture.target,
                &fixture.target_path,
                OsStr::new("output"),
                &saved,
                &Cancellation::default(),
                TreeCopyCallbacks {
                    progress: &|_| {},
                    checkpoint: &|_| panic!("invalidprefix"),
                    before_publish: &|_| panic!("invalidprefix"),
                    after_sync: None
                }
            )
            .is_err()
        );
        assert_eq!(files::read(&payload).unwrap(), changed);
        assert!(!fixture.target_path.join("output").exists());
        assert!(
            !fixture
                .target_path
                .join(&saved.wrapper_name)
                .join("work/item")
                .exists()
        );
    }
}
