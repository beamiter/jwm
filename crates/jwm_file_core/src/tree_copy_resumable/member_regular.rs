//! A separately checkpointed regular member under the bound tree work folder.
use super::*;
use crate::{DurableCopyEvidence, RegularCopyCallbacks, RegularCopyCheckpoint};
use std::{
    cell::{Cell, RefCell},
    os::unix::ffi::OsStrExt,
};

pub(super) struct Context<'a, 'b> {
    pub r: &'a Request<'b>,
    pub stage: &'a Stage<'b>,
    pub source: &'a DirectoryHandle,
    pub tree: &'a DirectoryHandle,
    pub work: &'a DirectoryHandle,
    pub maps: &'a DirectoryMaps,
}
impl Context<'_, '_> {
    fn verify(&self, state: &TreeCopyStageCheckpoint) -> Result<(), TreeCopyError> {
        verify_namespace(self.r, self.stage, self.tree, self.work, state)?;
        let entry = &self.r.plan.entries[state.completed as usize];
        self.maps.verify(
            self.source,
            self.tree,
            entry.relative.parent().ok_or(TreeCopyError::InvalidName)?,
        )
    }
}
fn checkpoint(r: &Request<'_>, next: &TreeCopyStageCheckpoint) -> io::Result<()> {
    r.checkpoint(next)
        .map_err(|error| io::Error::other(format!("{error:?}")))
}

pub(super) fn validate_namespace(
    r: &Request<'_>,
    work: &DirectoryHandle,
    state: &TreeCopyStageCheckpoint,
) -> Result<(), TreeCopyError> {
    let nested = state
        .member_regular
        .as_ref()
        .ok_or(TreeCopyError::StagingChanged)?;
    let entry = r
        .plan
        .entries
        .get(state.completed as usize)
        .ok_or(TreeCopyError::StagingChanged)?;
    if entry.kind != FileKind::Regular
        || state.candidate.is_some()
        || nested.stage.source.metadata.file != entry.identity
        || nested.stage.payload_identity == entry.identity
        || nested.stage.synced_bytes > nested.stage.source.metadata.size
        || (nested.gate && nested.stage.synced_bytes != nested.stage.source.metadata.size)
        || (nested.synced.is_some() && !nested.gate)
        || !crate::mkdir::single_name(&nested.stage.staging_name)
        || !nested
            .stage
            .staging_name
            .as_bytes()
            .starts_with(b".jwm-files-part-")
    {
        return Err(TreeCopyError::StagingChanged);
    }
    let source = DirectoryHandle::open_without_symlinks(&r.plan.root).map_err(io_error)?;
    let parent = pinned_child_dir(
        &source,
        entry.relative.parent().ok_or(TreeCopyError::InvalidName)?,
    )
    .map_err(|_| TreeCopyError::SourceChanged)?;
    if parent.identity() != nested.source_parent
        || crate::tree_copy_resume_manifest::observe_member(&source, &entry.relative)
            .map_err(io_error)?
            != nested.stage.source
    {
        return Err(TreeCopyError::SourceChanged);
    }
    let mut allowed = [nested.stage.staging_name.clone(), OsString::from("item")];
    allowed.sort();
    if names(work)
        .map_err(io_error)?
        .iter()
        .any(|name| !allowed.contains(name))
    {
        return Err(TreeCopyError::StagingChanged);
    }
    let wrapper = child(work, &nested.stage.staging_name).map_err(io_error)?;
    let item = child(work, OsStr::new("item")).map_err(io_error)?;
    if let Some(item) = item {
        if !nested.gate
            || item.metadata.file != nested.stage.payload_identity
            || FileType::from_raw_mode(item.mode) != FileType::RegularFile
            || item.mode & 0o7777 != nested.stage.source.mode & 0o777
            || item.uid != rustix::process::geteuid().as_raw()
            || item.links != 1
            || nested.synced.is_some_and(|proof| proof != item)
        {
            return Err(TreeCopyError::StagingChanged);
        }
    } else if nested.synced.is_some() {
        return Err(TreeCopyError::StagingChanged);
    }
    match wrapper {
        Some(observed) => {
            if observed.metadata.file != nested.stage.staging_identity
                || FileType::from_raw_mode(observed.mode) != FileType::Directory
                || observed.uid != rustix::process::geteuid().as_raw()
                || !matches!(observed.mode & 0o7777, 0o700 | 0o2700)
            {
                return Err(TreeCopyError::StagingChanged);
            }
            let wrapper = directory(work, &nested.stage.staging_name).map_err(io_error)?;
            let children = names(&wrapper).map_err(io_error)?;
            if item.is_some() {
                if !children.is_empty() {
                    return Err(TreeCopyError::StagingChanged);
                }
            } else {
                if children != [OsString::from("payload")] {
                    return Err(TreeCopyError::StagingChanged);
                }
                let payload = child(&wrapper, OsStr::new("payload"))
                    .map_err(io_error)?
                    .ok_or(TreeCopyError::StagingChanged)?;
                if payload.metadata.file != nested.stage.payload_identity
                    || FileType::from_raw_mode(payload.mode) != FileType::RegularFile
                    || payload.uid != rustix::process::geteuid().as_raw()
                    || payload.links != 1
                    || (payload.mode & 0o7777 != 0o600
                        && (!nested.gate
                            || payload.mode & 0o7777 != nested.stage.source.mode & 0o777))
                {
                    return Err(TreeCopyError::StagingChanged);
                }
            }
        }
        None if item.is_some() && nested.synced.is_some() => {}
        None => return Err(TreeCopyError::StagingChanged),
    }
    Ok(())
}

