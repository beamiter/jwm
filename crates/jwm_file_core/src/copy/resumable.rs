//! Opt-in named regular-file staging with verified, durable prefix checkpoints.
use super::{
    CopyDestination, CopyError, CopyProgress, CopySource, DurableCopyEvidence, DurableCopyReceipt,
    check, fd_path, io_error, observe_linked_copy, portable::Namespace, preserve_metadata,
    sparse_seek_unsupported, verify_parent, verify_source,
};
use crate::{DirectoryHandle, FileIdentity, NamespaceObservation, scoped_flock::ScopedFlock};
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, FileType, FlockOperation, Mode, OFlags, SeekFrom, Stat},
    io::Errno,
};
use std::{ffi::OsString, fs::File, io, os::unix::fs::FileExt};

pub const REGULAR_COPY_SYNC_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegularCopyCheckpoint {
    pub staging_name: OsString,
    pub staging_identity: FileIdentity,
    pub payload_identity: FileIdentity,
    pub source: NamespaceObservation,
    pub synced_bytes: u64,
}

#[derive(Clone, Copy)]
pub struct RegularCopyCallbacks<'a> {
    pub progress: &'a dyn Fn(CopyProgress),
    pub checkpoint: &'a dyn Fn(&RegularCopyCheckpoint) -> io::Result<()>,
    pub after_sync: Option<&'a dyn Fn(NamespaceObservation) -> io::Result<()>>,
    pub before_publish: &'a dyn Fn(FileIdentity) -> io::Result<()>,
}

struct Request<'a> {
    target: &'a DirectoryHandle,
    source: CopySource<'a>,
    destination: CopyDestination<'a>,
    cancel: &'a crate::Cancellation,
    resuming: bool,
    retain_on_error: bool,
}

impl Request<'_> {
    fn verify_route(
        &self,
        parent: &DirectoryHandle,
        path: &std::path::Path,
    ) -> Result<(), CopyError> {
        if !self.resuming {
            return verify_parent(parent, path);
        }
        if !path.is_absolute() {
            return Err(CopyError::ParentChanged);
        }
        let current = DirectoryHandle::open_without_symlinks(path).map_err(|error| {
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) || error.raw_os_error() == Some(Errno::LOOP.raw_os_error())
            {
                CopyError::ParentChanged
            } else {
                CopyError::Io(error)
            }
        })?;
        if current.identity() != parent.identity() {
            return Err(CopyError::ParentChanged);
        }
        Ok(())
    }
    fn verify_routes(&self) -> Result<(), CopyError> {
        self.verify_route(self.source.parent, self.source.displayed_parent)?;
        self.verify_route(self.target, self.destination.displayed_parent)
    }
}

struct Source {
    pin: OwnedFd,
    file: File,
    before: Stat,
    witness: NamespaceObservation,
}

fn observation(file: &impl rustix::fd::AsFd) -> Result<NamespaceObservation, CopyError> {
    NamespaceObservation::from_stat(&fs::fstat(file).map_err(io_error)?)
        .ok_or(CopyError::SourceChanged)
}

impl Source {
    fn open(request: &Request<'_>) -> Result<Self, CopyError> {
        request.verify_route(request.source.parent, request.source.displayed_parent)?;
        let pin = fs::openat(
            &request.source.parent.fd,
            request.source.name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io_error)?;
        let before = fs::fstat(&pin).map_err(io_error)?;
        verify_source(&before, request.source.expected_file)?;
        let witness = NamespaceObservation::from_stat(&before).ok_or(CopyError::SourceChanged)?;
        let file = File::from(
            fs::open(
                fd_path(&pin),
                OFlags::RDONLY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(io_error)?,
        );
        let source = Self {
            pin,
            file,
            before,
            witness,
        };
        source.verify(request)?;
        Ok(source)
    }

    fn verify(&self, request: &Request<'_>) -> Result<(), CopyError> {
        request.verify_route(request.source.parent, request.source.displayed_parent)?;
        let named = fs::statat(
            &request.source.parent.fd,
            request.source.name,
            AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(io_error)?;
        if NamespaceObservation::from_stat(&named) != Some(self.witness)
            || observation(&self.pin)? != self.witness
            || observation(&self.file)? != self.witness
        {
            return Err(CopyError::SourceChanged);
        }
        Ok(())
    }
}

struct NamedStage<'a> {
    namespace: Namespace<'a>,
    file: ScopedFlock<File>,
    identity: FileIdentity,
    retained: bool,
}

fn stage_error(message: &'static str) -> CopyError {
    CopyError::Io(io::Error::other(message))
}

impl<'a> NamedStage<'a> {
    fn create(target: &'a DirectoryHandle) -> Result<Self, CopyError> {
        let namespace = Namespace::create(target)?;
        let file = File::from(
            fs::openat(
                &namespace.directory.fd,
                "payload",
                OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )
            .map_err(|error| CopyError::StagingUnavailable(error.into()))?,
        );
        let identity = observation(&file)?.metadata.file;
        let initialized = (|| {
            fs::fchmod(&file, Mode::RUSR | Mode::WUSR)
                .map_err(|error| CopyError::StagingUnavailable(error.into()))?;
            let duplicate = file.try_clone().map_err(CopyError::StagingUnavailable)?;
            ScopedFlock::lock(duplicate, FlockOperation::NonBlockingLockExclusive)
                .map_err(CopyError::StagingUnavailable)
        })();
        let file = match initialized {
            Ok(locked) => locked,
            Err(error) => {
                remove_owned_payload(&namespace, &file, identity);
                return Err(error);
            }
        };
        Ok(Self {
            namespace,
            file,
            identity,
            retained: false,
        })
    }

    fn reopen(
        target: &'a DirectoryHandle,
        saved: &RegularCopyCheckpoint,
    ) -> Result<Self, CopyError> {
        Self::reopen_mode(target, saved, None)
    }

