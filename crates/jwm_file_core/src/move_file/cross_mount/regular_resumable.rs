//! Named-stage continuation for an explicitly journaled regular-file move.
use super::*;
use crate::{DurableCopyEvidence, RegularCopyCallbacks, RegularCopyCheckpoint};

#[derive(Clone, Copy, Debug)]
pub struct RegularMoveHold<'a> {
    pub path: &'a Path,
    pub original_parent: FileIdentity,
    pub hold_parent: FileIdentity,
    pub deletion_started: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RegularRetirementEvidence {
    pub source: NamespaceObservation,
    pub held: NamespaceObservation,
    pub output: NamespaceObservation,
    pub original_parent: FileIdentity,
    pub hold_parent: FileIdentity,
    pub destination_parent: FileIdentity,
    pub content: [u8; 32],
}
impl RegularRetirementEvidence {
    pub fn validate(&self) -> io::Result<()> {
        if [self.source, self.held, self.output].iter().any(|value| {
            value.metadata.mtime_nanos >= 1_000_000_000
                || value.metadata.ctime_nanos >= 1_000_000_000
        }) {
            return Err(io::Error::other("invalid regular retirement timestamp"));
        }
        let mut held = self.held;
        held.metadata.ctime_seconds = self.source.metadata.ctime_seconds;
        held.metadata.ctime_nanos = self.source.metadata.ctime_nanos;
        if held != self.source
            || FileType::from_raw_mode(self.source.mode) != FileType::RegularFile
            || FileType::from_raw_mode(self.output.mode) != FileType::RegularFile
            || self.source.links == 0
            || self.output.links != 1
            || self.output.uid != rustix::process::geteuid().as_raw()
            || self.output.mode & 0o7777 != self.source.mode & 0o777
            || self.output.metadata.size != self.source.metadata.size
            || self.original_parent.device != self.source.metadata.file.device
            || self.hold_parent.device != self.source.metadata.file.device
            || self.destination_parent.device != self.output.metadata.file.device
            || self.original_parent == self.hold_parent
        {
            return Err(io::Error::other("regular retirement evidence changed"));
        }
        Ok(())
    }
}
#[derive(Clone, Copy, Debug)]
pub enum RegularMoveResume<'a> {
    Restage {
        source: NamespaceObservation,
    },
    CopyingRestaged(&'a RegularCopyCheckpoint),
    Retiring {
        hold: RegularMoveHold<'a>,
        evidence: &'a RegularRetirementEvidence,
    },
    Held {
        source: NamespaceObservation,
        output: NamespaceObservation,
        hold: RegularMoveHold<'a>,
    },
    Copying(&'a RegularCopyCheckpoint),
    Publishing(&'a RegularCopyCheckpoint),
    DestinationSynced {
        source: NamespaceObservation,
        output: NamespaceObservation,
    },
}

pub(super) fn verify_route(parent: &DirectoryHandle, path: &Path, strict: bool) -> io::Result<()> {
    if strict {
        if !path.is_absolute() {
            return Err(io::Error::other("move parent must be absolute"));
        }
        if DirectoryHandle::open_without_symlinks(path)?.identity() != parent.identity() {
            return Err(io::Error::other("move parent changed"));
        }
        Ok(())
    } else {
        verify_parent(parent, path).map_err(|error| io::Error::other(format!("{error:?}")))
    }
}

pub(super) fn distinct_mounts(source: &DirectoryHandle, destination: &DirectoryHandle) -> bool {
    if source.identity().device != destination.identity().device {
        return true;
    }
    let mount = |parent: &DirectoryHandle| {
        let stat = fs::statx(&parent.fd, "", AtFlags::EMPTY_PATH, fs::StatxFlags::MNT_ID).ok()?;
        (stat.stx_mask & fs::StatxFlags::MNT_ID.bits() != 0).then_some(stat.stx_mnt_id)
    };
    matches!((mount(source),mount(destination)), (Some(a),Some(b)) if a != b)
}

pub fn move_regular_across_mounts_resumable_with_receipt(
    source: RegularMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
    checkpoint: &dyn Fn(MoveCheckpoint) -> io::Result<()>,
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    if source.identity.device != source.parent.identity().device
        || !distinct_mounts(source.parent, destination)
    {
        return move_regular_across_mounts_no_replace_checkpointed_with_receipt(
            source,
            destination,
            displayed_destination,
            cancel,
            progress,
            checkpoint,
        );
    }
    execute(
        source,
        destination,
        displayed_destination,
        None,
        &MoveHooks {
            cancel,
            progress,
            checkpoint,
        },
    )
}

pub fn resume_cross_mount_regular_move_with_receipt(
    source: RegularMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    phase: RegularMoveResume<'_>,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
    checkpoint: &dyn Fn(MoveCheckpoint) -> io::Result<()>,
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    execute(
        source,
        destination,
        displayed_destination,
        Some(phase),
        &MoveHooks {
            cancel,
            progress,
            checkpoint,
        },
    )
}

struct Transfer<'a> {
    source: RegularMoveSource<'a>,
    destination: &'a DirectoryHandle,
    displayed_destination: &'a Path,
    strict: bool,
}
impl Transfer<'_> {
    fn routes(&self) -> io::Result<()> {
        verify_route(
            self.source.parent,
            self.source.displayed_parent,
            self.strict,
        )?;
        verify_route(self.destination, self.displayed_destination, self.strict)?;
        crate::tree_copy_stage::check_destination_protection(self.destination).map(|_| ())
    }
    fn source_observation(&self) -> io::Result<NamespaceObservation> {
        self.routes()?;
        let current = stat(self.source.parent, self.source.name)?;
        let observed = NamespaceObservation::from_stat(&current)
            .ok_or_else(|| io::Error::other("source metadata unavailable"))?;
        if observed.metadata.file != self.source.identity
            || FileType::from_raw_mode(observed.mode) != FileType::RegularFile
        {
            return Err(io::Error::other("move source changed"));
        }
        Ok(observed)
    }
    fn output_observation(&self) -> io::Result<NamespaceObservation> {
        self.routes()?;
        let observed = NamespaceObservation::from_stat(&stat(self.destination, self.source.name)?)
            .ok_or_else(|| io::Error::other("destination metadata unavailable"))?;
        crate::tree_copy_stage::check_destination_protection(self.destination)?
            .require_confined_tree(crate::tree_copy_stage::confined_output(
                observed,
                std::iter::empty(),
            ))?;
        Ok(observed)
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

fn execute(
    source: RegularMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    phase: Option<RegularMoveResume<'_>>,
    hooks: &MoveHooks<'_>,
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    if !crate::mkdir::single_name(source.name) {
        return Err(MoveAcrossError::Copy(CopyError::InvalidName));
    }
    let transfer = Transfer {
        source,
        destination,
        displayed_destination,
        strict: phase.is_some(),
    };
    cancelled(hooks.cancel).map_err(MoveAcrossError::Checkpoint)?;
    if let Some(RegularMoveResume::Retiring { hold, evidence }) = phase {
        return continue_pending(transfer, hold, evidence, hooks);
    }
    if let Some(RegularMoveResume::Held {
        source,
        output,
        hold,
    }) = phase
    {
        return continue_held(transfer, source, output, hold, hooks);
    }
    let witness = transfer
        .source_observation()
        .map_err(MoveAcrossError::Checkpoint)?;
    let expected_source = match phase {
        Some(
            RegularMoveResume::Copying(saved)
            | RegularMoveResume::Publishing(saved)
            | RegularMoveResume::CopyingRestaged(saved),
        ) => saved.source,
        Some(
            RegularMoveResume::DestinationSynced { source, .. }
            | RegularMoveResume::Restage { source },
        ) => source,
        Some(RegularMoveResume::Held { .. } | RegularMoveResume::Retiring { .. }) => unreachable!(),
        None => witness,
    };
    if witness != expected_source {
        return Err(MoveAcrossError::Copy(CopyError::SourceChanged));
    }
    let synced = RefCell::new(None);
    let output = if let Some(RegularMoveResume::DestinationSynced { output, .. }) = phase {
        if transfer
            .output_observation()
            .map_err(MoveAcrossError::Checkpoint)?
            != output
        {
            return Ok(transfer.retained(io::Error::other("saved move destination changed")));
        }
        output
    } else {
        let staging_attempted = Cell::new(false);
        let callbacks = RegularCopyCallbacks {
            progress: hooks.progress,
            checkpoint: &|stage| {
                staging_attempted.set(true);
                (hooks.checkpoint)(MoveCheckpoint::RegularStaging {
                    original_parent: transfer.source.parent.identity(),
                    stage: stage.clone(),
                })
            },
            before_publish: &|identity| {
                transfer.routes()?;
                if transfer.source_observation()? != expected_source {
                    return Err(io::Error::other("move source changed before publication"));
                }
                (hooks.checkpoint)(MoveCheckpoint::PublicationCandidate {
                    name: transfer.source.name.to_owned(),
                    identity,
                })
            },
            after_sync: Some(&|output| {
                transfer.routes()?;
                (hooks.checkpoint)(MoveCheckpoint::RegularDestinationSynced {
                    name: transfer.source.name.to_owned(),
                    output,
                })?;
                *synced.borrow_mut() = Some(output);
                Ok(())
            }),
        };
        let selection = CopySource {
            parent: transfer.source.parent,
            displayed_parent: transfer.source.displayed_parent,
            name: transfer.source.name,
            expected_file: transfer.source.identity,
        };
        let target = CopyDestination {
            displayed_parent: displayed_destination,
            name: transfer.source.name,
        };
        let copy = match phase {
            None => destination.copy_regular_resumable(selection, target, hooks.cancel, callbacks),
            Some(RegularMoveResume::Restage { .. }) => {
                destination.restage_regular_copy(selection, target, hooks.cancel, callbacks)
            }
            Some(RegularMoveResume::CopyingRestaged(saved)) => destination
                .resume_restaged_regular_copy(selection, target, saved, hooks.cancel, callbacks),
            Some(RegularMoveResume::Copying(saved)) => {
                destination.resume_regular_copy(selection, target, saved, hooks.cancel, callbacks)
            }
            Some(RegularMoveResume::Publishing(saved)) => destination
                .continue_regular_copy_publication(
                    selection,
                    target,
                    saved,
                    hooks.cancel,
                    callbacks,
                ),
            Some(
                RegularMoveResume::DestinationSynced { .. }
                | RegularMoveResume::Held { .. }
                | RegularMoveResume::Retiring { .. },
            ) => {
                unreachable!()
            }
        };
        let copy = match copy {
            Err(CopyError::StagingUnavailable(_))
                if phase.is_none() && !staging_attempted.get() =>
            {
                return move_regular_across_mounts_no_replace_checkpointed_with_receipt(
                    transfer.source,
                    destination,
                    displayed_destination,
                    hooks.cancel,
                    hooks.progress,
                    hooks.checkpoint,
                );
            }
            other => other.map_err(MoveAcrossError::Copy)?,
        };
        match copy.evidence {
            DurableCopyEvidence::Synced(_) => match *synced.borrow() {
                Some(output) => output,
                None => {
                    return Ok(transfer.retained(io::Error::other(
                        "durable move destination witness unavailable",
                    )));
                }
            },
            DurableCopyEvidence::PublishedUnconfirmed(error)
            | DurableCopyEvidence::PublicationUnconfirmed(error) => {
                return Ok(transfer.retained(error));
            }
        }
    };
    retire(transfer, expected_source, output, hooks)
}

fn original_source_detached(transfer: &Transfer<'_>) -> io::Result<()> {
    match fs::statat(
        &transfer.source.parent.fd,
        transfer.source.name,
        AtFlags::SYMLINK_NOFOLLOW,
    ) {
        Err(rustix::io::Errno::NOENT) => Ok(()),
        Ok(info) if identity(&info) == transfer.source.identity => Err(io::Error::other(
            "original move source still names the held inode",
        )),
        Ok(_) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn private_hold(info: &Stat) -> bool {
    info.st_uid == rustix::process::geteuid().as_raw()
        && matches!(info.st_mode & 0o7777, 0o700 | 0o2700)
}

fn verify_retirement_route(transfer: &Transfer<'_>, retired: &Retirement<'_>) -> io::Result<()> {
    transfer.routes()?;
    let held = fs::fstat(&retired.wrapper.fd)?;
    let named = stat(transfer.source.parent, &retired.name)?;
    if identity(&held) != retired.wrapper.identity()
        || identity(&named) != retired.wrapper.identity()
        || FileType::from_raw_mode(named.st_mode) != FileType::Directory
        || !private_hold(&held)
    {
        return Err(io::Error::other("bound move hold changed"));
    }
    if retired.preserve_adopted {
        original_source_detached(transfer)?;
        if hold_entries(&retired.wrapper)? != [OsString::from("item")] {
            return Err(io::Error::other("bound hold contents changed"));
        }
    }
    Ok(())
}

pub(super) fn hold_entries(wrapper: &DirectoryHandle) -> io::Result<Vec<OsString>> {
    use std::os::unix::ffi::OsStrExt;
    let fd = fs::openat(
        &wrapper.fd,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let mut entries = Vec::new();
    for entry in fs::Dir::read_from(&fd)? {
        let entry = entry?;
        if !matches!(entry.file_name().to_bytes(), b"." | b"..") {
            entries.push(OsStr::from_bytes(entry.file_name().to_bytes()).to_owned());
        }
    }
    Ok(entries)
}

fn continue_held(
    transfer: Transfer<'_>,
    source: NamespaceObservation,
    output: NamespaceObservation,
    hold: RegularMoveHold<'_>,
    hooks: &MoveHooks<'_>,
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    let work = || -> io::Result<Retirement<'_>> {
        use std::os::unix::ffi::OsStrExt;
        transfer.routes()?;
        if !hold.path.is_absolute()
            || hold
                .path
                .components()
                .any(|part| part == std::path::Component::ParentDir)
            || hold.path.file_name() != Some(OsStr::new("item"))
            || hold.original_parent != transfer.source.parent.identity()
            || source.metadata.file != transfer.source.identity
            || FileType::from_raw_mode(source.mode) != FileType::RegularFile
            || FileType::from_raw_mode(output.mode) != FileType::RegularFile
            || output.mode & 0o7777 != source.mode & 0o777
            || transfer.output_observation()? != output
        {
            return Err(io::Error::other("bound regular move evidence changed"));
        }
        let wrapper_path = hold.path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        if wrapper_path.parent() != Some(transfer.source.displayed_parent) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let name = wrapper_path
            .file_name()
            .filter(|name| {
                crate::mkdir::single_name(name)
                    && name.as_bytes().starts_with(b".jwm-files-move-")
                    && name.as_bytes().len() > b".jwm-files-move-".len()
            })
            .ok_or(io::ErrorKind::InvalidInput)?;
        let wrapper = DirectoryHandle::from_directory_fd(fs::openat2(
            &transfer.source.parent.fd,
            name,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
            fs::ResolveFlags::BENEATH | fs::ResolveFlags::NO_SYMLINKS | fs::ResolveFlags::NO_XDEV,
        )?)?;
        if wrapper.identity() != hold.hold_parent {
            return Err(io::Error::other("bound hold identity changed"));
        }
        let entries = hold_entries(&wrapper)?;
        let mut retired = Retirement {
            parent: transfer.source.parent,
            wrapper,
            name: name.to_owned(),
            original: transfer.source.name,
            expected: source.metadata.file,
            taken: None,
            contains_item: false,
            preserve_adopted: true,
            _adopted_pin: None,
            modified: false,
            path: hold.path.to_owned(),
        };
        let wrapper_stat = fs::fstat(&retired.wrapper.fd)?;
        if !private_hold(&wrapper_stat) {
            return Err(io::Error::other("bound hold is not private and owned"));
        }
        if entries.is_empty() {
            if hold.deletion_started || transfer.source_observation()? != source {
                return Err(io::Error::other(
                    "empty hold is not a proven untaken source",
                ));
            }
            retired.sync_namespace(SourceSyncPhase::Held)?;
            (hooks.checkpoint)(MoveCheckpoint::RetirementBound {
                path: hold.path.to_owned(),
                identity: source.metadata.file,
                original_parent: hold.original_parent,
                hold_parent: hold.hold_parent,
            })?;
            transfer.routes()?;
            if transfer.source_observation()? != source
                || transfer.output_observation()? != output
                || !hold_entries(&retired.wrapper)?.is_empty()
                || identity(&stat(transfer.source.parent, &retired.name)?) != hold.hold_parent
            {
                return Err(io::Error::other("bound take endpoints changed"));
            }
            let current_wrapper = fs::fstat(&retired.wrapper.fd)?;
            if !private_hold(&current_wrapper) {
                return Err(io::Error::other("bound hold protection changed"));
            }
            fs::renameat_with(
                &transfer.source.parent.fd,
                transfer.source.name,
                &retired.wrapper.fd,
                "item",
                RenameFlags::NOREPLACE,
            )?;
        } else if entries != [OsString::from("item")] {
            return Err(io::Error::other("unexpected bound hold contents"));
        }
        retired.contains_item = true;
        let pin = fs::openat2(
            &retired.wrapper.fd,
            "item",
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
            fs::ResolveFlags::BENEATH | fs::ResolveFlags::NO_SYMLINKS | fs::ResolveFlags::NO_XDEV,
        )?;
        let selected = fs::fstat(&pin)?;
        let mut observed = NamespaceObservation::from_stat(&selected)
            .ok_or_else(|| io::Error::other("held source unavailable"))?;
        observed.metadata.ctime_seconds = source.metadata.ctime_seconds;
        observed.metadata.ctime_nanos = source.metadata.ctime_nanos;
        if observed != source {
            return Err(io::Error::other("held source witness changed"));
        }
        retired.taken = Some(source.metadata.file);
        retired._adopted_pin = Some(pin);
        verify_retirement_route(&transfer, &retired)?;
        Ok(retired)
    };
    let mut retired = work().map_err(MoveAcrossError::Checkpoint)?;
    finish_retirement(&transfer, source, output, &mut retired, hooks)
}

fn retire(
    transfer: Transfer<'_>,
    source_witness: NamespaceObservation,
    output: NamespaceObservation,
    hooks: &MoveHooks<'_>,
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    let preflight = (|| {
        cancelled(hooks.cancel)?;
        if transfer.source_observation()? != source_witness
            || transfer.output_observation()? != output
            || FileType::from_raw_mode(output.mode) != FileType::RegularFile
            || output.mode & 0o7777 != source_witness.mode & 0o777
        {
            return Err(io::Error::other(
                "move source or synced destination changed",
            ));
        }
        Ok(())
    })();
    if let Err(error) = preflight {
        return Ok(transfer.retained(error));
    }
    let checkpoint = |event| {
        transfer.routes()?;
        (hooks.checkpoint)(event)
    };
    let mut retired = match Retirement::take_with_route_policy(
        &transfer.source,
        hooks.cancel,
        &checkpoint,
        transfer.strict,
    ) {
        Ok(retired) => retired,
        Err(error) => return Ok(transfer.retained(error)),
    };
    finish_retirement(&transfer, source_witness, output, &mut retired, hooks)
}

fn finish_retirement(
    transfer: &Transfer<'_>,
    source_witness: NamespaceObservation,
    output: NamespaceObservation,
    retired: &mut Retirement<'_>,
    hooks: &MoveHooks<'_>,
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    let prepared = Cell::new(None);
    let target_pin = RefCell::new(None);
    let result = (|| {
        retired.sync_namespace(SourceSyncPhase::Held)?;
        verify_retirement_route(transfer, retired)?;
        let held = stat(&retired.wrapper, OsStr::new("item"))?;
        let mut observed = NamespaceObservation::from_stat(&held)
            .ok_or_else(|| io::Error::other("retired source unavailable"))?;
        // Renaming changes ctime; all other original witness fields remain bound.
        observed.metadata.ctime_seconds = source_witness.metadata.ctime_seconds;
        observed.metadata.ctime_nanos = source_witness.metadata.ctime_nanos;
        if observed != source_witness {
            return Err(io::Error::other("source changed during retirement"));
        }
        if transfer.output_observation()? != output {
            return Err(io::Error::other("synced destination changed"));
        }
        let pin = fs::openat2(
            &retired.wrapper.fd,
            "item",
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
            fs::ResolveFlags::BENEATH | fs::ResolveFlags::NO_SYMLINKS | fs::ResolveFlags::NO_XDEV,
        )?;
        if NamespaceObservation::from_stat(&fs::fstat(&pin)?)
            != NamespaceObservation::from_stat(&held)
        {
            return Err(io::Error::other(
                "held regular pin changed before verification",
            ));
        }
        retired._adopted_pin = Some(pin);
        let a = held;
        let pin = fs::openat2(
            &transfer.destination.fd,
            transfer.source.name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
            fs::ResolveFlags::BENEATH | fs::ResolveFlags::NO_SYMLINKS | fs::ResolveFlags::NO_XDEV,
        )?;
        if NamespaceObservation::from_stat(&fs::fstat(&pin)?) != Some(output) {
            return Err(io::Error::other("published target pin changed"));
        }
        *target_pin.borrow_mut() = Some(pin);
        let evidence = RegularRetirementEvidence {
            source: source_witness,
            held: NamespaceObservation::from_stat(&a)
                .ok_or_else(|| io::Error::other("held source witness unavailable"))?,
            output,
            original_parent: transfer.source.parent.identity(),
            hold_parent: retired.wrapper.identity(),
            destination_parent: transfer.destination.identity(),
            content: hash_regular(
                &retired.wrapper,
                OsStr::new("item"),
                NamespaceObservation::from_stat(&a)
                    .ok_or_else(|| io::Error::other("held source unavailable"))?,
                hooks.cancel,
            )?,
        };
        evidence.validate()?;
        prepared.set(Some(evidence));
        if hash_regular(
            transfer.destination,
            transfer.source.name,
            output,
            hooks.cancel,
        )? != evidence.content
        {
            return Err(io::Error::other("published target bytes changed"));
        }
        retired.preserve_adopted = true;
        (hooks.checkpoint)(MoveCheckpoint::RegularRetirementPrepared(evidence))?;
        (hooks.progress)(CopyProgress::Retiring);
        verify_retirement_route(transfer, retired)?;
        cancelled(hooks.cancel)?;
        (hooks.checkpoint)(MoveCheckpoint::SourceDeleteStarted)?;
        verify_retirement_route(transfer, retired)?;
        cancelled(hooks.cancel)?;
        if transfer.output_observation()? != output
            || NamespaceObservation::from_stat(&stat(&retired.wrapper, OsStr::new("item"))?)
                != NamespaceObservation::from_stat(&a)
        {
            return Err(io::Error::other(
                "source or destination changed at deletion gate",
            ));
        }
        verify_retirement_route(transfer, retired)?;
        cancelled(hooks.cancel)?;
        if retired
            ._adopted_pin
            .as_ref()
            .map(|pin| fs::fstat(pin).map_err(io::Error::from))
            .transpose()?
            .as_ref()
            .and_then(NamespaceObservation::from_stat)
            != Some(evidence.held)
            || target_pin
                .borrow()
                .as_ref()
                .map(|pin| fs::fstat(pin).map_err(io::Error::from))
                .transpose()?
                .as_ref()
                .and_then(NamespaceObservation::from_stat)
                != Some(output)
        {
            return Err(io::Error::other(
                "regular retirement held pins changed after checkpoint",
            ));
        }
        if NamespaceObservation::from_stat(&stat(&retired.wrapper, OsStr::new("item"))?)
            != Some(evidence.held)
            || transfer.output_observation()? != output
        {
            return Err(io::Error::other(
                "regular source or target changed immediately before unlink",
            ));
        }
        retired.remove_leaf(&a)?;
        (hooks.checkpoint)(MoveCheckpoint::RegularRetirementUnlinked)
    })();
    if let Err(error) = result {
        return Ok(MoveAcrossReceipt {
            identity: None,
            outcome: if retired.contains_item {
                retired.retained(error, None)
            } else {
                MoveAcrossOutcome::SourceSyncUnconfirmed {
                    reason: error,
                    destination_staging_remains: None,
                }
            },
        });
    }
    if let Err(reason) = retired
        .sync_namespace(SourceSyncPhase::Retired)
        .and_then(|_| transfer.routes())
        .and_then(|_| {
            if retired.preserve_adopted {
                original_source_detached(transfer)?;
            }
            if transfer.output_observation()? != output {
                return Err(io::Error::other("destination changed after retirement"));
            }
            let evidence = prepared
                .get()
                .ok_or_else(|| io::Error::other("pending regular proof missing"))?;
            verify_empty(transfer, retired, &evidence)?;
            (hooks.checkpoint)(MoveCheckpoint::RegularRetirementSynced)?;
            transfer.routes()?;
            original_source_detached(transfer)?;
            if !hold_entries(&retired.wrapper)?.is_empty()
                || hash_regular(
                    transfer.destination,
                    transfer.source.name,
                    output,
                    hooks.cancel,
                )? != evidence.content
            {
                return Err(io::Error::other(
                    "regular receipt changed before acknowledgement",
                ));
            }
            verify_empty(transfer, retired, &evidence)?;
            if target_pin
                .borrow()
                .as_ref()
                .map(|pin| fs::fstat(pin).map_err(io::Error::from))
                .transpose()?
                .as_ref()
                .and_then(NamespaceObservation::from_stat)
                != Some(output)
            {
                return Err(io::Error::other("regular receipt target pin changed"));
            }
            (hooks.checkpoint)(MoveCheckpoint::RegularSourceRetired)
        })
    {
        return Ok(MoveAcrossReceipt {
            identity: None,
            outcome: MoveAcrossOutcome::SourceSyncUnconfirmed {
                reason,
                destination_staging_remains: None,
            },
        });
    }
    retired.preserve_adopted = false;
    Ok(MoveAcrossReceipt {
        identity: Some(output.metadata.file),
        outcome: MoveAcrossOutcome::Moved,
    })
}

fn hash_regular(
    parent: &DirectoryHandle,
    name: &OsStr,
    expected: NamespaceObservation,
    cancel: &Cancellation,
) -> io::Result<[u8; 32]> {
    use std::io::Read;
    cancelled(cancel)?;
    let pin = fs::openat2(
        &parent.fd,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        fs::ResolveFlags::BENEATH | fs::ResolveFlags::NO_SYMLINKS | fs::ResolveFlags::NO_XDEV,
    )?;
    let observe = |fd: &dyn rustix::fd::AsFd| -> io::Result<NamespaceObservation> {
        NamespaceObservation::from_stat(&fs::fstat(fd)?)
            .ok_or_else(|| io::Error::other("regular retirement witness unavailable"))
    };
    if observe(&pin)? != expected || FileType::from_raw_mode(expected.mode) != FileType::RegularFile
    {
        return Err(io::Error::other(
            "regular retirement content binding changed",
        ));
    }
    let mut file = std::fs::File::from(fs::open(
        crate::copy::fd_path(&pin),
        OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    if observe(&file)? != expected {
        return Err(io::Error::other("regular retirement file changed"));
    }
    let mut hash = crate::checksum::Sha256::new();
    let mut bytes = [0; 128 * 1024];
    loop {
        cancelled(cancel)?;
        let count = file.read(&mut bytes)?;
        if count == 0 {
            break;
        }
        hash.update(&bytes[..count]);
    }
    if observe(&pin)? != expected
        || observe(&file)? != expected
        || NamespaceObservation::from_stat(&stat(parent, name)?) != Some(expected)
    {
        return Err(io::Error::other(
            "regular retirement file changed while hashing",
        ));
    }
    Ok(hash.finalize())
}
fn verify_empty(
    transfer: &Transfer<'_>,
    retired: &Retirement<'_>,
    evidence: &RegularRetirementEvidence,
) -> io::Result<()> {
    transfer.routes()?;
    original_source_detached(transfer)?;
    let named = stat(transfer.source.parent, &retired.name)?;
    if identity(&named) != evidence.hold_parent
        || FileType::from_raw_mode(named.st_mode) != FileType::Directory
        || retired.wrapper.identity() != evidence.hold_parent
        || !private_hold(&fs::fstat(&retired.wrapper.fd)?)
        || !hold_entries(&retired.wrapper)?.is_empty()
        || transfer.output_observation()? != evidence.output
    {
        return Err(io::Error::other("empty regular retirement route changed"));
    }
    Ok(())
}

fn continue_pending(
    transfer: Transfer<'_>,
    hold: RegularMoveHold<'_>,
    evidence: &RegularRetirementEvidence,
    hooks: &MoveHooks<'_>,
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    let open = || -> io::Result<Retirement<'_>> {
        use std::os::unix::ffi::OsStrExt;
        evidence.validate()?;
        transfer.routes()?;
        if evidence.source.metadata.file != transfer.source.identity
            || evidence.original_parent != transfer.source.parent.identity()
            || evidence.original_parent != hold.original_parent
            || evidence.hold_parent != hold.hold_parent
            || evidence.destination_parent != transfer.destination.identity()
            || !hold.path.is_absolute()
            || hold
                .path
                .components()
                .any(|part| part == std::path::Component::ParentDir)
            || hold.path.file_name() != Some(OsStr::new("item"))
        {
            return Err(io::Error::other("pending regular route changed"));
        }
        let path = hold.path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        if path.parent() != Some(transfer.source.displayed_parent) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let name = path
            .file_name()
            .filter(|name| {
                crate::mkdir::single_name(name)
                    && name.as_bytes().starts_with(b".jwm-files-move-")
                    && name.as_bytes().len() > b".jwm-files-move-".len()
            })
            .ok_or(io::ErrorKind::InvalidInput)?;
        let wrapper = DirectoryHandle::from_directory_fd(fs::openat2(
            &transfer.source.parent.fd,
            name,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
            fs::ResolveFlags::BENEATH | fs::ResolveFlags::NO_SYMLINKS | fs::ResolveFlags::NO_XDEV,
        )?)?;
        if wrapper.identity() != evidence.hold_parent || !private_hold(&fs::fstat(&wrapper.fd)?) {
            return Err(io::Error::other("pending regular wrapper changed"));
        }
        let mut retired = Retirement {
            parent: transfer.source.parent,
            wrapper,
            name: name.to_owned(),
            original: transfer.source.name,
            expected: transfer.source.identity,
            taken: Some(transfer.source.identity),
            contains_item: false,
            preserve_adopted: true,
            _adopted_pin: None,
            modified: false,
            path: hold.path.to_owned(),
        };
        original_source_detached(&transfer)?;
        match hold_entries(&retired.wrapper)?.as_slice() {
            [] if hold.deletion_started => {}
            [name] if name == OsStr::new("item") => {
                if NamespaceObservation::from_stat(&stat(&retired.wrapper, OsStr::new("item"))?)
                    != Some(evidence.held)
                    || hash_regular(
                        &retired.wrapper,
                        OsStr::new("item"),
                        evidence.held,
                        hooks.cancel,
                    )? != evidence.content
                {
                    return Err(io::Error::other("pending held source changed"));
                }
                retired._adopted_pin = Some(fs::openat2(
                    &retired.wrapper.fd,
                    "item",
                    OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                    fs::ResolveFlags::BENEATH
                        | fs::ResolveFlags::NO_SYMLINKS
                        | fs::ResolveFlags::NO_XDEV,
                )?);
                retired.contains_item = true;
            }
            _ => {
                return Err(io::Error::other(
                    "pending regular item absence is not authorized",
                ));
            }
        }
        if transfer.output_observation()? != evidence.output
            || hash_regular(
                transfer.destination,
                transfer.source.name,
                evidence.output,
                hooks.cancel,
            )? != evidence.content
        {
            return Err(io::Error::other("pending regular published target changed"));
        }
        Ok(retired)
    };
    let mut retired = open().map_err(MoveAcrossError::Checkpoint)?;
    if retired.contains_item {
        return finish_retirement(
            &transfer,
            evidence.source,
            evidence.output,
            &mut retired,
            hooks,
        );
    }
    let check = || -> io::Result<()> {
        verify_empty(&transfer, &retired, evidence)?;
        transfer.routes()?;
        original_source_detached(&transfer)?;
        if identity(&stat(transfer.source.parent, &retired.name)?) != evidence.hold_parent
            || !private_hold(&fs::fstat(&retired.wrapper.fd)?)
            || !hold_entries(&retired.wrapper)?.is_empty()
            || transfer.output_observation()? != evidence.output
            || hash_regular(
                transfer.destination,
                transfer.source.name,
                evidence.output,
                hooks.cancel,
            )? != evidence.content
        {
            return Err(io::Error::other(
                "pending regular empty wrapper or target changed",
            ));
        }
        verify_empty(&transfer, &retired, evidence)?;
        Ok(())
    };
    let result = (|| {
        check()?;
        (hooks.checkpoint)(MoveCheckpoint::RegularRetirementPrepared(*evidence))?;
        (hooks.checkpoint)(MoveCheckpoint::SourceDeleteStarted)?;
        check()?;
        retired.sync_namespace(SourceSyncPhase::Retired)?;
        check()?;
        (hooks.checkpoint)(MoveCheckpoint::RegularRetirementSynced)?;
        check()?;
        (hooks.checkpoint)(MoveCheckpoint::RegularSourceRetired)
    })();
    if let Err(reason) = result {
        return Ok(MoveAcrossReceipt {
            identity: None,
            outcome: MoveAcrossOutcome::SourceSyncUnconfirmed {
                reason,
                destination_staging_remains: None,
            },
        });
    }
    retired.preserve_adopted = false;
    Ok(MoveAcrossReceipt {
        identity: Some(evidence.output.metadata.file),
        outcome: MoveAcrossOutcome::Moved,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs as files,
        os::unix::fs::{DirBuilderExt, MetadataExt},
        sync::atomic::{AtomicU64, Ordering},
    };

    struct Fixture {
        source_path: PathBuf,
        destination_path: PathBuf,
        source: DirectoryHandle,
        destination: DirectoryHandle,
    }
    impl Fixture {
        fn new() -> Option<Self> {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let nonce = format!(
                "jwm-move-resume-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let source_path = std::env::temp_dir().join(&nonce);
            let destination_path = Path::new("/dev/shm").join(&nonce);
            files::DirBuilder::new()
                .mode(0o700)
                .create(&source_path)
                .unwrap();
            if files::DirBuilder::new()
                .mode(0o700)
                .create(&destination_path)
                .is_err()
            {
                files::remove_dir_all(source_path).unwrap();
                return None;
            }
            let source = DirectoryHandle::open_without_symlinks(&source_path).unwrap();
            let destination = DirectoryHandle::open_without_symlinks(&destination_path).unwrap();
            let fixture = Self {
                source_path,
                destination_path,
                source,
                destination,
            };
            if !distinct_mounts(&fixture.source, &fixture.destination) {
                return None;
            }
            files::write(fixture.source_path.join("input"), vec![0x5a; 8193]).unwrap();
            Some(fixture)
        }
        fn selection(&self) -> RegularMoveSource<'_> {
            let stat = files::metadata(self.source_path.join("input")).unwrap();
            RegularMoveSource {
                parent: &self.source,
                displayed_parent: &self.source_path,
                name: OsStr::new("input"),
                identity: FileIdentity {
                    device: stat.dev(),
                    inode: stat.ino(),
                },
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = files::remove_dir_all(&self.source_path);
            let _ = files::remove_dir_all(&self.destination_path);
        }
    }

    #[test]
    fn interrupted_publication_and_synced_copy_resume_into_verified_retirement() {
        for after_publication in [false, true] {
            let Some(fixture) = Fixture::new() else {
                eprintln!("distinct-mount fixture unavailable");
                return;
            };
            let saved = RefCell::new(None);
            let output = RefCell::new(None);
            let source_witness = NamespaceObservation::from_stat(
                &stat(&fixture.source, OsStr::new("input")).unwrap(),
            )
            .unwrap();
            let cancel = Cancellation::default();
            let first = move_regular_across_mounts_resumable_with_receipt(
                fixture.selection(),
                &fixture.destination,
                &fixture.destination_path,
                &cancel,
                &|_| {},
                &|event| {
                    match event {
                        MoveCheckpoint::RegularStaging { stage, .. } => {
                            *saved.borrow_mut() = Some(stage);
                        }
                        MoveCheckpoint::PublicationCandidate { .. } if !after_publication => {
                            return Err(io::Error::other("interrupted at gate"));
                        }
                        MoveCheckpoint::RegularDestinationSynced {
                            output: witness, ..
                        } => {
                            *output.borrow_mut() = Some(witness);
                            return Err(io::Error::other("interrupted after sync"));
                        }
                        MoveCheckpoint::RetirementBound { .. } => {
                            panic!("interruption must prevent source take")
                        }
                        _ => {}
                    }
                    Ok(())
                },
            );
            if after_publication {
                assert!(matches!(
                    first.unwrap().outcome,
                    MoveAcrossOutcome::CopiedSourceRetained { .. }
                ));
            } else {
                assert!(matches!(
                    first,
                    Err(MoveAcrossError::Copy(CopyError::PublicationCheckpoint(_)))
                ));
            }
            assert!(fixture.source_path.join("input").exists());
            let saved = saved.into_inner().unwrap();
            assert_eq!(saved.synced_bytes, 8193);
            let phase = if after_publication {
                RegularMoveResume::DestinationSynced {
                    source: source_witness,
                    output: output.into_inner().unwrap(),
                }
            } else {
                RegularMoveResume::Publishing(&saved)
            };
            let retired = Cell::new(false);
            let receipt = resume_cross_mount_regular_move_with_receipt(
                fixture.selection(),
                &fixture.destination,
                &fixture.destination_path,
                phase,
                &cancel,
                &|_| {},
                &|event| {
                    if let MoveCheckpoint::RegularSourceRetired = event {
                        assert!(!fixture.source_path.join("input").exists());
                        assert_eq!(
                            files::read(fixture.destination_path.join("input")).unwrap(),
                            vec![0x5a; 8193]
                        );
                        retired.set(true);
                    }
                    Ok(())
                },
            )
            .unwrap();
            assert!(retired.get());
            assert!(matches!(receipt.outcome, MoveAcrossOutcome::Moved));
            assert_eq!(receipt.identity, Some(saved.payload_identity));
        }
    }

    #[test]
    fn refused_retirement_receipt_never_claims_complete_source_deletion() {
        let Some(fixture) = Fixture::new() else {
            eprintln!("distinct-mount fixture unavailable");
            return;
        };
        let receipt = move_regular_across_mounts_resumable_with_receipt(
            fixture.selection(),
            &fixture.destination,
            &fixture.destination_path,
            &Cancellation::default(),
            &|_| {},
            &|event| {
                if matches!(event, MoveCheckpoint::RegularSourceRetired) {
                    Err(io::Error::other("retirement proof ledger unavailable"))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap();
        assert!(matches!(
            receipt.outcome,
            MoveAcrossOutcome::SourceSyncUnconfirmed { .. }
        ));
        assert_eq!(receipt.identity, None);
        assert!(!fixture.source_path.join("input").exists());
        assert!(fixture.destination_path.join("input").exists());
    }
    fn bound_fixture(
        fixture: &Fixture,
        empty: bool,
    ) -> (
        NamespaceObservation,
        NamespaceObservation,
        PathBuf,
        FileIdentity,
    ) {
        use std::os::unix::fs::PermissionsExt;
        let source =
            NamespaceObservation::from_stat(&stat(&fixture.source, OsStr::new("input")).unwrap())
                .unwrap();
        files::write(
            fixture.destination_path.join("input"),
            files::read(fixture.source_path.join("input")).unwrap(),
        )
        .unwrap();
        files::set_permissions(
            fixture.destination_path.join("input"),
            files::Permissions::from_mode(source.mode & 0o777),
        )
        .unwrap();
        let output = NamespaceObservation::from_stat(
            &stat(&fixture.destination, OsStr::new("input")).unwrap(),
        )
        .unwrap();
        let wrapper = fixture.source_path.join(".jwm-files-move-adopted");
        files::DirBuilder::new()
            .mode(0o700)
            .create(&wrapper)
            .unwrap();
        let hold_parent = DirectoryHandle::open_without_symlinks(&wrapper)
            .unwrap()
            .identity();
        let path = wrapper.join("item");
        if !empty {
            files::rename(fixture.source_path.join("input"), &path).unwrap();
        }
        (source, output, path, hold_parent)
    }

    #[test]
    fn bound_regular_hold_continues_before_or_after_delete_gate_and_reuses_empty_wrapper() {
        use std::os::unix::fs::PermissionsExt;
        for phase in 0..3 {
            let Some(fixture) = Fixture::new() else {
                eprintln!("distinct-mount fixture unavailable");
                return;
            };
            if phase == 2 {
                files::set_permissions(&fixture.source_path, files::Permissions::from_mode(0o2700))
                    .unwrap();
            }
            let (source, output, path, hold_parent) = bound_fixture(&fixture, phase == 0);
            let original = fixture.source_path.join("input");
            let occupant = if phase == 2 {
                assert_eq!(
                    files::metadata(path.parent().unwrap()).unwrap().mode() & 0o7777,
                    0o2700
                );
                files::write(&original, b"new item at the former source name").unwrap();
                Some(identity(
                    &stat(&fixture.source, OsStr::new("input")).unwrap(),
                ))
            } else {
                None
            };
            let rebound = Cell::new(false);
            let receipt = resume_cross_mount_regular_move_with_receipt(
                RegularMoveSource {
                    parent: &fixture.source,
                    displayed_parent: &fixture.source_path,
                    name: OsStr::new("input"),
                    identity: source.metadata.file,
                },
                &fixture.destination,
                &fixture.destination_path,
                RegularMoveResume::Held {
                    source,
                    output,
                    hold: RegularMoveHold {
                        path: &path,
                        original_parent: fixture.source.identity(),
                        hold_parent,
                        deletion_started: phase == 2,
                    },
                },
                &Cancellation::default(),
                &|_| {},
                &|event| {
                    if let MoveCheckpoint::RetirementBound {
                        path: recorded,
                        hold_parent: recorded_parent,
                        ..
                    } = event
                    {
                        assert_eq!(recorded, path);
                        assert_eq!(recorded_parent, hold_parent);
                        rebound.set(true);
                    }
                    Ok(())
                },
            )
            .unwrap();
            assert!(matches!(receipt.outcome, MoveAcrossOutcome::Moved));
            assert_eq!(rebound.get(), phase == 0);
            assert!(!path.exists());
            assert!(!path.parent().unwrap().exists());
            if let Some(occupant) = occupant {
                assert_eq!(
                    identity(&stat(&fixture.source, OsStr::new("input")).unwrap()),
                    occupant
                );
                assert_eq!(
                    files::read(&original).unwrap(),
                    b"new item at the former source name"
                );
            } else {
                assert!(!original.exists());
            }
            assert_eq!(
                files::read(fixture.destination_path.join("input")).unwrap(),
                vec![0x5a; 8193]
            );
        }
    }

    #[test]
    fn adopted_hold_refusal_retains_item_and_empty_after_delete_gate_never_implies_completion() {
        for empty in [false, true] {
            let Some(fixture) = Fixture::new() else {
                eprintln!("distinct-mount fixture unavailable");
                return;
            };
            let (source, output, path, hold_parent) = bound_fixture(&fixture, empty);
            let receipt = resume_cross_mount_regular_move_with_receipt(
                RegularMoveSource {
                    parent: &fixture.source,
                    displayed_parent: &fixture.source_path,
                    name: OsStr::new("input"),
                    identity: source.metadata.file,
                },
                &fixture.destination,
                &fixture.destination_path,
                RegularMoveResume::Held {
                    source,
                    output,
                    hold: RegularMoveHold {
                        path: &path,
                        original_parent: fixture.source.identity(),
                        hold_parent,
                        deletion_started: true,
                    },
                },
                &Cancellation::default(),
                &|_| {},
                &|event| {
                    if matches!(event, MoveCheckpoint::RegularRetirementPrepared(_)) {
                        return Ok(());
                    }
                    if matches!(event, MoveCheckpoint::SourceDeleteStarted) {
                        Err(io::Error::other("refused exact deletion gate"))
                    } else {
                        panic!("no completion or new hold checkpoint allowed")
                    }
                },
            );
            if empty {
                assert!(receipt.is_err());
                assert!(fixture.source_path.join("input").exists());
            } else {
                assert!(
                    matches!(receipt.unwrap().outcome,MoveAcrossOutcome::CopiedSourceRetained {source:MoveSourceLocation::Retirement(ref route),..} if route==&path)
                );
                assert_eq!(files::read(&path).unwrap(), vec![0x5a; 8193]);
                assert!(!fixture.source_path.join("input").exists());
            }
            assert!(path.parent().unwrap().is_dir());
            assert_eq!(
                files::read(fixture.destination_path.join("input")).unwrap(),
                vec![0x5a; 8193]
            );
        }
    }
    #[test]
    fn prepared_regular_unlink_and_barrier_gaps_resume_only_the_bound_source() {
        for cut in 0..4 {
            let Some(fixture) = Fixture::new() else {
                eprintln!("distinctmount fixture unavailable");
                return;
            };
            let foreign = fixture.source_path.join("foreign");
            if cut == 1 {
                files::write(&foreign, b"foreign original occupant").unwrap();
            }
            let evidence = Cell::new(None);
            let hold = RefCell::new(None);
            let receipt = move_regular_across_mounts_resumable_with_receipt(
                fixture.selection(),
                &fixture.destination,
                &fixture.destination_path,
                &Cancellation::default(),
                &|_| {},
                &|event| {
                    match event {
                        MoveCheckpoint::RetirementBound { path, .. } => {
                            *hold.borrow_mut() = Some(path);
                        }
                        MoveCheckpoint::RegularRetirementPrepared(proof) => {
                            evidence.set(Some(proof));
                            if cut == 0 {
                                return Err(io::Error::other("prepared ack uncertainty"));
                            }
                        }
                        MoveCheckpoint::RegularRetirementUnlinked if cut == 1 => {
                            return Err(io::Error::other("stopped before source sync"));
                        }
                        MoveCheckpoint::RegularRetirementSynced if cut == 2 => {
                            return Err(io::Error::other("stopped after source sync"));
                        }
                        MoveCheckpoint::RegularSourceRetired if cut == 3 => {
                            return Err(io::Error::other("retirement receipt unacknowledged"));
                        }
                        _ => {}
                    }
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(receipt.identity, None);
            let evidence = evidence.get().unwrap();
            let hold = hold.into_inner().unwrap();
            assert!(hold.parent().unwrap().is_dir());
            assert_eq!(hold.exists(), cut == 0);
            if cut == 1 {
                files::rename(&foreign, fixture.source_path.join("input")).unwrap();
                assert_ne!(
                    identity(&stat(&fixture.source, OsStr::new("input")).unwrap()),
                    evidence.source.metadata.file
                );
            }
            let selection = RegularMoveSource {
                parent: &fixture.source,
                displayed_parent: &fixture.source_path,
                name: OsStr::new("input"),
                identity: evidence.source.metadata.file,
            };
            let receipt = resume_cross_mount_regular_move_with_receipt(
                selection,
                &fixture.destination,
                &fixture.destination_path,
                RegularMoveResume::Retiring {
                    hold: RegularMoveHold {
                        path: &hold,
                        original_parent: evidence.original_parent,
                        hold_parent: evidence.hold_parent,
                        deletion_started: cut != 0,
                    },
                    evidence: &evidence,
                },
                &Cancellation::default(),
                &|_| {},
                &|_| Ok(()),
            )
            .unwrap();
            assert!(matches!(receipt.outcome, MoveAcrossOutcome::Moved));
            assert_eq!(receipt.identity, Some(evidence.output.metadata.file));
            assert!(!hold.parent().unwrap().exists());
            assert_eq!(
                files::read(fixture.destination_path.join("input")).unwrap(),
                vec![0x5a; 8193]
            );
            if cut == 1 {
                assert_eq!(
                    files::read(fixture.source_path.join("input")).unwrap(),
                    b"foreign original occupant"
                );
            }
        }
    }

    #[test]
    fn pending_regular_absence_rejects_target_drift_and_legacy_marker_only_authority() {
        let Some(fixture) = Fixture::new() else {
            eprintln!("distinctmount fixture unavailable");
            return;
        };
        let evidence = Cell::new(None);
        let hold = RefCell::new(None);
        move_regular_across_mounts_resumable_with_receipt(
            fixture.selection(),
            &fixture.destination,
            &fixture.destination_path,
            &Cancellation::default(),
            &|_| {},
            &|event| {
                match event {
                    MoveCheckpoint::RetirementBound { path, .. } => {
                        *hold.borrow_mut() = Some(path);
                    }
                    MoveCheckpoint::RegularRetirementPrepared(proof) => evidence.set(Some(proof)),
                    MoveCheckpoint::RegularRetirementUnlinked => {
                        return Err(io::Error::other("stopped actual unlink"));
                    }
                    _ => {}
                }
                Ok(())
            },
        )
        .unwrap();
        let evidence = evidence.get().unwrap();
        let hold = hold.into_inner().unwrap();
        let run = |phase| {
            resume_cross_mount_regular_move_with_receipt(
                RegularMoveSource {
                    parent: &fixture.source,
                    displayed_parent: &fixture.source_path,
                    name: OsStr::new("input"),
                    identity: evidence.source.metadata.file,
                },
                &fixture.destination,
                &fixture.destination_path,
                phase,
                &Cancellation::default(),
                &|_| {},
                &|_| panic!("invalid absence must not checkpoint"),
            )
        };
        let binding = RegularMoveHold {
            path: &hold,
            original_parent: evidence.original_parent,
            hold_parent: evidence.hold_parent,
            deletion_started: true,
        };
        assert!(
            run(RegularMoveResume::Held {
                source: evidence.source,
                output: evidence.output,
                hold: binding
            })
            .is_err()
        );
        files::write(fixture.destination_path.join("input"), vec![0x6b; 8193]).unwrap();
        assert!(
            run(RegularMoveResume::Retiring {
                hold: binding,
                evidence: &evidence
            })
            .is_err()
        );
        assert!(hold.parent().unwrap().is_dir());
        assert!(!hold.exists());
        assert_eq!(
            files::read(fixture.destination_path.join("input")).unwrap(),
            vec![0x6b; 8193]
        );
    }
    #[test]
    fn resumed_regular_move_rechecks_live_parent_protection_and_sticky_file_modes() {
        use std::os::unix::fs::PermissionsExt;
        for variant in 0..3 {
            let Some(f) = Fixture::new() else {
                return;
            };
            files::set_permissions(
                f.source_path.join("input"),
                files::Permissions::from_mode(if variant == 1 { 0o666 } else { 0o644 }),
            )
            .unwrap();
            let source =
                NamespaceObservation::from_stat(&stat(&f.source, OsStr::new("input")).unwrap())
                    .unwrap();
            let output = Cell::new(None);
            move_regular_across_mounts_resumable_with_receipt(
                f.selection(),
                &f.destination,
                &f.destination_path,
                &Cancellation::default(),
                &|_| {},
                &|event| {
                    if let MoveCheckpoint::RegularDestinationSynced {
                        output: observed, ..
                    } = event
                    {
                        output.set(Some(observed));
                        return Err(io::Error::other("destination proof cut"));
                    }
                    Ok(())
                },
            )
            .unwrap();
            files::set_permissions(
                &f.destination_path,
                files::Permissions::from_mode(if variant == 0 { 0o777 } else { 0o1777 }),
            )
            .unwrap();
            let result = resume_cross_mount_regular_move_with_receipt(
                f.selection(),
                &f.destination,
                &f.destination_path,
                RegularMoveResume::DestinationSynced {
                    source,
                    output: output.get().unwrap(),
                },
                &Cancellation::default(),
                &|_| {},
                &|_| {
                    assert_eq!(variant, 2);
                    Ok(())
                },
            );
            if variant < 2 {
                assert!(result.is_err());
                assert!(f.source_path.join("input").exists());
            } else {
                assert!(matches!(result.unwrap().outcome, MoveAcrossOutcome::Moved));
                assert!(!f.source_path.join("input").exists());
            }
            assert_eq!(
                files::read(f.destination_path.join("input")).unwrap(),
                vec![0x5a; 8193]
            );
        }
    }
}
