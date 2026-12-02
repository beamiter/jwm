//! Literal symbolic-link movement. Link bytes are never interpreted as a route.
use super::*;
use crate::copy::Namespace;
use rustix::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SymlinkMoveEvidence {
    pub source: NamespaceObservation,
    pub source_parent: FileIdentity,
    pub destination_parent: FileIdentity,
    pub target: OsString,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SymlinkMoveStage {
    pub evidence: SymlinkMoveEvidence,
    pub wrapper_name: OsString,
    pub wrapper_identity: FileIdentity,
    pub candidate: NamespaceObservation,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SymlinkRetirementEvidence {
    pub transfer: SymlinkMoveEvidence,
    pub held: NamespaceObservation,
    pub output: NamespaceObservation,
    pub hold_parent: FileIdentity,
}
#[derive(Clone, Copy, Debug)]
pub enum SymlinkMoveResume<'a> {
    Publishing(&'a SymlinkMoveStage),
    /// Caller must confirm the exact original durable publication gate.
    PublishingGated(&'a SymlinkMoveStage),
    DestinationSynced {
        evidence: &'a SymlinkMoveEvidence,
        output: NamespaceObservation,
    },
    Held {
        evidence: &'a SymlinkMoveEvidence,
        output: NamespaceObservation,
        hold: RegularMoveHold<'a>,
    },
    Retiring {
        evidence: &'a SymlinkRetirementEvidence,
        hold: RegularMoveHold<'a>,
    },
}
fn changed() -> io::Error {
    io::Error::other("symbolic-link move provenance changed")
}
fn observation(stat: &Stat) -> io::Result<NamespaceObservation> {
    NamespaceObservation::from_stat(stat).ok_or_else(changed)
}
fn link(value: NamespaceObservation) -> bool {
    FileType::from_raw_mode(value.mode) == FileType::Symlink
        && value.links > 0
        && value.metadata.mtime_nanos < 1_000_000_000
        && value.metadata.ctime_nanos < 1_000_000_000
}
impl SymlinkMoveEvidence {
    pub fn validate(&self) -> io::Result<()> {
        if !link(self.source)
            || self.target.is_empty()
            || self.target.len() > 4095
            || self.target.as_bytes().contains(&0)
            || self.source.metadata.size != self.target.len() as u64
            || self.source_parent.device != self.source.metadata.file.device
        {
            return Err(changed());
        }
        Ok(())
    }
}
impl SymlinkMoveStage {
    pub fn validate(&self) -> io::Result<()> {
        self.evidence.validate()?;
        if !crate::mkdir::single_name(&self.wrapper_name)
            || !self
                .wrapper_name
                .as_bytes()
                .starts_with(b".jwm-files-part-")
            || self.wrapper_identity.device != self.evidence.destination_parent.device
            || !link(self.candidate)
            || self.candidate.links != 1
            || self.candidate.metadata.file.device != self.evidence.destination_parent.device
            || self.candidate.metadata.size != self.evidence.target.len() as u64
            || self.candidate.uid != rustix::process::geteuid().as_raw()
        {
            return Err(changed());
        }
        Ok(())
    }
}
impl SymlinkRetirementEvidence {
    pub fn validate(&self) -> io::Result<()> {
        self.transfer.validate()?;
        let mut held = self.held;
        held.metadata.ctime_seconds = self.transfer.source.metadata.ctime_seconds;
        held.metadata.ctime_nanos = self.transfer.source.metadata.ctime_nanos;
        if !link(self.held)
            || held != self.transfer.source
            || !link(self.output)
            || self.output.links != 1
            || self.output.metadata.size != self.transfer.target.len() as u64
            || self.output.uid != rustix::process::geteuid().as_raw()
            || self.output.metadata.file.device != self.transfer.destination_parent.device
            || self.hold_parent.device != self.transfer.source_parent.device
            || self.hold_parent == self.transfer.source_parent
        {
            return Err(changed());
        }
        Ok(())
    }
}
fn pin_link(
    parent: &DirectoryHandle,
    name: &OsStr,
    expected: NamespaceObservation,
    bytes: &OsStr,
) -> io::Result<OwnedFd> {
    let pin = fs::openat2(
        &parent.fd,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        fs::ResolveFlags::BENEATH | fs::ResolveFlags::NO_SYMLINKS | fs::ResolveFlags::NO_XDEV,
    )?;
    verify_link(parent, name, &pin, expected, bytes)?;
    Ok(pin)
}
fn verify_link(
    parent: &DirectoryHandle,
    name: &OsStr,
    pin: &OwnedFd,
    expected: NamespaceObservation,
    bytes: &OsStr,
) -> io::Result<()> {
    if !link(expected)
        || observation(&fs::fstat(pin)?)? != expected
        || observation(&stat(parent, name)?)? != expected
        || fs::readlinkat(pin, "", Vec::new())?.to_bytes() != bytes.as_bytes()
    {
        return Err(changed());
    }
    Ok(())
}
struct Transfer<'a> {
    source: RegularMoveSource<'a>,
    destination: &'a DirectoryHandle,
    displayed_destination: &'a Path,
    destination_name: &'a OsStr,
    strict: bool,
}
impl Transfer<'_> {
    fn routes(&self) -> io::Result<()> {
        regular_resumable::verify_route(
            self.source.parent,
            self.source.displayed_parent,
            self.strict,
        )?;
        regular_resumable::verify_route(self.destination, self.displayed_destination, self.strict)?;
        crate::tree_copy_stage::check_destination_protection(self.destination).map(|_| ())
    }
    fn original(&self, e: &SymlinkMoveEvidence) -> io::Result<OwnedFd> {
        self.routes()?;
        if self.source.identity != e.source.metadata.file
            || self.source.parent.identity() != e.source_parent
            || self.destination.identity() != e.destination_parent
        {
            return Err(changed());
        }
        pin_link(self.source.parent, self.source.name, e.source, &e.target)
    }
    fn output(&self, e: &SymlinkMoveEvidence, output: NamespaceObservation) -> io::Result<OwnedFd> {
        self.routes()?;
        if self.destination.identity() != e.destination_parent {
            return Err(changed());
        }
        pin_link(self.destination, self.destination_name, output, &e.target)
    }
    fn detached(&self) -> io::Result<()> {
        match fs::statat(
            &self.source.parent.fd,
            self.source.name,
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Err(rustix::io::Errno::NOENT) => Ok(()),
            Ok(metadata) if identity(&metadata) != self.source.identity => Ok(()),
            _ => Err(changed()),
        }
    }
    fn retained(&self, reason: io::Error) -> MoveAcrossReceipt {
        MoveAcrossReceipt {
            identity: None,
            outcome: MoveAcrossOutcome::CopiedSourceRetained {
                source: MoveSourceLocation::Original(
                    self.source.displayed_parent.join(self.source.name),
                ),
                reason,
                destination_staging_remains: None,
            },
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub struct SymlinkCopyPhase<'a> {
    pub saved: Option<&'a SymlinkMoveStage>,
    pub publication_gated: bool,
}
#[derive(Debug)]
pub enum SymlinkCopyOutcome {
    Synced {
        output: NamespaceObservation,
    },
    PublicationUnconfirmed {
        identity: FileIdentity,
        reason: io::Error,
    },
}
/// Copy only. The source may be `item` in an intact hold while the output uses
/// the original basename. This function never takes or unlinks a source.
pub fn copy_symlink_resumable_with_receipt(
    source: CopySource<'_>,
    destination: &DirectoryHandle,
    output: CopyDestination<'_>,
    phase: SymlinkCopyPhase<'_>,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
    checkpoint: &dyn Fn(MoveCheckpoint) -> io::Result<()>,
) -> Result<SymlinkCopyOutcome, MoveAcrossError> {
    if !crate::mkdir::single_name(source.name)
        || !crate::mkdir::single_name(output.name)
        || source.name.len() > 255
        || output.name.len() > 255
    {
        return Err(MoveAcrossError::Copy(CopyError::InvalidName));
    }
    let t = Transfer {
        source: RegularMoveSource {
            parent: source.parent,
            displayed_parent: source.displayed_parent,
            name: source.name,
            identity: source.expected_file,
        },
        destination,
        displayed_destination: output.displayed_parent,
        destination_name: output.name,
        strict: true,
    };
    t.routes().map_err(MoveAcrossError::Checkpoint)?;
    cancelled(cancel).map_err(MoveAcrossError::Checkpoint)?;
    let evidence = if let Some(saved) = phase.saved {
        saved.validate().map_err(MoveAcrossError::Checkpoint)?;
        saved.evidence.clone()
    } else {
        match fs::statat(&destination.fd, output.name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) => {}
            Ok(_) => return Err(MoveAcrossError::Copy(CopyError::DestinationExists)),
            Err(error) => return Err(MoveAcrossError::Checkpoint(error.into())),
        }
        let source = observation(
            &stat(t.source.parent, t.source.name).map_err(MoveAcrossError::Checkpoint)?,
        )
        .map_err(MoveAcrossError::Checkpoint)?;
        let pin = fs::openat2(
            &t.source.parent.fd,
            t.source.name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
            fs::ResolveFlags::BENEATH | fs::ResolveFlags::NO_SYMLINKS | fs::ResolveFlags::NO_XDEV,
        )
        .map_err(|error| MoveAcrossError::Checkpoint(error.into()))?;
        let target = fs::readlinkat(&pin, "", Vec::new())
            .map_err(|error| MoveAcrossError::Checkpoint(error.into()))?;
        SymlinkMoveEvidence {
            source,
            source_parent: t.source.parent.identity(),
            destination_parent: destination.identity(),
            target: OsStr::from_bytes(target.to_bytes()).to_owned(),
        }
    };
    evidence.validate().map_err(MoveAcrossError::Checkpoint)?;
    let original = t.original(&evidence).map_err(MoveAcrossError::Checkpoint)?;
    let identity = Cell::new(phase.saved.map(|stage| stage.candidate.metadata.file));
    let observe = |event| {
        if let MoveCheckpoint::SymlinkStaging(stage) = &event {
            identity.set(Some(stage.candidate.metadata.file));
        }
        checkpoint(event)
    };
    let hooks = MoveHooks {
        cancel,
        progress,
        checkpoint: &observe,
    };
    match publish(
        &t,
        &evidence,
        phase.saved,
        &original,
        &hooks,
        phase.publication_gated,
    )? {
        Publication::Synced(output, pin) => {
            verify_link(
                t.source.parent,
                t.source.name,
                &original,
                evidence.source,
                &evidence.target,
            )
            .map_err(MoveAcrossError::Checkpoint)?;
            drop(pin);
            Ok(SymlinkCopyOutcome::Synced { output })
        }
        Publication::Unconfirmed(reason) => Ok(SymlinkCopyOutcome::PublicationUnconfirmed {
            identity: identity
                .get()
                .ok_or_else(|| MoveAcrossError::Checkpoint(changed()))?,
            reason,
        }),
    }
}

pub fn move_symlink_across_mounts_resumable_with_receipt(
    source: RegularMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
    checkpoint: &dyn Fn(MoveCheckpoint) -> io::Result<()>,
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    if source.identity.device != source.parent.identity().device
        || !regular_resumable::distinct_mounts(source.parent, destination)
    {
        return move_symlink_across_mounts_no_replace_checkpointed_with_receipt(
            source,
            destination,
            displayed_destination,
            cancel,
            progress,
            checkpoint,
        );
    }
    let destination_name = source.name;
    execute(
        Transfer {
            destination_name,
            source,
            destination,
            displayed_destination,
            strict: false,
        },
        None,
        &MoveHooks {
            cancel,
            progress,
            checkpoint,
        },
    )
}
pub fn resume_cross_mount_symlink_move_with_receipt(
    source: RegularMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    phase: SymlinkMoveResume<'_>,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
    checkpoint: &dyn Fn(MoveCheckpoint) -> io::Result<()>,
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    let destination_name = source.name;
    execute(
        Transfer {
            destination_name,
            source,
            destination,
            displayed_destination,
            strict: true,
        },
        Some(phase),
        &MoveHooks {
            cancel,
            progress,
            checkpoint,
        },
    )
}
fn execute(
    t: Transfer<'_>,
    phase: Option<SymlinkMoveResume<'_>>,
    hooks: &MoveHooks<'_>,
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    cancelled(hooks.cancel).map_err(MoveAcrossError::Checkpoint)?;
    t.routes().map_err(MoveAcrossError::Checkpoint)?;
    if !crate::mkdir::single_name(t.source.name) {
        return Err(MoveAcrossError::Copy(CopyError::InvalidName));
    }
    match phase {
        Some(SymlinkMoveResume::Held {
            evidence,
            output,
            hold,
        }) => return adopt(t, evidence, output, hold, None, hooks),
        Some(SymlinkMoveResume::Retiring { evidence, hold }) => {
            return adopt(
                t,
                &evidence.transfer,
                evidence.output,
                hold,
                Some(evidence),
                hooks,
            );
        }
        _ => {}
    }
    let (evidence, output, original_pin, target_pin) = match phase {
        Some(SymlinkMoveResume::DestinationSynced { evidence, output }) => {
            evidence.validate().map_err(MoveAcrossError::Checkpoint)?;
            let original = t.original(evidence).map_err(MoveAcrossError::Checkpoint)?;
            let target = t
                .output(evidence, output)
                .map_err(MoveAcrossError::Checkpoint)?;
            (evidence.clone(), output, original, target)
        }
        _ => {
            let saved = match phase {
                Some(
                    SymlinkMoveResume::Publishing(stage)
                    | SymlinkMoveResume::PublishingGated(stage),
                ) => Some(stage),
                _ => None,
            };
            let evidence = if let Some(stage) = saved {
                stage.validate().map_err(MoveAcrossError::Checkpoint)?;
                stage.evidence.clone()
            } else {
                match fs::statat(&t.destination.fd, t.source.name, AtFlags::SYMLINK_NOFOLLOW) {
                    Err(rustix::io::Errno::NOENT) => {}
                    Ok(_) => return Err(MoveAcrossError::Copy(CopyError::DestinationExists)),
                    Err(error) => return Err(MoveAcrossError::Checkpoint(error.into())),
                }
                let source = observation(
                    &stat(t.source.parent, t.source.name).map_err(MoveAcrossError::Checkpoint)?,
                )
                .map_err(MoveAcrossError::Checkpoint)?;
                let pin = fs::openat2(
                    &t.source.parent.fd,
                    t.source.name,
                    OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                    fs::ResolveFlags::BENEATH
                        | fs::ResolveFlags::NO_SYMLINKS
                        | fs::ResolveFlags::NO_XDEV,
                )
                .map_err(|e| MoveAcrossError::Checkpoint(e.into()))?;
                let raw = fs::readlinkat(&pin, "", Vec::new())
                    .map_err(|e| MoveAcrossError::Checkpoint(e.into()))?;
                let target = OsStr::from_bytes(raw.to_bytes()).to_owned();
                SymlinkMoveEvidence {
                    source,
                    source_parent: t.source.parent.identity(),
                    destination_parent: t.destination.identity(),
                    target,
                }
            };
            evidence.validate().map_err(MoveAcrossError::Checkpoint)?;
            let original = t.original(&evidence).map_err(MoveAcrossError::Checkpoint)?;
            let output = match publish(
                &t,
                &evidence,
                saved,
                &original,
                hooks,
                matches!(phase, Some(SymlinkMoveResume::PublishingGated(_))),
            )? {
                Publication::Synced(output, pin) => (output, pin),
                Publication::Unconfirmed(reason) => return Ok(t.retained(reason)),
            };
            (evidence, output.0, original, output.1)
        }
    };
    let leaf = RegularMoveSource {
        parent: t.source.parent,
        displayed_parent: t.source.displayed_parent,
        name: t.source.name,
        identity: t.source.identity,
    };
    let bind = |event| {
        t.routes()?;
        verify_link(
            t.source.parent,
            t.source.name,
            &original_pin,
            evidence.source,
            &evidence.target,
        )?;
        verify_link(
            t.destination,
            t.source.name,
            &target_pin,
            output,
            &evidence.target,
        )?;
        (hooks.checkpoint)(event)?;
        t.routes()?;
        verify_link(
            t.source.parent,
            t.source.name,
            &original_pin,
            evidence.source,
            &evidence.target,
        )?;
        verify_link(
            t.destination,
            t.source.name,
            &target_pin,
            output,
            &evidence.target,
        )
    };
    let mut retired = match Retirement::take_with_route_policy(&leaf, hooks.cancel, &bind, t.strict)
    {
        Ok(retired) => retired,
        Err(error) => return Ok(t.retained(error)),
    };
    let held = observation(
        &stat(&retired.wrapper, OsStr::new("item")).map_err(MoveAcrossError::Checkpoint)?,
    )
    .map_err(MoveAcrossError::Checkpoint)?;
    verify_link(
        &retired.wrapper,
        OsStr::new("item"),
        &original_pin,
        held,
        &evidence.target,
    )
    .map_err(MoveAcrossError::Checkpoint)?;
    retired._adopted_pin = Some(original_pin);
    let result = finish(&t, &evidence, output, &mut retired, None, hooks);
    // Keep the original published inode pinned through source retirement.
    drop(target_pin);
    result
}
fn entries(parent: &DirectoryHandle) -> io::Result<Vec<OsString>> {
    regular_resumable::hold_entries(parent)
}
fn stage_route(t: &Transfer<'_>, namespace: &Namespace<'_>) -> io::Result<()> {
    t.routes()?;
    namespace.verify_name()?;
    let fd = fs::openat2(
        &t.destination.fd,
        namespace.name(),
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        fs::ResolveFlags::BENEATH | fs::ResolveFlags::NO_SYMLINKS | fs::ResolveFlags::NO_XDEV,
    )?;
    if identity(&fs::fstat(&fd)?) != namespace.directory.identity() {
        return Err(changed());
    }
    Ok(())
}

enum Publication {
    Synced(NamespaceObservation, OwnedFd),
    Unconfirmed(io::Error),
}
fn publish(
    t: &Transfer<'_>,
    e: &SymlinkMoveEvidence,
    saved: Option<&SymlinkMoveStage>,
    original: &OwnedFd,
    h: &MoveHooks<'_>,
    gated: bool,
) -> Result<Publication, MoveAcrossError> {
    let mut namespace = match saved {
        Some(stage) => {
            match Namespace::open_retained(
                t.destination,
                &stage.wrapper_name,
                stage.wrapper_identity,
            ) {
                Ok(namespace) => namespace,
                Err(CopyError::Io(error)) if gated && error.kind() == io::ErrorKind::NotFound => {
                    return published_without_stage(t, e, stage, original, h);
                }
                Err(error) => return Err(MoveAcrossError::Copy(error)),
            }
        }
        None => Namespace::create(t.destination).map_err(MoveAcrossError::Copy)?,
    };
    stage_route(t, &namespace).map_err(MoveAcrossError::Checkpoint)?;
    let _lease = crate::scoped_flock::ScopedFlock::lock(
        fs::openat(
            &namespace.directory.fd,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| MoveAcrossError::Checkpoint(e.into()))?,
        fs::FlockOperation::NonBlockingLockExclusive,
    )
    .map_err(MoveAcrossError::Checkpoint)?;
    let stage = if let Some(stage) = saved {
        stage.clone()
    } else {
        fs::symlinkat(&e.target, &namespace.directory.fd, "payload")
            .map_err(|e| MoveAcrossError::Checkpoint(e.into()))?;
        let candidate = observation(
            &stat(&namespace.directory, OsStr::new("payload"))
                .map_err(MoveAcrossError::Checkpoint)?,
        )
        .map_err(MoveAcrossError::Checkpoint)?;
        namespace
            .directory
            .sync_entries()
            .map_err(MoveAcrossError::Checkpoint)?;
        t.destination
            .sync_entries()
            .map_err(MoveAcrossError::Checkpoint)?;
        SymlinkMoveStage {
            evidence: e.clone(),
            wrapper_name: namespace.name().to_owned(),
            wrapper_identity: namespace.directory.identity(),
            candidate,
        }
    };
    stage.validate().map_err(MoveAcrossError::Checkpoint)?;
    // Retain before the first callback which may have committed provenance.
    namespace.retain();
    if saved.is_none() {
        (h.checkpoint)(MoveCheckpoint::SymlinkStaging(Box::new(stage.clone())))
            .map_err(MoveAcrossError::Checkpoint)?;
    }
    let verify_private = || -> io::Result<Option<OwnedFd>> {
        t.routes()?;
        stage_route(t, &namespace)?;
        verify_link(
            t.source.parent,
            t.source.name,
            original,
            e.source,
            &e.target,
        )?;
        match entries(&namespace.directory)?.as_slice() {
            [name] if name == OsStr::new("payload") => Ok(Some(pin_link(
                &namespace.directory,
                OsStr::new("payload"),
                stage.candidate,
                &e.target,
            )?)),
            [] => Ok(None),
            _ => Err(changed()),
        }
    };
    let payload = verify_private().map_err(MoveAcrossError::Checkpoint)?;
    let existing = match fs::statat(
        &t.destination.fd,
        t.destination_name,
        AtFlags::SYMLINK_NOFOLLOW,
    ) {
        Ok(stat) => Some(observation(&stat).map_err(MoveAcrossError::Checkpoint)?),
        Err(rustix::io::Errno::NOENT) => None,
        Err(error) => return Err(MoveAcrossError::Checkpoint(error.into())),
    };
    let existing = if let Some(output) = existing {
        let mut adjusted = output;
        adjusted.metadata.ctime_seconds = stage.candidate.metadata.ctime_seconds;
        adjusted.metadata.ctime_nanos = stage.candidate.metadata.ctime_nanos;
        if !gated || payload.is_some() || adjusted != stage.candidate {
            return Err(MoveAcrossError::Checkpoint(changed()));
        }
        Some((
            output,
            t.output(e, output).map_err(MoveAcrossError::Checkpoint)?,
        ))
    } else {
        if payload.is_none() {
            return Err(MoveAcrossError::Checkpoint(io::Error::other(
                "bound staged link is missing; no replay authority",
            )));
        }
        None
    };
    (h.checkpoint)(MoveCheckpoint::PublicationCandidate {
        name: t.destination_name.to_owned(),
        identity: stage.candidate.metadata.file,
    })
    .map_err(MoveAcrossError::Checkpoint)?;
    cancelled(h.cancel).map_err(MoveAcrossError::Checkpoint)?;
    let output = if let Some((output, pin)) = existing {
        verify_private().map_err(MoveAcrossError::Checkpoint)?;
        verify_link(t.destination, t.destination_name, &pin, output, &e.target)
            .map_err(MoveAcrossError::Checkpoint)?;
        (output, pin)
    } else {
        let pin = payload.ok_or_else(|| MoveAcrossError::Checkpoint(changed()))?;
        if verify_private()
            .map_err(MoveAcrossError::Checkpoint)?
            .is_none()
        {
            return Err(MoveAcrossError::Checkpoint(changed()));
        }
        verify_link(
            &namespace.directory,
            OsStr::new("payload"),
            &pin,
            stage.candidate,
            &e.target,
        )
        .map_err(MoveAcrossError::Checkpoint)?;
        match fs::renameat_with(
            &namespace.directory.fd,
            "payload",
            &t.destination.fd,
            t.destination_name,
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => {}
            Err(rustix::io::Errno::EXIST) => {
                return Err(MoveAcrossError::Copy(CopyError::DestinationExists));
            }
            Err(error) => return Ok(Publication::Unconfirmed(error.into())),
        }
        if let Err(reason) = (h.checkpoint)(MoveCheckpoint::SymlinkPublished) {
            return Ok(Publication::Unconfirmed(reason));
        }
        let result = (|| -> io::Result<NamespaceObservation> {
            let output = observation(&fs::fstat(&pin)?)?;
            let mut adjusted = output;
            adjusted.metadata.ctime_seconds = stage.candidate.metadata.ctime_seconds;
            adjusted.metadata.ctime_nanos = stage.candidate.metadata.ctime_nanos;
            if adjusted != stage.candidate {
                return Err(changed());
            }
            verify_link(t.destination, t.destination_name, &pin, output, &e.target)?;
            Ok(output)
        })();
        match result {
            Ok(output) => (output, pin),
            Err(reason) => return Ok(Publication::Unconfirmed(reason)),
        }
    };
    let confirmed = (|| -> io::Result<()> {
        t.routes()?;
        stage_route(t, &namespace)?;
        if !entries(&namespace.directory)?.is_empty() {
            return Err(changed());
        }
        verify_link(
            t.source.parent,
            t.source.name,
            original,
            e.source,
            &e.target,
        )?;
        verify_link(
            t.destination,
            t.destination_name,
            &output.1,
            output.0,
            &e.target,
        )?;
        namespace.directory.sync_entries()?;
        t.destination.sync_entries()?;
        t.routes()?;
        stage_route(t, &namespace)?;
        verify_link(
            t.source.parent,
            t.source.name,
            original,
            e.source,
            &e.target,
        )?;
        verify_link(
            t.destination,
            t.destination_name,
            &output.1,
            output.0,
            &e.target,
        )?;
        (h.checkpoint)(MoveCheckpoint::SymlinkDestinationSynced {
            name: t.destination_name.to_owned(),
            output: output.0,
        })
    })();
    if let Err(reason) = confirmed {
        return Ok(Publication::Unconfirmed(reason));
    }
    if stage_route(t, &namespace).is_ok()
        && entries(&namespace.directory).is_ok_and(|names| names.is_empty())
        && namespace.remove_empty().is_ok()
    {
        let _ = t.destination.sync_entries();
    }
    Ok(Publication::Synced(output.0, output.1))
}
fn published_without_stage(
    t: &Transfer<'_>,
    e: &SymlinkMoveEvidence,
    stage: &SymlinkMoveStage,
    original: &OwnedFd,
    h: &MoveHooks<'_>,
) -> Result<Publication, MoveAcrossError> {
    stage.validate().map_err(MoveAcrossError::Checkpoint)?;
    let absent = || -> io::Result<()> {
        match fs::statat(
            &t.destination.fd,
            &stage.wrapper_name,
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Err(rustix::io::Errno::NOENT) => Ok(()),
            _ => Err(changed()),
        }
    };
    t.routes().map_err(MoveAcrossError::Checkpoint)?;
    absent().map_err(MoveAcrossError::Checkpoint)?;
    verify_link(
        t.source.parent,
        t.source.name,
        original,
        e.source,
        &e.target,
    )
    .map_err(MoveAcrossError::Checkpoint)?;
    let output =
        observation(&stat(t.destination, t.destination_name).map_err(MoveAcrossError::Checkpoint)?)
            .map_err(MoveAcrossError::Checkpoint)?;
    let mut adjusted = output;
    adjusted.metadata.ctime_seconds = stage.candidate.metadata.ctime_seconds;
    adjusted.metadata.ctime_nanos = stage.candidate.metadata.ctime_nanos;
    if adjusted != stage.candidate {
        return Err(MoveAcrossError::Checkpoint(changed()));
    }
    let pin = t.output(e, output).map_err(MoveAcrossError::Checkpoint)?;
    (h.checkpoint)(MoveCheckpoint::PublicationCandidate {
        name: t.destination_name.to_owned(),
        identity: stage.candidate.metadata.file,
    })
    .map_err(MoveAcrossError::Checkpoint)?;
    let verified = (|| -> io::Result<()> {
        cancelled(h.cancel)?;
        t.routes()?;
        absent()?;
        verify_link(
            t.source.parent,
            t.source.name,
            original,
            e.source,
            &e.target,
        )?;
        verify_link(t.destination, t.destination_name, &pin, output, &e.target)?;
        t.destination.sync_entries()?;
        t.routes()?;
        absent()?;
        verify_link(
            t.source.parent,
            t.source.name,
            original,
            e.source,
            &e.target,
        )?;
        verify_link(t.destination, t.destination_name, &pin, output, &e.target)?;
        (h.checkpoint)(MoveCheckpoint::SymlinkDestinationSynced {
            name: t.destination_name.to_owned(),
            output,
        })
    })();
    match verified {
        Ok(()) => Ok(Publication::Synced(output, pin)),
        Err(reason) => Ok(Publication::Unconfirmed(reason)),
    }
}

fn wrapper(
    t: &Transfer<'_>,
    hold: RegularMoveHold<'_>,
    e: &SymlinkMoveEvidence,
) -> io::Result<(DirectoryHandle, OsString)> {
    t.routes()?;
    e.validate()?;
    if e.source.metadata.file != t.source.identity
        || e.source_parent != t.source.parent.identity()
        || e.destination_parent != t.destination.identity()
        || hold.original_parent != e.source_parent
        || !hold.path.is_absolute()
        || hold
            .path
            .components()
            .any(|part| part == std::path::Component::ParentDir)
        || hold.path.file_name() != Some(OsStr::new("item"))
    {
        return Err(changed());
    }
    let path = hold.path.parent().ok_or_else(changed)?;
    if path.parent() != Some(t.source.displayed_parent) {
        return Err(changed());
    }
    let name = path
        .file_name()
        .filter(|name| {
            crate::mkdir::single_name(name)
                && name.as_bytes().starts_with(b".jwm-files-move-")
                && name.as_bytes().len() > b".jwm-files-move-".len()
        })
        .ok_or_else(changed)?;
    let directory = DirectoryHandle::from_directory_fd(fs::openat2(
        &t.source.parent.fd,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        fs::ResolveFlags::BENEATH | fs::ResolveFlags::NO_SYMLINKS | fs::ResolveFlags::NO_XDEV,
    )?)?;
    if directory.identity() != hold.hold_parent
        || !regular_resumable::private_hold(&fs::fstat(&directory.fd)?)
    {
        return Err(changed());
    }
    Ok((directory, name.to_owned()))
}
fn hold_route(t: &Transfer<'_>, r: &Retirement<'_>, present: bool) -> io::Result<()> {
    t.routes()?;
    t.detached()?;
    if identity(&stat(t.source.parent, &r.name)?) != r.wrapper.identity()
        || !regular_resumable::private_hold(&fs::fstat(&r.wrapper.fd)?)
    {
        return Err(changed());
    }
    let route = fs::openat2(
        &t.source.parent.fd,
        &r.name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        fs::ResolveFlags::BENEATH | fs::ResolveFlags::NO_SYMLINKS | fs::ResolveFlags::NO_XDEV,
    )?;
    if identity(&fs::fstat(&route)?) != r.wrapper.identity() {
        return Err(changed());
    }
    let names = entries(&r.wrapper)?;
    if if present {
        names != [OsString::from("item")]
    } else {
        !names.is_empty()
    } {
        return Err(changed());
    }
    Ok(())
}
fn adopt(
    t: Transfer<'_>,
    e: &SymlinkMoveEvidence,
    output: NamespaceObservation,
    hold: RegularMoveHold<'_>,
    pending: Option<&SymlinkRetirementEvidence>,
    h: &MoveHooks<'_>,
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    let result = (|| -> io::Result<Retirement<'_>> {
        if let Some(p) = pending {
            p.validate()?;
            if p.transfer != *e || p.output != output || p.hold_parent != hold.hold_parent {
                return Err(changed());
            }
        }
        let (wrapper, name) = wrapper(&t, hold, e)?;
        let mut r = Retirement {
            parent: t.source.parent,
            wrapper,
            name,
            original: t.source.name,
            expected: t.source.identity,
            taken: Some(t.source.identity),
            contains_item: false,
            preserve_adopted: true,
            _adopted_pin: None,
            modified: false,
            path: hold.path.to_owned(),
        };
        let names = entries(&r.wrapper)?;
        if names.is_empty() && pending.is_none() {
            if hold.deletion_started {
                return Err(changed());
            }
            let original = t.original(e)?;
            let out = t.output(e, output)?;
            r.sync_namespace(SourceSyncPhase::Held)?;
            (h.checkpoint)(MoveCheckpoint::RetirementBound {
                path: hold.path.to_owned(),
                identity: e.source.metadata.file,
                original_parent: hold.original_parent,
                hold_parent: hold.hold_parent,
            })?;
            cancelled(h.cancel)?;
            t.routes()?;
            verify_link(
                t.source.parent,
                t.source.name,
                &original,
                e.source,
                &e.target,
            )?;
            verify_link(t.destination, t.source.name, &out, output, &e.target)?;
            if identity(&stat(t.source.parent, &r.name)?) != hold.hold_parent
                || !regular_resumable::private_hold(&fs::fstat(&r.wrapper.fd)?)
                || !entries(&r.wrapper)?.is_empty()
            {
                return Err(changed());
            }
            fs::renameat_with(
                &t.source.parent.fd,
                t.source.name,
                &r.wrapper.fd,
                "item",
                RenameFlags::NOREPLACE,
            )?;
            r._adopted_pin = Some(original);
            r.contains_item = true;
        } else if names == [OsString::from("item")] {
            r.contains_item = true;
        } else if !(names.is_empty() && pending.is_some() && hold.deletion_started) {
            return Err(changed());
        }
        t.detached()?;
        t.output(e, output)?;
        if r.contains_item {
            let held = observation(&stat(&r.wrapper, OsStr::new("item"))?)?;
            let mut normalized = held;
            normalized.metadata.ctime_seconds = e.source.metadata.ctime_seconds;
            normalized.metadata.ctime_nanos = e.source.metadata.ctime_nanos;
            if normalized != e.source || pending.is_some_and(|p| p.held != held) {
                return Err(changed());
            }
            r._adopted_pin = Some(pin_link(&r.wrapper, OsStr::new("item"), held, &e.target)?);
        }
        hold_route(&t, &r, r.contains_item)?;
        Ok(r)
    })();
    let mut retired = result.map_err(MoveAcrossError::Checkpoint)?;
    finish(&t, e, output, &mut retired, pending, h)
}
fn finish(
    t: &Transfer<'_>,
    e: &SymlinkMoveEvidence,
    output: NamespaceObservation,
    r: &mut Retirement<'_>,
    expected: Option<&SymlinkRetirementEvidence>,
    h: &MoveHooks<'_>,
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    let result = (|| -> io::Result<()> {
        r.sync_namespace(SourceSyncPhase::Held)?;
        hold_route(t, r, r.contains_item)?;
        let target = t.output(e, output)?;
        let evidence = if r.contains_item {
            let held = observation(&stat(&r.wrapper, OsStr::new("item"))?)?;
            let mut adjusted = held;
            adjusted.metadata.ctime_seconds = e.source.metadata.ctime_seconds;
            adjusted.metadata.ctime_nanos = e.source.metadata.ctime_nanos;
            if adjusted != e.source {
                return Err(changed());
            }
            r._adopted_pin = Some(pin_link(&r.wrapper, OsStr::new("item"), held, &e.target)?);
            SymlinkRetirementEvidence {
                transfer: e.clone(),
                held,
                output,
                hold_parent: r.wrapper.identity(),
            }
        } else {
            expected.cloned().ok_or_else(changed)?
        };
        evidence.validate()?;
        if expected.is_some_and(|old| old != &evidence) {
            return Err(changed());
        }

        r.preserve_adopted = true;
        (h.checkpoint)(MoveCheckpoint::SymlinkRetirementPrepared(evidence.clone()))?;
        (h.progress)(CopyProgress::Retiring);
        cancelled(h.cancel)?;
        hold_route(t, r, r.contains_item)?;
        (h.checkpoint)(MoveCheckpoint::SourceDeleteStarted)?;
        cancelled(h.cancel)?;
        hold_route(t, r, r.contains_item)?;
        verify_link(t.destination, t.source.name, &target, output, &e.target)?;
        if r.contains_item {
            let pin = r._adopted_pin.as_ref().ok_or_else(changed)?;
            verify_link(
                &r.wrapper,
                OsStr::new("item"),
                pin,
                evidence.held,
                &e.target,
            )?;
            fs::unlinkat(&r.wrapper.fd, "item", AtFlags::empty())?;
            r.contains_item = false;
            r.modified = true;
            (h.checkpoint)(MoveCheckpoint::SymlinkRetirementUnlinked)?;
        }
        r.sync_namespace(SourceSyncPhase::Retired)?;
        hold_route(t, r, false)?;
        verify_link(t.destination, t.source.name, &target, output, &e.target)?;
        (h.checkpoint)(MoveCheckpoint::SymlinkRetirementSynced)?;
        hold_route(t, r, false)?;
        verify_link(t.destination, t.source.name, &target, output, &e.target)?;
        (h.checkpoint)(MoveCheckpoint::SymlinkSourceRetired)
    })();
    if let Err(reason) = result {
        let outcome = if r.contains_item {
            r.retained(reason, None)
        } else {
            MoveAcrossOutcome::SourceSyncUnconfirmed {
                reason,
                destination_staging_remains: None,
            }
        };
        return Ok(MoveAcrossReceipt {
            identity: None,
            outcome,
        });
    }
    r.preserve_adopted = false;
    Ok(MoveAcrossReceipt {
        identity: Some(output.metadata.file),
        outcome: MoveAcrossOutcome::Moved,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs as files,
        os::unix::fs::{DirBuilderExt, MetadataExt, symlink},
        sync::atomic::{AtomicU64, Ordering},
    };
    struct Fixture {
        source_path: PathBuf,
        target_path: PathBuf,
        source: DirectoryHandle,
        target: DirectoryHandle,
        identity: FileIdentity,
        raw: OsString,
    }
    impl Fixture {
        fn new(raw: &OsStr) -> Option<Self> {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let name = format!(
                "jwm-link-move-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let source_path = std::env::temp_dir().join(&name);
            let target_path = Path::new("/dev/shm").join(&name);
            files::DirBuilder::new()
                .mode(0o700)
                .create(&source_path)
                .unwrap();
            if files::DirBuilder::new()
                .mode(0o700)
                .create(&target_path)
                .is_err()
            {
                files::remove_dir_all(source_path).unwrap();
                return None;
            }
            let source = DirectoryHandle::open_without_symlinks(&source_path).unwrap();
            let target = DirectoryHandle::open_without_symlinks(&target_path).unwrap();
            if !regular_resumable::distinct_mounts(&source, &target) {
                let _ = files::remove_dir_all(&source_path);
                let _ = files::remove_dir_all(&target_path);
                return None;
            }
            symlink(raw, source_path.join("input")).unwrap();
            let info = files::symlink_metadata(source_path.join("input")).unwrap();
            Some(Self {
                source_path,
                target_path,
                source,
                target,
                identity: FileIdentity {
                    device: info.dev(),
                    inode: info.ino(),
                },
                raw: raw.to_owned(),
            })
        }
        fn selection(&self) -> RegularMoveSource<'_> {
            RegularMoveSource {
                parent: &self.source,
                displayed_parent: &self.source_path,
                name: OsStr::new("input"),
                identity: self.identity,
            }
        }
        fn verify(&self) {
            assert_eq!(
                files::read_link(self.target_path.join("input"))
                    .unwrap()
                    .as_os_str(),
                self.raw
            );
            assert!(files::symlink_metadata(self.source_path.join("input")).is_err());
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = files::remove_dir_all(&self.source_path);
            let _ = files::remove_dir_all(&self.target_path);
        }
    }
    #[test]
    fn bound_symlink_stage_published_syscall_and_unlink_cuts_resume_without_following_raw_bytes() {
        for cut in 0..3 {
            let Some(f) = Fixture::new(OsStr::from_bytes(b"../missing-\x80")) else {
                eprintln!("distinct mount unavailable");
                return;
            };
            let stage = RefCell::new(None);
            let pending = RefCell::new(None);
            let hold = RefCell::new(None);
            let first = move_symlink_across_mounts_resumable_with_receipt(
                f.selection(),
                &f.target,
                &f.target_path,
                &Cancellation::default(),
                &|_| {},
                &|event| {
                    match event {
                        MoveCheckpoint::SymlinkStaging(saved) => {
                            *stage.borrow_mut() = Some(*saved);
                            if cut == 0 {
                                return Err(io::Error::other("stopped at durable stage"));
                            }
                        }
                        MoveCheckpoint::SymlinkPublished if cut == 1 => {
                            return Err(io::Error::other("stopped after actual publication"));
                        }
                        MoveCheckpoint::RetirementBound { path, .. } => {
                            *hold.borrow_mut() = Some(path);
                        }
                        MoveCheckpoint::SymlinkRetirementPrepared(proof) => {
                            *pending.borrow_mut() = Some(proof);
                        }
                        MoveCheckpoint::SymlinkRetirementUnlinked if cut == 2 => {
                            return Err(io::Error::other("stopped after actual unlink"));
                        }
                        _ => {}
                    }
                    Ok(())
                },
            );
            assert!(first.is_err() || first.unwrap().identity.is_none());
            let stage = stage.into_inner().unwrap();
            let pending = pending.into_inner();
            let hold = hold.into_inner();
            let phase = if cut < 2 {
                if cut == 1 {
                    SymlinkMoveResume::PublishingGated(&stage)
                } else {
                    SymlinkMoveResume::Publishing(&stage)
                }
            } else {
                let evidence = pending.as_ref().unwrap();
                SymlinkMoveResume::Retiring {
                    evidence,
                    hold: RegularMoveHold {
                        path: hold.as_ref().unwrap(),
                        original_parent: evidence.transfer.source_parent,
                        hold_parent: evidence.hold_parent,
                        deletion_started: true,
                    },
                }
            };
            let receipt = resume_cross_mount_symlink_move_with_receipt(
                f.selection(),
                &f.target,
                &f.target_path,
                phase,
                &Cancellation::default(),
                &|_| {},
                &|_| Ok(()),
            )
            .unwrap();
            assert!(matches!(receipt.outcome, MoveAcrossOutcome::Moved));
            assert_eq!(receipt.identity, Some(stage.candidate.metadata.file));
            f.verify();
        }
    }
    #[test]
    fn additional_source_hardlink_is_preserved_and_stage_loss_never_recreates_a_candidate() {
        let Some(f) = Fixture::new(OsStr::new("/missing/absolute-target")) else {
            eprintln!("distinct mount unavailable");
            return;
        };
        files::hard_link(f.source_path.join("input"), f.source_path.join("alias")).unwrap();
        let receipt = move_symlink_across_mounts_resumable_with_receipt(
            f.selection(),
            &f.target,
            &f.target_path,
            &Cancellation::default(),
            &|_| {},
            &|_| Ok(()),
        )
        .unwrap();
        assert!(matches!(receipt.outcome, MoveAcrossOutcome::Moved));
        f.verify();
        assert_eq!(
            files::read_link(f.source_path.join("alias"))
                .unwrap()
                .as_os_str(),
            f.raw
        );
        let Some(other) = Fixture::new(OsStr::new("../dangling")) else {
            return;
        };
        let saved = RefCell::new(None);
        assert!(
            move_symlink_across_mounts_resumable_with_receipt(
                other.selection(),
                &other.target,
                &other.target_path,
                &Cancellation::default(),
                &|_| {},
                &|event| {
                    if let MoveCheckpoint::SymlinkStaging(stage) = event {
                        *saved.borrow_mut() = Some(*stage);
                        return Err(io::Error::other("stopped durable stage"));
                    }
                    Ok(())
                }
            )
            .is_err()
        );
        let saved = saved.into_inner().unwrap();
        let wrapper = other.target_path.join(&saved.wrapper_name);
        files::remove_file(wrapper.join("payload")).unwrap();
        files::remove_dir(&wrapper).unwrap();
        assert!(
            resume_cross_mount_symlink_move_with_receipt(
                other.selection(),
                &other.target,
                &other.target_path,
                SymlinkMoveResume::Publishing(&saved),
                &Cancellation::default(),
                &|_| {},
                &|_| panic!("no new candidate epoch authorized")
            )
            .is_err()
        );
        assert!(files::symlink_metadata(other.target_path.join("input")).is_err());
        assert!(files::symlink_metadata(other.source_path.join("input")).is_ok());
    }
    #[test]
    fn already_published_link_without_wrapper_needs_original_gate_and_new_sync_receipt() {
        let Some(f) = Fixture::new(OsStr::from_bytes(b"../missing-\x80")) else {
            return;
        };
        let saved = RefCell::new(None);
        move_symlink_across_mounts_resumable_with_receipt(
            f.selection(),
            &f.target,
            &f.target_path,
            &Cancellation::default(),
            &|_| {},
            &|event| {
                match event {
                    MoveCheckpoint::SymlinkStaging(stage) => *saved.borrow_mut() = Some(*stage),
                    MoveCheckpoint::SymlinkPublished => {
                        return Err(io::Error::other("publication-before-sync cut"));
                    }
                    _ => {}
                }
                Ok(())
            },
        )
        .unwrap();
        let saved = saved.into_inner().unwrap();
        let path = f.target_path.join(&saved.wrapper_name);
        files::remove_dir(&path).unwrap();
        assert!(
            resume_cross_mount_symlink_move_with_receipt(
                f.selection(),
                &f.target,
                &f.target_path,
                SymlinkMoveResume::Publishing(&saved),
                &Cancellation::default(),
                &|_| {},
                &|_| panic!("stage alone cannot adopt published output")
            )
            .is_err()
        );
        assert!(files::symlink_metadata(f.source_path.join("input")).is_ok());
        let synced = Cell::new(false);
        let receipt = resume_cross_mount_symlink_move_with_receipt(
            f.selection(),
            &f.target,
            &f.target_path,
            SymlinkMoveResume::PublishingGated(&saved),
            &Cancellation::default(),
            &|_| {},
            &|event| {
                if matches!(event, MoveCheckpoint::SymlinkDestinationSynced { .. }) {
                    synced.set(true);
                }
                Ok(())
            },
        )
        .unwrap();
        assert!(synced.get());
        assert!(matches!(receipt.outcome, MoveAcrossOutcome::Moved));
        f.verify();
        assert!(!path.exists());
    }
}