    fn reopen_mode(
        target: &'a DirectoryHandle,
        saved: &RegularCopyCheckpoint,
        final_mode: Option<u32>,
    ) -> Result<Self, CopyError> {
        let namespace =
            Namespace::open_retained(target, &saved.staging_name, saved.staging_identity)?;
        let pin = fs::openat(
            &namespace.directory.fd,
            "payload",
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io_error)?;
        let observed = observation(&pin)?;
        if observed.metadata.file != saved.payload_identity
            || (!private_payload(observed)
                && final_mode.is_none_or(|mode| observed.mode & 0o7777 != mode))
        {
            return Err(stage_error("saved copy payload changed"));
        }
        let file = File::from(
            fs::open(
                fd_path(&pin),
                (if final_mode.is_some() {
                    OFlags::RDONLY
                } else {
                    OFlags::RDWR
                }) | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(io_error)?,
        );
        let file = ScopedFlock::lock(file, FlockOperation::NonBlockingLockExclusive)
            .map_err(CopyError::Io)?;
        let stage = Self {
            namespace,
            file,
            identity: saved.payload_identity,
            retained: true,
        };
        stage.verify(final_mode.is_none())?;
        Ok(stage)
    }

    fn retain(&mut self) {
        self.retained = true;
        self.namespace.retain();
    }

    fn cleanup_after_definite_error(&mut self) {
        if self.namespace.verify_name().is_ok()
            && owned_payload(&self.namespace, &self.file, self.identity)
        {
            self.retained = false;
            self.namespace.cleanup_on_drop();
        }
    }

    fn verify(&self, private: bool) -> Result<(), CopyError> {
        self.namespace.verify_name().map_err(CopyError::Io)?;
        let held = observation(&self.file)?;
        let named = fs::statat(
            &self.namespace.directory.fd,
            "payload",
            AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(io_error)?;
        if held.metadata.file != self.identity
            || NamespaceObservation::from_stat(&named) != Some(held)
            || FileType::from_raw_mode(held.mode) != FileType::RegularFile
            || held.uid != rustix::process::geteuid().as_raw()
            || held.links != 1
            || (private && !private_payload(held))
        {
            return Err(stage_error("resumable copy payload binding changed"));
        }
        let directory = fs::openat(
            &self.namespace.directory.fd,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io_error)?;
        let mut count = 0;
        for entry in fs::Dir::read_from(&directory).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            match entry.file_name().to_bytes() {
                b"." | b".." => {}
                b"payload" => count += 1,
                _ => return Err(stage_error("unexpected item in resumable copy namespace")),
            }
        }
        if count != 1 {
            return Err(stage_error("resumable copy payload is missing"));
        }
        Ok(())
    }

    fn checkpoint(&self, source: NamespaceObservation, offset: u64) -> RegularCopyCheckpoint {
        RegularCopyCheckpoint {
            staging_name: self.namespace.name().to_owned(),
            staging_identity: self.namespace.directory.identity(),
            payload_identity: self.identity,
            source,
            synced_bytes: offset,
        }
    }
}

fn private_payload(observed: NamespaceObservation) -> bool {
    FileType::from_raw_mode(observed.mode) == FileType::RegularFile
        && observed.mode & 0o7777 == 0o600
        && observed.uid == rustix::process::geteuid().as_raw()
        && observed.links == 1
}

impl Drop for NamedStage<'_> {
    fn drop(&mut self) {
        if !self.retained {
            remove_owned_payload(&self.namespace, &self.file, self.identity);
        }
    }
}

fn owned_payload(namespace: &Namespace<'_>, file: &File, identity: FileIdentity) -> bool {
    let (Ok(held), Ok(named)) = (
        fs::fstat(file),
        fs::statat(
            &namespace.directory.fd,
            "payload",
            AtFlags::SYMLINK_NOFOLLOW,
        ),
    ) else {
        return false;
    };
    NamespaceObservation::from_stat(&held)
        .zip(NamespaceObservation::from_stat(&named))
        .is_some_and(|(held, named)| {
            held == named
                && held.metadata.file == identity
                && FileType::from_raw_mode(held.mode) == FileType::RegularFile
                && held.uid == rustix::process::geteuid().as_raw()
                && held.links == 1
        })
}

fn remove_owned_payload(namespace: &Namespace<'_>, file: &File, identity: FileIdentity) {
    if namespace.verify_name().is_ok() && owned_payload(namespace, file, identity) {
        let _ = fs::unlinkat(&namespace.directory.fd, "payload", AtFlags::empty());
    }
}

fn read_exact_at(file: &File, buffer: &mut [u8], mut offset: u64) -> Result<(), CopyError> {
    let mut remaining = buffer;
    while !remaining.is_empty() {
        match file.read_at(remaining, offset) {
            Ok(0) => return Err(CopyError::SourceChanged),
            Ok(count) => {
                offset += count as u64;
                remaining = &mut remaining[count..];
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(CopyError::Io(error)),
        }
    }
    Ok(())
}

fn verify_prefix(
    request: &Request<'_>,
    source: &Source,
    stage: &NamedStage<'_>,
    bytes: u64,
    progress: &dyn Fn(CopyProgress),
    private: bool,
) -> Result<(), CopyError> {
    progress(CopyProgress::Verifying);
    stage.verify(private)?;
    let before = observation(&stage.file)?;
    if before.metadata.size < bytes || before.metadata.size > source.witness.metadata.size {
        return Err(stage_error("saved copy prefix length is invalid"));
    }
    let mut expected = vec![0; 128 * 1024];
    let mut actual = vec![0; 128 * 1024];
    let mut offset = 0;
    while offset < bytes {
        check(request.cancel)?;
        let count = (bytes - offset).min(expected.len() as u64) as usize;
        read_exact_at(&source.file, &mut expected[..count], offset)?;
        read_exact_at(&stage.file, &mut actual[..count], offset)?;
        if expected[..count] != actual[..count] {
            return Err(stage_error("saved copy prefix differs from source"));
        }
        offset += count as u64;
    }
    source.verify(request)?;
    request.verify_routes()?;
    stage.verify(private)?;
    if observation(&stage.file)? != before {
        return Err(stage_error("saved copy prefix changed during verification"));
    }
    Ok(())
}

fn dense_range(
    request: &Request<'_>,
    source: &File,
    output: &File,
    start: u64,
    end: u64,
    total: u64,
    progress: &dyn Fn(CopyProgress),
) -> Result<(), CopyError> {
    let mut buffer = vec![0; 128 * 1024];
    let mut offset = start;
    while offset < end {
        check(request.cancel)?;
        let count = (end - offset).min(buffer.len() as u64) as usize;
        read_exact_at(source, &mut buffer[..count], offset)?;
        request.verify_routes()?;
        output
            .write_all_at(&buffer[..count], offset)
            .map_err(CopyError::Io)?;
        offset += count as u64;
        progress(CopyProgress::Staging {
            completed: offset,
            total,
        });
    }
    Ok(())
}

fn copy_range(
    request: &Request<'_>,
    source: &File,
    output: &File,
    start: u64,
    end: u64,
    total: u64,
    progress: &dyn Fn(CopyProgress),
) -> Result<(), CopyError> {
    check(request.cancel)?;
    request.verify_routes()?;
    output.set_len(end).map_err(CopyError::Io)?;
    let mut cursor = start;
    while cursor < end {
        check(request.cancel)?;
        let data = match fs::seek(source, SeekFrom::Data(cursor)) {
            Ok(data) if data >= cursor && data < total => data,
            Ok(_) => return Err(CopyError::SourceChanged),
            Err(Errno::NXIO) => break,
            Err(error) if sparse_seek_unsupported(error) => {
                return dense_range(request, source, output, start, end, total, progress);
            }
            Err(error) => return Err(io_error(error)),
        };
        if data >= end {
            break;
        }
        let hole = match fs::seek(source, SeekFrom::Hole(data)) {
            Ok(hole) if hole > data && hole <= total => hole,
            Ok(_) | Err(Errno::NXIO) => return Err(CopyError::SourceChanged),
            Err(error) if sparse_seek_unsupported(error) => {
                return dense_range(request, source, output, start, end, total, progress);
            }
            Err(error) => return Err(io_error(error)),
        };
        let limit = hole.min(end);
        dense_range(request, source, output, data, limit, total, progress)?;
        cursor = limit;
    }
    progress(CopyProgress::Staging {
        completed: end,
        total,
    });
    Ok(())
}

fn vacant(request: &Request<'_>) -> Result<(), CopyError> {
    request.verify_route(request.target, request.destination.displayed_parent)?;
    match fs::statat(
        &request.target.fd,
        request.destination.name,
        AtFlags::SYMLINK_NOFOLLOW,
    ) {
        Err(Errno::NOENT) => Ok(()),
        Ok(_) => Err(CopyError::DestinationExists),
        Err(error) => Err(io_error(error)),
    }
}

fn save_prefix(
    request: &Request<'_>,
    source: &Source,
    stage: &mut NamedStage<'_>,
    offset: u64,
    callbacks: RegularCopyCallbacks<'_>,
) -> Result<(), CopyError> {
    check(request.cancel)?;
    request.verify_routes()?;
    source.verify(request)?;
    stage.verify(true)?;
    stage.file.sync_all().map_err(CopyError::Io)?;
    source.verify(request)?;
    request.verify_routes()?;
    stage.verify(true)?;
    stage.retain();
    (callbacks.checkpoint)(&stage.checkpoint(source.witness, offset))
        .map_err(CopyError::ProgressCheckpoint)?;
    check(request.cancel)?;
    source.verify(request)?;
    request.verify_routes()?;
    stage.verify(true)
}

fn run(
    request: Request<'_>,
    saved: Option<&RegularCopyCheckpoint>,
    callbacks: RegularCopyCallbacks<'_>,
    granule: u64,
) -> Result<DurableCopyReceipt, CopyError> {
    check(request.cancel)?;
    (callbacks.progress)(CopyProgress::Preparing);
    if !crate::mkdir::single_name(request.source.name)
        || !crate::mkdir::single_name(request.destination.name)
        || granule == 0
    {
        return Err(CopyError::InvalidName);
    }
    vacant(&request)?;
    let source = Source::open(&request)?;
    if saved.is_some_and(|saved| {
        saved.source != source.witness
            || saved.synced_bytes > source.witness.metadata.size
            || saved.payload_identity == source.witness.metadata.file
    }) {
        return Err(CopyError::SourceChanged);
    }
    let mut stage = match saved {
        Some(saved) => NamedStage::reopen(request.target, saved)?,
        None => {
            let stage = NamedStage::create(request.target)?;
            let establish = (|| {
                stage.verify(true)?;
                stage.file.sync_all().map_err(CopyError::Io)?;
                stage
                    .namespace
                    .directory
                    .sync_entries()
                    .map_err(CopyError::Io)?;
                request.target.sync_entries().map_err(CopyError::Io)?;
                Ok::<_, CopyError>(())
            })();
            if let Err(error) = establish {
                return Err(CopyError::StagingUnavailable(io::Error::other(
                    error.to_string(),
                )));
            }
            stage
        }
    };
    if stage.identity == source.witness.metadata.file {
        return Err(CopyError::SourceChanged);
    }
    let mut publishing = false;
    let result = copy_stage_work(
        &request,
        &source,
        &mut stage,
        saved,
        callbacks,
        granule,
        &mut publishing,
    );
    if let Err(error) = &result
        && !request.retain_on_error
        && (publishing
            || (!request.resuming
                && matches!(
                    error,
                    CopyError::Cancelled
                        | CopyError::SourceChanged
                        | CopyError::ParentChanged
                        | CopyError::DestinationExists
                )))
    {
        stage.cleanup_after_definite_error();
    }
    result
}

fn copy_stage_work(
    request: &Request<'_>,
    source: &Source,
    stage: &mut NamedStage<'_>,
    saved: Option<&RegularCopyCheckpoint>,
    callbacks: RegularCopyCallbacks<'_>,
    granule: u64,
    publishing: &mut bool,
) -> Result<DurableCopyReceipt, CopyError> {
    let mut offset = saved.map_or(0, |saved| saved.synced_bytes);
    if saved.is_some() {
        verify_prefix(request, source, stage, offset, callbacks.progress, true)?;
        check(request.cancel)?;
        request.verify_routes()?;
        stage.verify(true)?;
        stage.file.set_len(offset).map_err(CopyError::Io)?;
    }
    save_prefix(request, source, stage, offset, callbacks)?;
    let total = source.witness.metadata.size;
    (callbacks.progress)(CopyProgress::Staging {
        completed: offset,
        total,
    });
    while offset < total {
        let end = offset.saturating_add(granule).min(total);
        copy_range(
            request,
            &source.file,
            &stage.file,
            offset,
            end,
            total,
            callbacks.progress,
        )?;
        offset = end;
        save_prefix(request, source, stage, offset, callbacks)?;
    }
    let mut extra = [0];
    if source
        .file
        .read_at(&mut extra, total)
        .map_err(CopyError::Io)?
        != 0
    {
        return Err(CopyError::SourceChanged);
    }
    source.verify(request)?;
    vacant(request)?;
    stage.verify(true)?;
    check(request.cancel)?;
    (callbacks.progress)(CopyProgress::Finalizing);
    (callbacks.before_publish)(stage.identity).map_err(CopyError::PublicationCheckpoint)?;
    *publishing = true;
    check(request.cancel)?;
    source.verify(request)?;
    vacant(request)?;
    stage.verify(true)?;
    request.verify_routes()?;
    publish_stage(request, source, stage, callbacks)
}

fn publish_stage(
    request: &Request<'_>,
    source: &Source,
    stage: &mut NamedStage<'_>,
    callbacks: RegularCopyCallbacks<'_>,
) -> Result<DurableCopyReceipt, CopyError> {
    let total = source.witness.metadata.size;
    preserve_metadata(&stage.file, &source.before).map_err(CopyError::Io)?;
    request.verify_routes()?;
    stage.file.sync_all().map_err(CopyError::Io)?;
    source.verify(request)?;
    request.verify_routes()?;
    stage.verify(false)?;
    check(request.cancel)?;
    let publication = stage
        .namespace
        .publish_payload(&stage.file, request.destination.name);
    let evidence = match publication {
        Err(Errno::EXIST) => return Err(CopyError::DestinationExists),
        Err(error) => DurableCopyEvidence::PublicationUnconfirmed(error.into()),
        Ok(()) => {
            let confirmation = (|| {
                request
                    .verify_routes()
                    .map_err(|error| io::Error::other(error.to_string()))?;
                let before = observe_linked_copy(
                    request.target,
                    request.destination.displayed_parent,
                    request.destination.name,
                    &stage.file,
                )
                .ok_or_else(|| io::Error::other("published copy identity unavailable"))?;
                stage.namespace.directory.sync_entries()?;
                request.target.sync_entries()?;
                request
                    .verify_routes()
                    .map_err(|error| io::Error::other(error.to_string()))?;
                if observe_linked_copy(
                    request.target,
                    request.destination.displayed_parent,
                    request.destination.name,
                    &stage.file,
                ) != Some(before)
                {
                    return Err(io::Error::other("published copy changed during sync"));
                }
                if let Some(after_sync) = callbacks.after_sync {
                    let witness = observation(&stage.file)
                        .map_err(|error| io::Error::other(error.to_string()))?;
                    let named = fs::statat(
                        &request.target.fd,
                        request.destination.name,
                        AtFlags::SYMLINK_NOFOLLOW,
                    )?;
                    if NamespaceObservation::from_stat(&named) != Some(witness) {
                        return Err(io::Error::other("synced output binding changed"));
                    }
                    if witness.metadata != before {
                        return Err(io::Error::other("synced output witness changed"));
                    }
                    after_sync(witness)?;
                }
                Ok(before)
            })();
            match confirmation {
                Ok(observation) => DurableCopyEvidence::Synced(observation),
                Err(error) => DurableCopyEvidence::PublishedUnconfirmed(error),
            }
        }
    };
    if matches!(evidence, DurableCopyEvidence::Synced(_)) && stage.namespace.remove_empty().is_ok()
    {
        let _ = request.target.sync_entries();
    }
    Ok(DurableCopyReceipt {
        bytes: total,
        identity: stage.identity,
        evidence,
    })
}

fn continue_published_regular(
    request: &Request<'_>,
    source: &Source,
    saved: &RegularCopyCheckpoint,
    callbacks: RegularCopyCallbacks<'_>,
) -> Result<DurableCopyReceipt, CopyError> {
    use std::os::unix::ffi::OsStrExt;
    if !crate::mkdir::single_name(&saved.staging_name)
        || saved.staging_name.len() > 255
        || !saved
            .staging_name
            .as_bytes()
            .starts_with(b".jwm-files-part-")
        || saved.staging_identity.device != request.target.identity().device
        || saved.payload_identity.device != request.target.identity().device
    {
        return Err(CopyError::InvalidName);
    }
    let namespace = match fs::statat(
        &request.target.fd,
        &saved.staging_name,
        AtFlags::SYMLINK_NOFOLLOW,
    ) {
        Err(Errno::NOENT) => None,
        Ok(_) => Some(Namespace::open_retained(
            request.target,
            &saved.staging_name,
            saved.staging_identity,
        )?),
        Err(error) => return Err(io_error(error)),
    };
    let pin = fs::openat2(
        &request.target.fd,
        request.destination.name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        fs::ResolveFlags::BENEATH | fs::ResolveFlags::NO_SYMLINKS | fs::ResolveFlags::NO_XDEV,
    )
    .map_err(io_error)?;
    let before = observation(&pin)?;
    if before.metadata.file != saved.payload_identity
        || FileType::from_raw_mode(before.mode) != FileType::RegularFile
        || before.uid != rustix::process::geteuid().as_raw()
        || before.links != 1
        || before.mode & 0o7777 != source.witness.mode & 0o777
        || before.metadata.size != source.witness.metadata.size
        || before.metadata.mtime_seconds != source.witness.metadata.mtime_seconds
        || before.metadata.mtime_nanos != source.witness.metadata.mtime_nanos
    {
        return Err(stage_error("published regular payload changed"));
    }
    let file = File::from(
        fs::open(
            fd_path(&pin),
            OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io_error)?,
    );
    let file =
        ScopedFlock::lock(file, FlockOperation::NonBlockingLockExclusive).map_err(CopyError::Io)?;
    let verify = || -> Result<(), CopyError> {
        request.verify_routes()?;
        source.verify(request)?;
        if observation(&pin)? != before
            || observation(&file)? != before
            || NamespaceObservation::from_stat(
                &fs::statat(
                    &request.target.fd,
                    request.destination.name,
                    AtFlags::SYMLINK_NOFOLLOW,
                )
                .map_err(io_error)?,
            ) != Some(before)
        {
            return Err(stage_error("published regular binding changed"));
        }
        if let Some(namespace) = &namespace {
            namespace.verify_name().map_err(CopyError::Io)?;
            let route = fs::openat2(
                &request.target.fd,
                &saved.staging_name,
                OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
                fs::ResolveFlags::BENEATH
                    | fs::ResolveFlags::NO_SYMLINKS
                    | fs::ResolveFlags::NO_XDEV,
            )
            .map_err(io_error)?;
            if fs::fstat(&route).map_err(io_error)?.st_ino != saved.staging_identity.inode {
                return Err(stage_error("published regular wrapper changed"));
            }
            let fd = fs::openat(
                &namespace.directory.fd,
                ".",
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(io_error)?;
            for entry in fs::Dir::read_from(&fd).map_err(io_error)? {
                if !matches!(
                    entry.map_err(io_error)?.file_name().to_bytes(),
                    b"." | b".."
                ) {
                    return Err(stage_error("published regular wrapper is not empty"));
                }
            }
        } else {
            match fs::statat(
                &request.target.fd,
                &saved.staging_name,
                AtFlags::SYMLINK_NOFOLLOW,
            ) {
                Err(Errno::NOENT) => {}
                _ => return Err(stage_error("absent regular wrapper reappeared")),
            }
        }
        Ok(())
    };
    verify()?;
    (callbacks.progress)(CopyProgress::Verifying);
    let mut expected = vec![0; 128 * 1024];
    let mut actual = vec![0; 128 * 1024];
    let mut offset = 0;
    while offset < saved.synced_bytes {
        check(request.cancel)?;
        let count = (saved.synced_bytes - offset).min(expected.len() as u64) as usize;
        read_exact_at(&source.file, &mut expected[..count], offset)?;
        read_exact_at(&file, &mut actual[..count], offset)?;
        if expected[..count] != actual[..count] {
            return Err(stage_error(
                "published regular payload differs from original source",
            ));
        }
        offset += count as u64;
    }
    verify()?;
    (callbacks.before_publish)(saved.payload_identity).map_err(CopyError::PublicationCheckpoint)?;
    let confirmed = (|| -> io::Result<()> {
        check(request.cancel).map_err(|error| io::Error::other(error.to_string()))?;
        verify().map_err(|error| io::Error::other(error.to_string()))?;
        file.sync_all()?;
        if let Some(namespace) = &namespace {
            namespace.directory.sync_entries()?;
        }
        request.target.sync_entries()?;
        verify().map_err(|error| io::Error::other(error.to_string()))?;
        if let Some(after_sync) = callbacks.after_sync {
            after_sync(before)?;
        }
        Ok(())
    })();
    let evidence = match confirmed {
        Ok(()) => DurableCopyEvidence::Synced(before.metadata),
        Err(error) => DurableCopyEvidence::PublishedUnconfirmed(error),
    };
    // No surviving payload can establish ownership for empty-wrapper cleanup
    // after a restart. Leave an observed wrapper untouched.
    Ok(DurableCopyReceipt {
        bytes: saved.synced_bytes,
        identity: saved.payload_identity,
        evidence,
    })
}

impl DirectoryHandle {
    /// Start a member copy whose enclosing tree journal owns its staged payload.
    pub(crate) fn copy_regular_retaining_stage(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        cancel: &crate::Cancellation,
        callbacks: RegularCopyCallbacks<'_>,
    ) -> Result<DurableCopyReceipt, CopyError> {
        run(
            Request {
                target: self,
                source,
                destination,
                cancel,
                resuming: false,
                retain_on_error: true,
            },
            None,
            callbacks,
            REGULAR_COPY_SYNC_BYTES,
        )
    }

    /// Continue an explicitly authorized, already gated full named stage.
    /// This does not establish whether any earlier publication succeeded.
    pub fn continue_regular_copy_publication(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        saved: &RegularCopyCheckpoint,
        cancel: &crate::Cancellation,
        callbacks: RegularCopyCallbacks<'_>,
    ) -> Result<DurableCopyReceipt, CopyError> {
        let request = Request {
            target: self,
            source,
            destination,
            cancel,
            resuming: true,
            retain_on_error: false,
        };
        check(cancel)?;
        if !crate::mkdir::single_name(request.source.name)
            || !crate::mkdir::single_name(request.destination.name)
        {
            return Err(CopyError::InvalidName);
        }
        request.verify_routes()?;
        let source = Source::open(&request)?;
        if saved.source != source.witness
            || saved.synced_bytes != source.witness.metadata.size
            || saved.payload_identity == source.witness.metadata.file
        {
            return Err(CopyError::SourceChanged);
        }
        match fs::statat(
            &self.fd,
            request.destination.name,
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(_) => return continue_published_regular(&request, &source, saved, callbacks),
            Err(Errno::NOENT) => {}
            Err(error) => return Err(io_error(error)),
        }
        let mut stage = NamedStage::reopen_mode(self, saved, Some(source.witness.mode & 0o777))?;
        if observation(&stage.file)?.metadata.size != saved.synced_bytes {
            return Err(stage_error("gated payload length changed"));
        }
        verify_prefix(
            &request,
            &source,
            &stage,
            saved.synced_bytes,
            callbacks.progress,
            false,
        )?;
        check(cancel)?;
        request.verify_routes()?;
        source.verify(&request)?;
        vacant(&request)?;
        stage.verify(false)?;
        let verified_stage = observation(&stage.file)?;
        (callbacks.before_publish)(stage.identity).map_err(CopyError::PublicationCheckpoint)?;
        check(cancel)?;
        request.verify_routes()?;
        source.verify(&request)?;
        vacant(&request)?;
        stage.verify(false)?;
        if observation(&stage.file)? != verified_stage {
            return Err(stage_error("gated payload changed after verification"));
        }
        publish_stage(&request, &source, &mut stage, callbacks)
    }

    /// Start a replacement attempt whose first checkpoint is durably adopted
    /// by the caller. Preserve that bound stage on subsequent refusal or cancel.
    pub fn restage_regular_copy(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        cancel: &crate::Cancellation,
        callbacks: RegularCopyCallbacks<'_>,
    ) -> Result<DurableCopyReceipt, CopyError> {
        run(
            Request {
                target: self,
                source,
                destination,
                cancel,
                resuming: true,
                retain_on_error: true,
            },
            None,
            callbacks,
            REGULAR_COPY_SYNC_BYTES,
        )
    }
    /// Resume a replacement attempt without discarding its durable evidence
    /// after a post-gate conflict or cancellation.
    pub fn resume_restaged_regular_copy(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        saved: &RegularCopyCheckpoint,
        cancel: &crate::Cancellation,
        callbacks: RegularCopyCallbacks<'_>,
    ) -> Result<DurableCopyReceipt, CopyError> {
        run(
            Request {
                target: self,
                source,
                destination,
                cancel,
                resuming: true,
                retain_on_error: true,
            },
            Some(saved),
            callbacks,
            REGULAR_COPY_SYNC_BYTES,
        )
    }

    pub fn copy_regular_resumable(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        cancel: &crate::Cancellation,
        callbacks: RegularCopyCallbacks<'_>,
    ) -> Result<DurableCopyReceipt, CopyError> {
        run(
            Request {
                target: self,
                source,
                destination,
                cancel,
                resuming: false,
                retain_on_error: false,
            },
            None,
            callbacks,
            REGULAR_COPY_SYNC_BYTES,
        )
    }

    pub fn resume_regular_copy(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        saved: &RegularCopyCheckpoint,
        cancel: &crate::Cancellation,
        callbacks: RegularCopyCallbacks<'_>,
    ) -> Result<DurableCopyReceipt, CopyError> {
        run(
            Request {
                target: self,
                source,
                destination,
                cancel,
                resuming: true,
                retain_on_error: false,
            },
            Some(saved),
            callbacks,
            REGULAR_COPY_SYNC_BYTES,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        fs as files,
        os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    const GRANULE: u64 = 4096;
    struct Fixture {
        root: PathBuf,
        source_path: PathBuf,
        target_path: PathBuf,
        source: DirectoryHandle,
        target: DirectoryHandle,
    }
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "jwm-resume-core-{}-{stamp}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            files::DirBuilder::new().mode(0o700).create(&root).unwrap();
            let source_path = root.join("from");
            let target_path = root.join("to");
            for path in [&source_path, &target_path] {
                files::DirBuilder::new().mode(0o700).create(path).unwrap();
            }
            let source = DirectoryHandle::open(&source_path).unwrap();
            let target = DirectoryHandle::open(&target_path).unwrap();
            Self {
                root,
                source_path,
                target_path,
                source,
                target,
            }
        }
        fn input(&self) -> PathBuf {
            self.source_path.join("input")
        }
        fn output(&self) -> PathBuf {
            self.target_path.join("output")
        }
        fn payload(&self, saved: &RegularCopyCheckpoint) -> PathBuf {
            self.target_path.join(&saved.staging_name).join("payload")
        }
        fn request<'a>(&'a self, cancel: &'a crate::Cancellation, resuming: bool) -> Request<'a> {
            let source = files::symlink_metadata(self.input()).unwrap();
            Request {
                target: &self.target,
                source: CopySource {
                    parent: &self.source,
                    displayed_parent: &self.source_path,
                    name: std::ffi::OsStr::new("input"),
                    expected_file: FileIdentity {
                        device: source.dev(),
                        inode: source.ino(),
                    },
                },
                destination: CopyDestination {
                    displayed_parent: &self.target_path,
                    name: std::ffi::OsStr::new("output"),
                },
                cancel,
                resuming,
                retain_on_error: false,
            }
        }
        fn pause(&self, offset: u64) -> RegularCopyCheckpoint {
            let saved = RefCell::new(None);
            let cancel = crate::Cancellation::default();
            let result = run(
                self.request(&cancel, false),
                None,
                RegularCopyCallbacks {
                    after_sync: None,
                    progress: &|_| {},
                    checkpoint: &|checkpoint| {
                        *saved.borrow_mut() = Some(checkpoint.clone());
                        if checkpoint.synced_bytes == offset {
                            Err(io::Error::other("simulated stopped ledger acknowledgment"))
                        } else {
                            Ok(())
                        }
                    },
                    before_publish: &|_| panic!("pause must precede publication"),
                },
                GRANULE,
            );
            assert!(matches!(result, Err(CopyError::ProgressCheckpoint(_))));
            saved.into_inner().unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = files::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn resumed_sparse_copy_preserves_holes_and_reuses_the_saved_payload_inode() {
        let fixture = Fixture::new();
        let source = File::create(fixture.input()).unwrap();
        source.set_len(4 * GRANULE + 17).unwrap();
        source.write_all_at(b"first", 0).unwrap();
        source.write_all_at(b"last", 4 * GRANULE + 10).unwrap();
        source.sync_all().unwrap();
        let expected = files::read(fixture.input()).unwrap();
        let saved = fixture.pause(GRANULE);
        let payload = files::OpenOptions::new()
            .write(true)
            .open(fixture.payload(&saved))
            .unwrap();
        payload
            .write_all_at(b"uncommitted wrong tail", saved.synced_bytes)
            .unwrap();
        let cancel = crate::Cancellation::default();
        let receipt = run(
            fixture.request(&cancel, true),
            Some(&saved),
            RegularCopyCallbacks {
                after_sync: None,
                progress: &|_| {},
                checkpoint: &|checkpoint| {
                    assert_eq!(checkpoint.payload_identity, saved.payload_identity);
                    Ok(())
                },
                before_publish: &|identity| {
                    assert_eq!(identity, saved.payload_identity);
                    Ok(())
                },
            },
            GRANULE,
        )
        .unwrap();
        assert!(matches!(receipt.evidence, DurableCopyEvidence::Synced(_)));
        assert_eq!(receipt.identity, saved.payload_identity);
        assert_eq!(files::read(fixture.output()).unwrap(), expected);
        let input = files::metadata(fixture.input()).unwrap();
        let output = files::metadata(fixture.output()).unwrap();
        assert!(
            input.blocks() * 512 < input.len(),
            "fixture must expose real sparse holes"
        );
        assert!(
            output.blocks() <= input.blocks() + 8,
            "resume must not materialize checkpointed or new holes"
        );
        assert!(!fixture.target_path.join(&saved.staging_name).exists());
    }

    #[test]
    fn corrupted_prefix_and_parent_aliases_refuse_without_trimming_or_replacing_the_stage() {
        for variant in 0..3 {
            let fixture = Fixture::new();
            files::write(fixture.input(), vec![0x3b; 3 * GRANULE as usize + 17]).unwrap();
            let saved = fixture.pause(GRANULE);
            let payload_path = fixture.payload(&saved);
            let payload = files::OpenOptions::new()
                .write(true)
                .open(&payload_path)
                .unwrap();
            payload
                .write_all_at(b"uncommitted tail", saved.synced_bytes)
                .unwrap();
            if variant == 0 {
                payload.write_all_at(b"corrupt", 11).unwrap();
            }
            let before = files::read(&payload_path).unwrap();
            let changed = Cell::new(false);
            let cancel = crate::Cancellation::default();
            let result = run(
                fixture.request(&cancel, true),
                Some(&saved),
                RegularCopyCallbacks {
                    after_sync: None,
                    progress: &|phase| {
                        if variant != 0
                            && phase == CopyProgress::Verifying
                            && !changed.replace(true)
                        {
                            let parent = if variant == 1 {
                                &fixture.source_path
                            } else {
                                &fixture.target_path
                            };
                            let held = fixture.root.join("held-parent");
                            files::rename(parent, &held).unwrap();
                            symlink(&held, parent).unwrap();
                        }
                    },
                    checkpoint: &|_| {
                        panic!("an invalid saved prefix or route cannot be acknowledged")
                    },
                    before_publish: &|_| panic!("an invalid resume cannot publish"),
                },
                GRANULE,
            );
            assert!(result.is_err());
            if variant != 0 {
                assert!(changed.get());
            }
            assert_eq!(files::read(&payload_path).unwrap(), before);
            let current = files::metadata(&payload_path).unwrap();
            assert_eq!(
                (current.dev(), current.ino()),
                (saved.payload_identity.device, saved.payload_identity.inode)
            );
            assert!(!fixture.output().exists());
        }
    }

    #[test]
    fn fully_checkpointed_readonly_source_keeps_stage_private_until_the_publish_gate() {
        let fixture = Fixture::new();
        let expected = vec![0xa7; 2 * GRANULE as usize + 17];
        files::write(fixture.input(), &expected).unwrap();
        files::set_permissions(fixture.input(), files::Permissions::from_mode(0o444)).unwrap();
        let saved = fixture.pause(expected.len() as u64);
        assert_eq!(
            files::metadata(fixture.payload(&saved)).unwrap().mode() & 0o7777,
            0o600
        );
        let cancel = crate::Cancellation::default();
        let gated = Cell::new(false);
        let receipt = run(
            fixture.request(&cancel, true),
            Some(&saved),
            RegularCopyCallbacks {
                after_sync: None,
                progress: &|_| {},
                checkpoint: &|checkpoint| {
                    assert_eq!(checkpoint.synced_bytes, expected.len() as u64);
                    Ok(())
                },
                before_publish: &|identity| {
                    assert_eq!(identity, saved.payload_identity);
                    assert_eq!(
                        files::metadata(fixture.payload(&saved)).unwrap().mode() & 0o7777,
                        0o600
                    );
                    gated.set(true);
                    Ok(())
                },
            },
            GRANULE,
        )
        .unwrap();
        assert!(gated.get());
        assert!(matches!(receipt.evidence, DurableCopyEvidence::Synced(_)));
        assert_eq!(files::read(fixture.output()).unwrap(), expected);
        assert_eq!(
            files::metadata(fixture.output()).unwrap().mode() & 0o7777,
            0o444
        );
        assert!(!fixture.target_path.join(&saved.staging_name).exists());
    }
    #[test]
    fn gated_readonly_stage_continues_without_prefix_callbacks_and_sync_ack_failure_is_uncertain() {
        let fixture = Fixture::new();
        files::write(fixture.input(), vec![0x5a; GRANULE as usize + 23]).unwrap();
        files::set_permissions(fixture.input(), files::Permissions::from_mode(0o444)).unwrap();
        let saved = fixture.pause(GRANULE + 23);
        files::set_permissions(
            fixture.payload(&saved),
            files::Permissions::from_mode(0o444),
        )
        .unwrap();
        let cancel = crate::Cancellation::default();
        let request = fixture.request(&cancel, true);
        let called = Cell::new(false);
        let receipt = fixture
            .target
            .continue_regular_copy_publication(
                request.source,
                request.destination,
                &saved,
                &cancel,
                RegularCopyCallbacks {
                    progress: &|_| {},
                    checkpoint: &|_| panic!("gated continuation must not rewrite prefix history"),
                    before_publish: &|identity| {
                        assert_eq!(identity, saved.payload_identity);
                        Ok(())
                    },
                    after_sync: Some(&|witness| {
                        called.set(true);
                        assert_eq!(witness.metadata.file, saved.payload_identity);
                        assert!(fixture.target_path.join(&saved.staging_name).is_dir());
                        Err(io::Error::other("proof ledger unavailable"))
                    }),
                },
            )
            .unwrap();
        assert!(called.get());
        assert!(matches!(
            receipt.evidence,
            DurableCopyEvidence::PublishedUnconfirmed(_)
        ));
        assert!(fixture.target_path.join(&saved.staging_name).is_dir());
        assert_eq!(
            files::read(fixture.output()).unwrap(),
            files::read(fixture.input()).unwrap()
        );
    }

    #[test]
    fn gated_continuation_refusal_preserves_exact_stage_and_never_publishes() {
        for corrupt in [false, true] {
            let fixture = Fixture::new();
            files::write(fixture.input(), vec![0x5a; GRANULE as usize + 23]).unwrap();
            let saved = fixture.pause(GRANULE + 23);
            if corrupt {
                files::OpenOptions::new()
                    .write(true)
                    .open(fixture.payload(&saved))
                    .unwrap()
                    .write_all_at(b"wrong", 0)
                    .unwrap();
            }
            let before = files::read(fixture.payload(&saved)).unwrap();
            let cancel = crate::Cancellation::default();
            let request = fixture.request(&cancel, true);
            let result = fixture.target.continue_regular_copy_publication(
                request.source,
                request.destination,
                &saved,
                &cancel,
                RegularCopyCallbacks {
                    progress: &|_| {},
                    checkpoint: &|_| panic!("no prefix checkpoint"),
                    before_publish: &|_| {
                        assert!(!corrupt);
                        Err(io::Error::other("refused gate"))
                    },
                    after_sync: Some(&|_| panic!("no publication")),
                },
            );
            assert!(result.is_err());
            assert!(!fixture.output().exists());
            assert_eq!(files::read(fixture.payload(&saved)).unwrap(), before);
            assert_eq!(
                files::metadata(fixture.payload(&saved)).unwrap().ino(),
                saved.payload_identity.inode
            );
        }
    }
    #[test]
    fn gated_already_published_regular_copy_accepts_only_missing_or_exact_empty_wrapper() {
        for replaced in [false, true] {
            let fixture = Fixture::new();
            let bytes = vec![0x6b; 2 * GRANULE as usize + 17];
            files::write(fixture.input(), &bytes).unwrap();
            let saved = fixture.pause(bytes.len() as u64);
            let cancel = crate::Cancellation::default();
            let request = fixture.request(&cancel, true);
            let first = fixture
                .target
                .resume_regular_copy(
                    request.source,
                    request.destination,
                    &saved,
                    &cancel,
                    RegularCopyCallbacks {
                        progress: &|_| {},
                        checkpoint: &|_| Ok(()),
                        before_publish: &|_| Ok(()),
                        after_sync: Some(&|_| Err(io::Error::other("proof acknowledgement cut"))),
                    },
                )
                .unwrap();
            assert!(matches!(
                first.evidence,
                DurableCopyEvidence::PublishedUnconfirmed(_)
            ));
            let wrapper = fixture.target_path.join(&saved.staging_name);
            files::remove_dir(&wrapper).unwrap();
            if replaced {
                files::DirBuilder::new()
                    .mode(0o700)
                    .create(&wrapper)
                    .unwrap();
                files::write(wrapper.join("foreign"), b"retain").unwrap();
            }
            let request = fixture.request(&cancel, true);
            let confirmed = Cell::new(false);
            let result = fixture.target.continue_regular_copy_publication(
                request.source,
                request.destination,
                &saved,
                &cancel,
                RegularCopyCallbacks {
                    progress: &|_| {},
                    checkpoint: &|_| panic!("no new prefix"),
                    before_publish: &|identity| {
                        assert!(!replaced);
                        assert_eq!(identity, saved.payload_identity);
                        Ok(())
                    },
                    after_sync: Some(&|output| {
                        confirmed.set(true);
                        assert_eq!(output.metadata.file, saved.payload_identity);
                        Ok(())
                    }),
                },
            );
            if replaced {
                assert!(result.is_err());
                assert!(!confirmed.get());
                assert_eq!(files::read(wrapper.join("foreign")).unwrap(), b"retain");
            } else {
                assert!(matches!(
                    result.unwrap().evidence,
                    DurableCopyEvidence::Synced(_)
                ));
                assert!(confirmed.get());
                assert!(!wrapper.exists());
            }
            assert_eq!(files::read(fixture.output()).unwrap(), bytes);
            assert_eq!(
                files::metadata(fixture.output()).unwrap().ino(),
                saved.payload_identity.inode
            );
        }
    }
    #[test]
    fn fresh_and_resumed_replacement_stages_survive_post_gate_conflict_or_cancel() {
        for variant in 0..3 {
            let f = Fixture::new();
            let bytes = vec![0x6c; 2 * GRANULE as usize + 17];
            files::write(f.input(), &bytes).unwrap();
            let partial = if variant == 1 {
                Some(f.pause(GRANULE))
            } else {
                None
            };
            let saved = RefCell::new(None);
            let cancel = crate::Cancellation::default();
            let request = f.request(&cancel, true);
            let callbacks = RegularCopyCallbacks {
                progress: &|_| {},
                checkpoint: &|stage| {
                    *saved.borrow_mut() = Some(stage.clone());
                    Ok(())
                },
                before_publish: &|_| {
                    if variant == 2 {
                        cancel.cancel();
                    } else {
                        files::write(f.output(), b"foreign final").unwrap();
                    }
                    Ok(())
                },
                after_sync: None,
            };
            let result = if let Some(partial) = &partial {
                f.target.resume_restaged_regular_copy(
                    request.source,
                    request.destination,
                    partial,
                    &cancel,
                    callbacks,
                )
            } else {
                f.target.restage_regular_copy(
                    request.source,
                    request.destination,
                    &cancel,
                    callbacks,
                )
            };
            assert!(matches!(
                result,
                Err(CopyError::DestinationExists | CopyError::Cancelled)
            ));
            let saved = saved.into_inner().unwrap();
            assert_eq!(saved.synced_bytes, bytes.len() as u64);
            assert_eq!(files::read(f.payload(&saved)).unwrap(), bytes);
            if variant != 2 {
                assert_eq!(files::read(f.output()).unwrap(), b"foreign final");
                files::remove_file(f.output()).unwrap();
            }
            let fresh_cancel = crate::Cancellation::default();
            let request = f.request(&fresh_cancel, true);
            let receipt = f
                .target
                .continue_regular_copy_publication(
                    request.source,
                    request.destination,
                    &saved,
                    &fresh_cancel,
                    RegularCopyCallbacks {
                        progress: &|_| {},
                        checkpoint: &|_| panic!("gated continuation must preserve its prefix"),
                        before_publish: &|_| Ok(()),
                        after_sync: None,
                    },
                )
                .unwrap();
            assert!(matches!(receipt.evidence, DurableCopyEvidence::Synced(_)));
            assert_eq!(receipt.identity, saved.payload_identity);
            assert_eq!(files::read(f.output()).unwrap(), bytes);
        }
    }
}