pub(super) fn run(
    context: Context<'_, '_>,
    state: &mut TreeCopyStageCheckpoint,
    progress: &dyn Fn(CopyProgress),
) -> Result<(), TreeCopyError> {
    let c = &context;
    let r = c.r;
    let entry = &r.plan.entries[state.completed as usize];
    let relative_parent = entry.relative.parent().ok_or(TreeCopyError::InvalidName)?;
    let origin =
        pinned_child_dir(c.source, relative_parent).map_err(|_| TreeCopyError::SourceChanged)?;
    let name = entry
        .relative
        .file_name()
        .ok_or(TreeCopyError::InvalidName)?;
    let work_path = r.displayed_target.join(c.stage.name()).join("work");
    let record = RefCell::new(state.clone());
    let attempted = Cell::new(false);
    let save = |next: TreeCopyStageCheckpoint| -> io::Result<()> {
        attempted.set(true);
        c.verify(&next)
            .map_err(|error| io::Error::other(format!("{error:?}")))?;
        checkpoint(r, &next)?;
        c.verify(&next)
            .map_err(|error| io::Error::other(format!("{error:?}")))?;
        *record.borrow_mut() = next;
        Ok(())
    };
    let callbacks = RegularCopyCallbacks {
        progress,
        checkpoint: &|stage: &RegularCopyCheckpoint| {
            let mut next = record.borrow().clone();
            if next
                .member_regular
                .as_ref()
                .is_some_and(|previous| previous.gate || previous.synced.is_some())
            {
                return Err(io::Error::other("nested copy data after publication gate"));
            }
            next.member_regular = Some(Box::new(TreeCopyRegularStage {
                source_parent: origin.identity(),
                stage: stage.clone(),
                gate: false,
                synced: None,
            }));
            save(next)
        },
        before_publish: &|identity| {
            let mut next = record.borrow().clone();
            let nested = next
                .member_regular
                .as_mut()
                .ok_or_else(|| io::Error::other("nested data checkpoint missing"))?;
            if nested.stage.payload_identity != identity
                || nested.stage.synced_bytes != nested.stage.source.metadata.size
                || nested.synced.is_some()
            {
                return Err(io::Error::other("nested publication binding changed"));
            }
            nested.gate = true;
            save(next)
        },
        after_sync: Some(&|output| {
            let mut next = record.borrow().clone();
            let nested = next
                .member_regular
                .as_mut()
                .ok_or_else(|| io::Error::other("nested gate missing"))?;
            if !nested.gate || nested.stage.payload_identity != output.metadata.file {
                return Err(io::Error::other("nested sync binding changed"));
            }
            nested.synced = Some(output);
            save(next)
        }),
    };
    let selection = CopySource {
        parent: &origin,
        displayed_parent: &r.plan.root.join(relative_parent),
        name,
        expected_file: entry.identity,
    };
    let destination = CopyDestination {
        displayed_parent: &work_path,
        name: OsStr::new("item"),
    };
    let saved = state.member_regular.clone();
    let result = match saved.as_ref() {
        Some(nested)
            if child(c.work, OsStr::new("item"))
                .map_err(io_error)?
                .is_some() =>
        {
            verify_linked(c, &record, nested)?;
            None
        }
        Some(nested) if nested.gate => Some(c.work.continue_regular_copy_publication(
            selection,
            destination,
            &nested.stage,
            r.cancel,
            callbacks,
        )),
        // The enclosing tree journal owns the member once its checkpoint is
        // saved. A refusal or cancellation keeps that member available to resume.
        Some(nested) => Some(c.work.resume_restaged_regular_copy(
            selection,
            destination,
            &nested.stage,
            r.cancel,
            callbacks,
        )),
        None => {
            Some(
                c.work
                    .copy_regular_retaining_stage(selection, destination, r.cancel, callbacks),
            )
        }
    };
    if let Some(result) = result {
        let receipt = match result {
            Err(CopyError::StagingUnavailable(_)) if saved.is_none() && !attempted.get() => {
                let receipt = c
                    .work
                    .copy_regular_durable_with_progress(
                        selection,
                        destination,
                        r.cancel,
                        progress,
                        &|_| Ok(()),
                    )
                    .map_err(TreeCopyError::File)?;
                if !matches!(receipt.evidence, DurableCopyEvidence::Synced(_)) {
                    return Err(error("member work publication unconfirmed"));
                }
                state.candidate = Some(receipt.identity);
                r.checkpoint(state)?;
                return Ok(());
            }
            other => other.map_err(TreeCopyError::File)?,
        };
        if !matches!(receipt.evidence, DurableCopyEvidence::Synced(_)) {
            return Err(error("nested member publication unconfirmed"));
        }
    }
    let mut next = record.into_inner();
    c.verify(&next)?;
    let nested = next
        .member_regular
        .as_ref()
        .ok_or(TreeCopyError::StagingChanged)?;
    if nested.synced.is_none() {
        return Err(TreeCopyError::StagingChanged);
    }
    cleanup_wrapper(c.work, nested)?;
    let identity = nested.stage.payload_identity;
    if child(c.work, OsStr::new("item"))
        .map_err(io_error)?
        .map(|entry| entry.metadata.file)
        != Some(identity)
    {
        return Err(TreeCopyError::StagingChanged);
    }
    next.member_regular = None;
    next.candidate = Some(identity);
    c.verify(&next)?;
    r.checkpoint(&next)?;
    c.verify(&next)?;
    *state = next;
    Ok(())
}

fn cleanup_wrapper(
    work: &DirectoryHandle,
    nested: &TreeCopyRegularStage,
) -> Result<(), TreeCopyError> {
    match child(work, &nested.stage.staging_name).map_err(io_error)? {
        None if nested.synced.is_some() => Ok(()),
        Some(observed) if observed.metadata.file == nested.stage.staging_identity => {
            let wrapper = directory(work, &nested.stage.staging_name).map_err(io_error)?;
            if observed.uid != rustix::process::geteuid().as_raw()
                || !matches!(observed.mode & 0o7777, 0o700 | 0o2700)
                || !names(&wrapper).map_err(io_error)?.is_empty()
            {
                return Err(TreeCopyError::StagingChanged);
            }
            if child(work, &nested.stage.staging_name).map_err(io_error)? != Some(observed) {
                return Err(TreeCopyError::StagingChanged);
            }
            fs::unlinkat(&work.fd, &nested.stage.staging_name, AtFlags::REMOVEDIR)
                .map_err(io_error)?;
            work.sync_entries().map_err(io_error)
        }
        _ => Err(TreeCopyError::StagingChanged),
    }
}
fn verify_linked(
    c: &Context<'_, '_>,
    record: &RefCell<TreeCopyStageCheckpoint>,
    saved: &TreeCopyRegularStage,
) -> Result<(), TreeCopyError> {
    if !saved.gate || saved.stage.synced_bytes != saved.stage.source.metadata.size {
        return Err(TreeCopyError::StagingChanged);
    }
    let state = record.borrow().clone();
    c.verify(&state)?;
    let entry = &c.r.plan.entries[state.completed as usize];
    let fd = fs::openat2(
        &c.work.fd,
        "item",
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        fs::ResolveFlags::BENEATH | fs::ResolveFlags::NO_SYMLINKS | fs::ResolveFlags::NO_XDEV,
    )
    .map_err(io_error)?;
    let pin =
        crate::scoped_flock::ScopedFlock::lock(fd, fs::FlockOperation::NonBlockingLockExclusive)
            .map_err(io_error)?;
    let before = NamespaceObservation::from_stat(&fs::fstat(&pin).map_err(io_error)?)
        .ok_or(TreeCopyError::StagingChanged)?;
    if before.metadata.file != saved.stage.payload_identity {
        return Err(TreeCopyError::StagingChanged);
    }
    validate_work_member(c.r, c.source, c.work, entry, before)?;
    fs::fsync(&pin).map_err(io_error)?;
    if let Some(wrapper) = child(c.work, &saved.stage.staging_name).map_err(io_error)? {
        if wrapper.metadata.file != saved.stage.staging_identity {
            return Err(TreeCopyError::StagingChanged);
        }
        directory(c.work, &saved.stage.staging_name)
            .map_err(io_error)?
            .sync_entries()
            .map_err(io_error)?;
    }
    c.work.sync_entries().map_err(io_error)?;
    c.verify(&state)?;
    validate_work_member(c.r, c.source, c.work, entry, before)?;
    if NamespaceObservation::from_stat(&fs::fstat(&pin).map_err(io_error)?) != Some(before) {
        return Err(TreeCopyError::StagingChanged);
    }
    let mut next = state;
    next.member_regular
        .as_mut()
        .ok_or(TreeCopyError::StagingChanged)?
        .synced = Some(before);
    checkpoint(c.r, &next).map_err(io_error)?;
    c.verify(&next)?;
    *record.borrow_mut() = next;
    Ok(())
}
