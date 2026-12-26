//! Staged, no-replace copies of one regular local file.
use crate::copy_names::{COPY_NAMES, sibling_copy_name};
use crate::{
    Cancellation, CopyJournalRecord, CopyJournalReservation, CopyJournalState, CopyObservation,
    DirectoryHandle, FileIdentity, prepare_copy_journal, prepare_managed_copy_journal,
};
use rustix::{
    fd::AsRawFd,
    fs::{self, AtFlags, FileType, Mode, OFlags, SeekFrom, Stat},
    io::Errno,
};
use std::{
    ffi::{OsStr, OsString},
    fmt,
    fs::File,
    io,
    io::{Read, Write},
    path::Path,
};

mod portable;
mod resumable;
mod streamed;
pub(crate) use portable::{Namespace, Staging, preserve_metadata};
pub use resumable::{REGULAR_COPY_SYNC_BYTES, RegularCopyCallbacks, RegularCopyCheckpoint};
pub use streamed::StagedRegularFile;
pub(crate) type PublicationCheckpoint<'a> = &'a dyn Fn(&OsStr, FileIdentity) -> io::Result<()>;

#[cfg(test)]
pub(crate) mod publication_probe {
    use std::{cell::RefCell, ffi::OsStr};

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum Point {
        Before,
        After,
    }

    type Probe = Box<dyn FnMut(Point, &OsStr)>;
    thread_local! {
        static ACTIVE: RefCell<Option<Probe>> = const { RefCell::new(None) };
    }

    pub(crate) fn with_probe<T>(
        probe: impl FnMut(Point, &OsStr) + 'static,
        run: impl FnOnce() -> T,
    ) -> T {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                ACTIVE.with(|cell| cell.borrow_mut().take());
            }
        }
        ACTIVE.with(|cell| {
            let mut slot = cell.borrow_mut();
            assert!(slot.is_none(), "only one test probe per thread");
            *slot = Some(Box::new(probe));
        });
        let _reset = Reset;
        run()
    }

    pub(super) fn emit(point: Point, name: &OsStr) {
        ACTIVE.with(|cell| {
            if let Some(probe) = cell.borrow_mut().as_mut() {
                probe(point, name);
            }
        });
    }
}

/// Worker-side progress. Staged bytes do not imply the destination is published.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CopyProgress {
    Preparing,
    Staging { completed: u64, total: u64 },
    Finalizing,
    Verifying,
    Retiring,
}

fn report(progress: Option<&dyn Fn(CopyProgress)>, value: CopyProgress) {
    if let Some(progress) = progress {
        progress(value);
    }
}

#[derive(Default)]
struct CopyOptions<'a, 'b> {
    expected: Option<[i128; 5]>,
    tracking: Option<&'a mut CopyTracking<'b>>,
    progress: Option<&'a dyn Fn(CopyProgress)>,
    durability: Option<&'a mut CopyDurability<'b>>,
    before_publish: Option<PublicationCheckpoint<'a>>,
}

struct JournalOptions<'a> {
    namespace: JournalNamespace,
    sync_destination: fn(&DirectoryHandle) -> io::Result<()>,
    progress: Option<&'a dyn Fn(CopyProgress)>,
    before_publish: Option<PublicationCheckpoint<'a>>,
}

#[derive(Clone, Copy)]
pub struct CopySource<'a> {
    pub parent: &'a DirectoryHandle,
    pub displayed_parent: &'a Path,
    pub name: &'a OsStr,
    pub expected_file: FileIdentity,
}

#[derive(Clone, Copy)]
pub struct CopyDestination<'a> {
    pub displayed_parent: &'a Path,
    pub name: &'a OsStr,
}

#[derive(Debug, Eq, PartialEq)]
pub struct CopyReceipt {
    pub bytes: u64,
    /// Identity observed from the staged output before publication.
    pub identity: FileIdentity,
}

/// Publication evidence for a regular copy whose staged data was synced.
#[derive(Debug)]
pub enum DurableCopyEvidence {
    /// The exact held output matched its published name before and after the
    /// destination directory sync. This remains a point-in-time observation.
    Synced(CopyObservation),
    /// Publication completed, but its identity or namespace sync could not be
    /// confirmed. Do not retry or remove a source based on this result.
    PublishedUnconfirmed(io::Error),
    /// An I/O failure occurred at the publication boundary. Filesystem/provider
    /// error semantics do not establish whether the name was published.
    PublicationUnconfirmed(io::Error),
}

#[derive(Debug)]
pub struct DurableCopyReceipt {
    pub bytes: u64,
    /// Identity of the held staged output, including uncertain publication.
    pub identity: FileIdentity,
    pub evidence: DurableCopyEvidence,
}

struct CopyDurability<'a> {
    before_publish: &'a dyn Fn(FileIdentity) -> io::Result<()>,
    sync_destination: fn(&DirectoryHandle) -> io::Result<()>,
    evidence: Option<DurableCopyEvidence>,
}

impl CopyDurability<'_> {
    fn after_link(
        &mut self,
        destination: &DirectoryHandle,
        displayed_parent: &Path,
        name: &OsStr,
        output: &File,
    ) {
        self.evidence = Some(confirm_publication(
            destination,
            displayed_parent,
            name,
            output,
            self.sync_destination,
        ));
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct CopySiblingReceipt {
    pub name: OsString,
    pub bytes: u64,
    /// Identity observed from the staged output before publication.
    pub identity: FileIdentity,
}

/// A link completed, but the strength of its interruption evidence can vary.
#[derive(Debug)]
pub enum CopyEvidence {
    /// A metadata observation of the exact held output was persisted.
    Recorded,
    /// The current name could not be tied to the output. Do not retry automatically.
    Unattributed,
    /// The destination was linked but a directory sync could not be confirmed.
    /// Do not retry or remove the source based on this result.
    DestinationSyncUnconfirmed(io::Error),
    /// The link completed but persistence of its observation is uncertain.
    RecordUnavailable(io::Error),
}

#[derive(Debug)]
pub struct TrackedCopyReceipt {
    pub bytes: u64,
    pub slot: u8,
    pub evidence: CopyEvidence,
}

#[derive(Debug)]
pub enum TrackedCopyError {
    /// The intent was not confirmed; no destination link was attempted.
    Intent(io::Error),
    /// The link did not complete. A reserved intent may remain for review.
    Copy {
        error: CopyError,
        intent_slot: Option<u8>,
    },
}

#[derive(Clone, Copy)]
enum JournalNamespace {
    Prototype,
    Managed,
}

struct CopyTracking<'a> {
    namespace: JournalNamespace,
    base: &'a DirectoryHandle,
    intent: Option<CopyJournalReservation>,
    intent_error: Option<io::Error>,
    evidence: CopyEvidence,
    sync_destination: fn(&DirectoryHandle) -> io::Result<()>,
}

impl CopyTracking<'_> {
    fn prepare(
        &mut self,
        destination: &DirectoryHandle,
        displayed_parent: &Path,
        name: &OsStr,
    ) -> Result<(), CopyError> {
        let intent = CopyJournalRecord {
            destination_parent: displayed_parent.into(),
            parent: destination.identity(),
            name: name.into(),
            state: CopyJournalState::Prepared,
        };
        let reservation = match self.namespace {
            JournalNamespace::Prototype => prepare_copy_journal(self.base, intent),
            JournalNamespace::Managed => prepare_managed_copy_journal(self.base, intent),
        };
        match reservation {
            Ok(reservation) => {
                self.intent = Some(reservation);
                Ok(())
            }
            Err(error) => {
                self.intent_error = Some(error);
                Err(CopyError::Io(io::Error::other(
                    "tracked copy intent could not be persisted",
                )))
            }
        }
    }

    fn after_link(
        &mut self,
        destination: &DirectoryHandle,
        displayed_parent: &Path,
        name: &OsStr,
        output: &File,
    ) {
        let Some(intent) = &self.intent else {
            return;
        };
        let Some(observation) = observe_linked_copy(destination, displayed_parent, name, output)
        else {
            return;
        };
        if matches!(self.namespace, JournalNamespace::Managed) {
            if let Err(error) = (self.sync_destination)(destination) {
                self.evidence = CopyEvidence::DestinationSyncUnconfirmed(error);
                return;
            }
            // The directory entry can change while fsync is in progress.
            if observe_linked_copy(destination, displayed_parent, name, output).as_ref()
                != Some(&observation)
            {
                return;
            }
        }
        let record = CopyJournalRecord {
            destination_parent: displayed_parent.into(),
            parent: destination.identity(),
            name: name.into(),
            state: CopyJournalState::Published(observation),
        };
        self.evidence = match intent.record_publication(&record) {
            Ok(()) => CopyEvidence::Recorded,
            Err(error) => CopyEvidence::RecordUnavailable(error),
        };
    }
}

pub(crate) fn sync_destination_directory(destination: &DirectoryHandle) -> io::Result<()> {
    // DirectoryHandle can own an O_PATH fd. Open "." on that handle rather
    // than resolving the display path again, and sync the exact directory.
    let fd = fs::openat(
        &destination.fd,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    fs::fsync(&fd)?;
    Ok(())
}

fn observe_linked_copy(
    destination: &DirectoryHandle,
    displayed_parent: &Path,
    name: &OsStr,
    output: &File,
) -> Option<CopyObservation> {
    verify_parent(destination, displayed_parent).ok()?;
    // The publication itself changes the temp inode's ctime and link count.
    // Observe the held output after link, never the pathname by itself.
    let pinned = fs::fstat(output).ok()?;
    let named = fs::statat(&destination.fd, name, AtFlags::SYMLINK_NOFOLLOW).ok()?;
    if FileType::from_raw_mode(named.st_mode) != FileType::RegularFile {
        return None;
    }
    let output = CopyObservation::from_stat(&pinned)?;
    (output == CopyObservation::from_stat(&named)?).then_some(output)
}

fn confirm_publication(
    destination: &DirectoryHandle,
    displayed_parent: &Path,
    name: &OsStr,
    output: &File,
    sync_directory: impl FnOnce(&DirectoryHandle) -> io::Result<()>,
) -> DurableCopyEvidence {
    let confirmation = (|| {
        let before = observe_linked_copy(destination, displayed_parent, name, output)
            .ok_or_else(|| io::Error::other("published output could not be confirmed"))?;
        sync_directory(destination)?;
        if observe_linked_copy(destination, displayed_parent, name, output) != Some(before) {
            return Err(io::Error::other(
                "published output changed during directory sync",
            ));
        }
        Ok(before)
    })();
    match confirmation {
        Ok(observation) => DurableCopyEvidence::Synced(observation),
        Err(reason) => DurableCopyEvidence::PublishedUnconfirmed(reason),
    }
}

#[derive(Clone, Copy)]
enum PublishName<'a> {
    Literal(&'a OsStr),
    Sibling,
}

#[derive(Debug)]
pub enum CopyError {
    InvalidName,
    ParentChanged,
    SourceChanged,
    NotRegular,
    Cancelled,
    DestinationExists,
    SiblingNamesExhausted,
    StagingUnavailable(io::Error),
    /// The publication callback refused this attempt; no publish syscall ran.
    PublicationCheckpoint(io::Error),
    /// A data-prefix checkpoint failed before final publication.
    ProgressCheckpoint(io::Error),
    Io(io::Error),
}

impl fmt::Display for CopyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName => f.write_str("expected one child name for each path"),
            Self::ParentChanged => f.write_str("source or destination directory changed"),
            Self::SourceChanged => f.write_str("source changed during copy"),
            Self::NotRegular => f.write_str("only regular files can be copied"),
            Self::Cancelled => f.write_str("copy cancelled before publication"),
            Self::DestinationExists => f.write_str("destination already exists"),
            Self::SiblingNamesExhausted => f.write_str("no available sibling copy name"),
            Self::StagingUnavailable(error) => {
                write!(f, "private copy staging is unavailable: {error}")
            }
            Self::PublicationCheckpoint(error) => {
                write!(f, "copy publication checkpoint failed: {error}")
            }
            Self::ProgressCheckpoint(error) => {
                write!(f, "copy progress checkpoint failed: {error}")
            }
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for CopyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::StagingUnavailable(error)
            | Self::PublicationCheckpoint(error)
            | Self::ProgressCheckpoint(error)
            | Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

fn io_error(error: Errno) -> CopyError {
    CopyError::Io(error.into())
}

fn verify_parent(handle: &DirectoryHandle, path: &Path) -> Result<(), CopyError> {
    let current = DirectoryHandle::open(path).map_err(|err| {
        if matches!(
            err.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
        ) {
            CopyError::ParentChanged
        } else {
            CopyError::Io(err)
        }
    })?;
    if current.identity() == handle.identity() {
        Ok(())
    } else {
        Err(CopyError::ParentChanged)
    }
}

fn verify_source(stat: &Stat, expected: FileIdentity) -> Result<(), CopyError> {
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(CopyError::NotRegular);
    }
    if stat.st_dev == expected.device && stat.st_ino == expected.inode {
        Ok(())
    } else {
        Err(CopyError::SourceChanged)
    }
}

pub(crate) fn content_observation(stat: &Stat) -> [i128; 5] {
    [
        i128::from(stat.st_size),
        i128::from(stat.st_ctime),
        i128::from(stat.st_ctime_nsec),
        i128::from(stat.st_mtime),
        i128::from(stat.st_mtime_nsec),
    ]
}

fn same_content_observation(before: &Stat, after: &Stat) -> bool {
    content_observation(before) == content_observation(after)
}

fn check(cancel: &Cancellation) -> Result<(), CopyError> {
    cancel.check().map_err(|_| CopyError::Cancelled)
}

pub(crate) fn fd_path(file: &impl AsRawFd) -> String {
    format!("/proc/self/fd/{}", file.as_raw_fd())
}

fn copy_chunks(
    mut source: impl Read,
    mut destination: impl Write,
    expected: u64,
    cancel: &Cancellation,
    progress: Option<&dyn Fn(CopyProgress)>,
) -> Result<u64, CopyError> {
    let mut buffer = vec![0u8; 128 * 1024];
    let mut done = 0;
    loop {
        check(cancel)?;
        let n = match source.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result.map_err(CopyError::Io)?,
        };
        if n == 0 {
            break;
        }
        done += n as u64;
        if done > expected {
            return Err(CopyError::SourceChanged);
        }
        destination.write_all(&buffer[..n]).map_err(CopyError::Io)?;
        report(
            progress,
            CopyProgress::Staging {
                completed: done,
                total: expected,
            },
        );
    }
    if done == expected {
        Ok(done)
    } else {
        Err(CopyError::SourceChanged)
    }
}

fn sparse_seek_unsupported(error: Errno) -> bool {
    matches!(error, Errno::INVAL | Errno::OPNOTSUPP | Errno::NOSYS)
}

fn copy_reported_extents(
    input: &File,
    output: &File,
    size: u64,
    cancel: &Cancellation,
    progress: Option<&dyn Fn(CopyProgress)>,
) -> Result<bool, CopyError> {
    let mut cursor = 0;
    let mut buffer = vec![0u8; 128 * 1024];
    while cursor < size {
        check(cancel)?;
        let data = match fs::seek(input, SeekFrom::Data(cursor)) {
            Ok(data) if (cursor..size).contains(&data) => data,
            Ok(_) => return Err(CopyError::SourceChanged),
            Err(Errno::NXIO) => break, // Remaining bytes are a reported hole.
            Err(error) if sparse_seek_unsupported(error) => return Ok(false),
            Err(error) => return Err(io_error(error)),
        };
        let end = match fs::seek(input, SeekFrom::Hole(data)) {
            Ok(end) if (data + 1..=size).contains(&end) => end,
            Ok(_) | Err(Errno::NXIO) => return Err(CopyError::SourceChanged),
            Err(error) if sparse_seek_unsupported(error) => return Ok(false),
            Err(error) => return Err(io_error(error)),
        };
        report(
            progress,
            CopyProgress::Staging {
                completed: data,
                total: size,
            },
        );
        fs::seek(input, SeekFrom::Start(data)).map_err(io_error)?;
        fs::seek(output, SeekFrom::Start(data)).map_err(io_error)?;
        let mut left = end - data;
        let mut input = input;
        let mut output = output;
        while left != 0 {
            check(cancel)?;
            let count = usize::try_from(left.min(buffer.len() as u64)).unwrap();
            let read = match input.read(&mut buffer[..count]) {
                Ok(0) => return Err(CopyError::SourceChanged),
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(CopyError::Io(error)),
            };
            output.write_all(&buffer[..read]).map_err(CopyError::Io)?;
            left -= read as u64;
            report(
                progress,
                CopyProgress::Staging {
                    completed: end - left,
                    total: size,
                },
            );
        }
        cursor = end;
    }
    check(cancel)?;
    // This creates any trailing hole and handles a completely sparse file.
    output.set_len(size).map_err(CopyError::Io)?;
    report(
        progress,
        CopyProgress::Staging {
            completed: size,
            total: size,
        },
    );
    Ok(true)
}

fn copy_payload(
    input: &File,
    output: &File,
    size: u64,
    cancel: &Cancellation,
    progress: Option<&dyn Fn(CopyProgress)>,
) -> Result<u64, CopyError> {
    let high_water = std::cell::Cell::new(0);
    let monotonic = |event| {
        if let CopyProgress::Staging { completed, total } = event {
            high_water.set(high_water.get().max(completed));
            report(
                progress,
                CopyProgress::Staging {
                    completed: high_water.get(),
                    total,
                },
            );
        }
    };
    let progress = progress.map(|_| &monotonic as &dyn Fn(CopyProgress));
    if size == 0 {
        // Some virtual files report zero bytes but produce data. Keep the
        // existing exact-size check instead of claiming an empty copy.
        return copy_chunks(input, output, size, cancel, progress);
    }
    if copy_reported_extents(input, output, size, cancel, progress)? {
        return Ok(size);
    }
    check(cancel)?;
    // Some providers cannot enumerate extents. Reset private staging before
    // repeating the ordinary capped copy, including on a late unsupported seek.
    output.set_len(0).map_err(CopyError::Io)?;
    fs::seek(input, SeekFrom::Start(0)).map_err(io_error)?;
    fs::seek(output, SeekFrom::Start(0)).map_err(io_error)?;
    copy_chunks(input, output, size, cancel, progress)
}

impl DirectoryHandle {
    /// Copy the selected symbolic link itself, retaining its raw target bytes.
    /// The target is never opened, and an existing destination is preserved.
    pub fn copy_symlink_no_replace(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        cancel: &Cancellation,
    ) -> Result<CopyReceipt, CopyError> {
        self.copy_symlink_with_naming(
            source,
            destination.displayed_parent,
            PublishName::Literal(destination.name),
            cancel,
            None,
            None,
        )
        .map(|receipt| CopyReceipt {
            bytes: receipt.bytes,
            identity: receipt.identity,
        })
    }

    /// Copy the symbolic link itself to the first available native sibling
    /// name. One held link and private staging entry serve all bounded retries;
    /// neither an existing sibling nor the link's target is modified.
    pub fn copy_symlink_keep_both_with_progress(
        &self,
        source: CopySource<'_>,
        displayed_parent: &Path,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
    ) -> Result<CopySiblingReceipt, CopyError> {
        self.copy_symlink_with_naming(
            source,
            displayed_parent,
            PublishName::Sibling,
            cancel,
            Some(progress),
            None,
        )
    }

    pub fn copy_symlink_no_replace_checkpointed_with_progress(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
        before_publish: &dyn Fn(&OsStr, FileIdentity) -> io::Result<()>,
    ) -> Result<CopyReceipt, CopyError> {
        self.copy_symlink_with_naming(
            source,
            destination.displayed_parent,
            PublishName::Literal(destination.name),
            cancel,
            Some(progress),
            Some(before_publish),
        )
        .map(|receipt| CopyReceipt {
            bytes: receipt.bytes,
            identity: receipt.identity,
        })
    }

    pub fn copy_symlink_keep_both_checkpointed_with_progress(
        &self,
        source: CopySource<'_>,
        displayed_parent: &Path,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
        before_publish: &dyn Fn(&OsStr, FileIdentity) -> io::Result<()>,
    ) -> Result<CopySiblingReceipt, CopyError> {
        self.copy_symlink_with_naming(
            source,
            displayed_parent,
            PublishName::Sibling,
            cancel,
            Some(progress),
            Some(before_publish),
        )
    }

    fn copy_symlink_with_naming(
        &self,
        source: CopySource<'_>,
        displayed_parent: &Path,
        naming: PublishName<'_>,
        cancel: &Cancellation,
        progress: Option<&dyn Fn(CopyProgress)>,
        before_publish: Option<PublicationCheckpoint<'_>>,
    ) -> Result<CopySiblingReceipt, CopyError> {
        check(cancel)?;
        report(progress, CopyProgress::Preparing);
        check(cancel)?;
        if !crate::mkdir::single_name(source.name)
            || matches!(naming, PublishName::Literal(name) if !crate::mkdir::single_name(name))
        {
            return Err(CopyError::InvalidName);
        }
        verify_parent(source.parent, source.displayed_parent)?;
        verify_parent(self, displayed_parent)?;
        let pin = fs::openat(
            &source.parent.fd,
            source.name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io_error)?;
        let before = fs::fstat(&pin).map_err(io_error)?;
        if before.st_dev != source.expected_file.device
            || before.st_ino != source.expected_file.inode
            || FileType::from_raw_mode(before.st_mode) != FileType::Symlink
        {
            return Err(CopyError::SourceChanged);
        }
        let target = fs::readlinkat(&pin, "", Vec::new()).map_err(io_error)?;
        let staging = portable::StagedLink::create(self, &target)?;
        let identity = staging.identity();
        report(progress, CopyProgress::Finalizing);
        let publish = |name: &OsStr| {
            check(cancel)?;
            if let Some(before_publish) = before_publish {
                before_publish(name, identity).map_err(CopyError::PublicationCheckpoint)?;
            }
            verify_parent(source.parent, source.displayed_parent)?;
            verify_parent(self, displayed_parent)?;
            let observed = fs::statat(&source.parent.fd, source.name, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(io_error)?;
            if observed.st_dev != before.st_dev
                || observed.st_ino != before.st_ino
                || !same_content_observation(&before, &observed)
                || fs::readlinkat(&pin, "", Vec::new()).map_err(io_error)? != target
            {
                return Err(CopyError::SourceChanged);
            }
            check(cancel)?;
            staging.publish(name)
        };
        match naming {
            PublishName::Literal(name) => {
                publish(name)?;
                Ok(CopySiblingReceipt {
                    name: name.to_owned(),
                    bytes: 0,
                    identity,
                })
            }
            PublishName::Sibling => {
                for attempt in 1..=COPY_NAMES {
                    let name = sibling_copy_name(source.name, attempt);
                    match publish(&name) {
                        Ok(()) => {
                            return Ok(CopySiblingReceipt {
                                name,
                                bytes: 0,
                                identity,
                            });
                        }
                        Err(CopyError::DestinationExists) => {}
                        Err(error) => return Err(error),
                    }
                }
                Err(CopyError::SiblingNamesExhausted)
            }
        }
    }

    /// Copy one observed regular source file into this destination directory.
    /// Data is staged in an anonymous inode, or a uniquely created temporary
    /// file on filesystems without O_TMPFILE. Publication never replaces a name.
    /// Ordinary mode bits and timestamps are preserved. Sparse holes are retained
    /// where supported. No crash-durable directory receipt is implied.
    /// Cancellation is cooperative until publication.
    pub fn copy_regular_no_replace(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        cancel: &Cancellation,
    ) -> Result<CopyReceipt, CopyError> {
        self.copy_with_observation(source, destination, cancel, None)
    }

    /// Observe payload staging and finalization on the calling worker thread.
    pub fn copy_regular_no_replace_with_progress(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
    ) -> Result<CopyReceipt, CopyError> {
        self.copy_with_observation_progress(source, destination, cancel, None, Some(progress))
    }

    pub fn copy_regular_no_replace_checkpointed_with_progress(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
        before_publish: &dyn Fn(&OsStr, FileIdentity) -> io::Result<()>,
    ) -> Result<CopyReceipt, CopyError> {
        self.copy_with_naming(
            source,
            destination.displayed_parent,
            PublishName::Literal(destination.name),
            cancel,
            CopyOptions {
                progress: Some(progress),
                before_publish: Some(before_publish),
                ..CopyOptions::default()
            },
        )
        .map(|receipt| CopyReceipt {
            bytes: receipt.bytes,
            identity: receipt.identity,
        })
    }

    /// Stage and sync one regular file, then ask the caller to persist its
    /// publication intent using the exact staged inode identity. The callback
    /// runs once before publication, and source/destination checks run again
    /// afterwards. A callback error prevents publication. After publication,
    /// sync and identity failures are returned as explicit receipt evidence.
    /// Call on a worker. No operation log is created by this method itself.
    pub fn copy_regular_durable_with_progress(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
        before_publish: &dyn Fn(FileIdentity) -> io::Result<()>,
    ) -> Result<DurableCopyReceipt, CopyError> {
        self.copy_regular_durable_using(
            source,
            destination,
            cancel,
            progress,
            CopyDurability {
                before_publish,
                sync_destination: sync_destination_directory,
                evidence: None,
            },
            None,
        )
    }

    pub(crate) fn copy_regular_durable_with_observation(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        cancel: &Cancellation,
        expected: [i128; 5],
    ) -> Result<DurableCopyReceipt, CopyError> {
        self.copy_regular_durable_using(
            source,
            destination,
            cancel,
            &|_| {},
            CopyDurability {
                before_publish: &|_| Ok(()),
                sync_destination: sync_destination_directory,
                evidence: None,
            },
            Some(expected),
        )
    }

    fn copy_regular_durable_using(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
        mut durability: CopyDurability<'_>,
        expected: Option<[i128; 5]>,
    ) -> Result<DurableCopyReceipt, CopyError> {
        let receipt = self.copy_with_naming(
            source,
            destination.displayed_parent,
            PublishName::Literal(destination.name),
            cancel,
            CopyOptions {
                progress: Some(progress),
                durability: Some(&mut durability),
                expected,
                ..CopyOptions::default()
            },
        )?;
        Ok(DurableCopyReceipt {
            bytes: receipt.bytes,
            identity: receipt.identity,
            evidence: durability
                .evidence
                .expect("durable publication has evidence"),
        })
    }

    pub fn copy_symlink_no_replace_with_progress(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
    ) -> Result<CopyReceipt, CopyError> {
        check(cancel)?;
        progress(CopyProgress::Preparing);
        check(cancel)?;
        progress(CopyProgress::Finalizing);
        self.copy_symlink_no_replace(source, destination, cancel)
    }

    pub fn copy_regular_keep_both_with_progress(
        &self,
        source: CopySource<'_>,
        displayed_parent: &Path,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
    ) -> Result<CopySiblingReceipt, CopyError> {
        self.copy_with_naming(
            source,
            displayed_parent,
            PublishName::Sibling,
            cancel,
            CopyOptions {
                progress: Some(progress),
                ..CopyOptions::default()
            },
        )
    }

    pub fn copy_regular_keep_both_checkpointed_with_progress(
        &self,
        source: CopySource<'_>,
        displayed_parent: &Path,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
        before_publish: &dyn Fn(&OsStr, FileIdentity) -> io::Result<()>,
    ) -> Result<CopySiblingReceipt, CopyError> {
        self.copy_with_naming(
            source,
            displayed_parent,
            PublishName::Sibling,
            cancel,
            CopyOptions {
                progress: Some(progress),
                before_publish: Some(before_publish),
                ..CopyOptions::default()
            },
        )
    }

    pub fn copy_regular_managed_with_progress(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        state_base: &DirectoryHandle,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
    ) -> Result<TrackedCopyReceipt, TrackedCopyError> {
        self.copy_with_journal_progress(
            source,
            destination,
            state_base,
            cancel,
            JournalOptions {
                namespace: JournalNamespace::Managed,
                sync_destination: sync_destination_directory,
                progress: Some(progress),
                before_publish: None,
            },
        )
    }

    /// Preserve the exact staged output identity alongside the legacy managed
    /// journal receipt. The identity alone does not confirm publication; callers
    /// must inspect the receipt's evidence before treating the copy as complete.
    pub fn copy_regular_managed_with_identity_and_progress(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        state_base: &DirectoryHandle,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
    ) -> Result<(TrackedCopyReceipt, FileIdentity), TrackedCopyError> {
        self.copy_with_journal_identity_progress(
            source,
            destination,
            state_base,
            cancel,
            JournalOptions {
                namespace: JournalNamespace::Managed,
                sync_destination: sync_destination_directory,
                progress: Some(progress),
                before_publish: None,
            },
        )
    }

    pub fn copy_regular_tracked_with_progress(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        state_base: &DirectoryHandle,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
    ) -> Result<TrackedCopyReceipt, TrackedCopyError> {
        self.copy_with_journal_progress(
            source,
            destination,
            state_base,
            cancel,
            JournalOptions {
                namespace: JournalNamespace::Prototype,
                sync_destination: sync_destination_directory,
                progress: Some(progress),
                before_publish: None,
            },
        )
    }

    /// Keep the original managed journal and persist a caller checkpoint for
    /// the exact staged output immediately before its publication attempt.
    pub fn copy_regular_managed_checkpointed_with_progress(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        state_base: &DirectoryHandle,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
        before_publish: &dyn Fn(&OsStr, FileIdentity) -> io::Result<()>,
    ) -> Result<(TrackedCopyReceipt, FileIdentity), TrackedCopyError> {
        self.copy_with_journal_identity_progress(
            source,
            destination,
            state_base,
            cancel,
            JournalOptions {
                namespace: JournalNamespace::Managed,
                sync_destination: sync_destination_directory,
                progress: Some(progress),
                before_publish: Some(before_publish),
            },
        )
    }

    /// Copy one literal name with an explicit private interruption journal.
    /// An intent is persisted before linking. Recording after a successful
    /// link cannot turn publication into a copy error or authorize a retry.
    /// The journal does not imply destination directory-entry durability.
    pub fn copy_regular_tracked(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        state_base: &DirectoryHandle,
        cancel: &Cancellation,
    ) -> Result<TrackedCopyReceipt, TrackedCopyError> {
        self.copy_with_journal(
            source,
            destination,
            state_base,
            cancel,
            JournalNamespace::Prototype,
            sync_destination_directory,
        )
    }

    /// Explicit managed-journal copy of one local regular file without replacement.
    /// Does not fall back to normal or prototype copy if the intent cannot be
    /// saved. After link, sync the destination directory and recheck the
    /// precise output before recording publication. If sync or evidence
    /// fails after link, the result reflects uncertainty, never a retry or rollback.
    pub fn copy_regular_managed(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        state_base: &DirectoryHandle,
        cancel: &Cancellation,
    ) -> Result<TrackedCopyReceipt, TrackedCopyError> {
        self.copy_with_journal(
            source,
            destination,
            state_base,
            cancel,
            JournalNamespace::Managed,
            sync_destination_directory,
        )
    }

    fn copy_with_journal(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        state_base: &DirectoryHandle,
        cancel: &Cancellation,
        namespace: JournalNamespace,
        sync_destination: fn(&DirectoryHandle) -> io::Result<()>,
    ) -> Result<TrackedCopyReceipt, TrackedCopyError> {
        self.copy_with_journal_progress(
            source,
            destination,
            state_base,
            cancel,
            JournalOptions {
                namespace,
                sync_destination,
                progress: None,
                before_publish: None,
            },
        )
    }

    fn copy_with_journal_progress(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        state_base: &DirectoryHandle,
        cancel: &Cancellation,
        options: JournalOptions<'_>,
    ) -> Result<TrackedCopyReceipt, TrackedCopyError> {
        self.copy_with_journal_identity_progress(source, destination, state_base, cancel, options)
            .map(|(receipt, _)| receipt)
    }

    fn copy_with_journal_identity_progress(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        state_base: &DirectoryHandle,
        cancel: &Cancellation,
        options: JournalOptions<'_>,
    ) -> Result<(TrackedCopyReceipt, FileIdentity), TrackedCopyError> {
        let JournalOptions {
            namespace,
            sync_destination,
            progress,
            before_publish,
        } = options;
        let mut tracking = CopyTracking {
            namespace,
            base: state_base,
            intent: None,
            intent_error: None,
            evidence: CopyEvidence::Unattributed,
            sync_destination,
        };
        let result = self.copy_with_naming(
            source,
            destination.displayed_parent,
            PublishName::Literal(destination.name),
            cancel,
            CopyOptions {
                expected: None,
                tracking: Some(&mut tracking),
                progress,
                durability: None,
                before_publish,
            },
        );
        let intent_slot = tracking.intent.as_ref().map(CopyJournalReservation::slot);
        match result {
            Ok(receipt) => Ok((
                TrackedCopyReceipt {
                    bytes: receipt.bytes,
                    // Only this literal operation accepts tracking; its link
                    // cannot execute until a reservation has supplied this slot.
                    slot: intent_slot.expect("tracked publication has a journal intent"),
                    evidence: tracking.evidence,
                },
                receipt.identity,
            )),
            Err(error) => match tracking.intent_error {
                Some(error) => Err(TrackedCopyError::Intent(error)),
                None => Err(TrackedCopyError::Copy { error, intent_slot }),
            },
        }
    }

    /// Copy once to anonymous staging and attempt at most 32 sibling names.
    /// Every publication is no-replace; occupied names are never followed.
    pub fn copy_regular_keep_both(
        &self,
        source: CopySource<'_>,
        displayed_parent: &Path,
        cancel: &Cancellation,
    ) -> Result<CopySiblingReceipt, CopyError> {
        self.copy_with_naming(
            source,
            displayed_parent,
            PublishName::Sibling,
            cancel,
            CopyOptions::default(),
        )
    }

    pub(crate) fn copy_with_observation(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        cancel: &Cancellation,
        expected: Option<[i128; 5]>,
    ) -> Result<CopyReceipt, CopyError> {
        self.copy_with_observation_progress(source, destination, cancel, expected, None)
    }

    pub(crate) fn copy_with_observation_progress(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        cancel: &Cancellation,
        expected: Option<[i128; 5]>,
        progress: Option<&dyn Fn(CopyProgress)>,
    ) -> Result<CopyReceipt, CopyError> {
        self.copy_with_naming(
            source,
            destination.displayed_parent,
            PublishName::Literal(destination.name),
            cancel,
            CopyOptions {
                expected,
                progress,
                ..CopyOptions::default()
            },
        )
        .map(|receipt| CopyReceipt {
            bytes: receipt.bytes,
            identity: receipt.identity,
        })
    }

    fn copy_with_naming(
        &self,
        source: CopySource<'_>,
        displayed_parent: &Path,
        naming: PublishName<'_>,
        cancel: &Cancellation,
        options: CopyOptions<'_, '_>,
    ) -> Result<CopySiblingReceipt, CopyError> {
        let CopyOptions {
            expected,
            tracking,
            progress,
            durability,
            before_publish,
        } = options;
        check(cancel)?;
        report(progress, CopyProgress::Preparing);
        check(cancel)?;
        if !crate::mkdir::single_name(source.name)
            || matches!(naming, PublishName::Literal(name) if !crate::mkdir::single_name(name))
        {
            return Err(CopyError::InvalidName);
        }
        verify_parent(source.parent, source.displayed_parent)?;
        verify_parent(self, displayed_parent)?;
        let pin = fs::openat(
            &source.parent.fd,
            source.name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| {
            if e == Errno::NOENT {
                CopyError::SourceChanged
            } else {
                io_error(e)
            }
        })?;
        let before = fs::fstat(&pin).map_err(io_error)?;
        verify_source(&before, source.expected_file)?;
        if expected.is_some_and(|expected| content_observation(&before) != expected) {
            return Err(CopyError::SourceChanged);
        }
        // Follow only our own pinned FD, never reopen the untrusted filename.
        let input = File::from(
            fs::open(
                fd_path(&pin),
                OFlags::RDONLY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(io_error)?,
        );
        let staging = portable::Staging::create(self)?;
        let output = &staging.file;
        let staged = fs::fstat(output).map_err(io_error)?;
        let identity = FileIdentity {
            device: staged.st_dev,
            inode: staged.st_ino,
        };
        let size = u64::try_from(before.st_size).map_err(|_| CopyError::SourceChanged)?;
        report(
            progress,
            CopyProgress::Staging {
                completed: 0,
                total: size,
            },
        );
        let bytes = copy_payload(&input, output, size, cancel, progress)?;
        check(cancel)?;
        report(progress, CopyProgress::Finalizing);
        check(cancel)?;
        preserve_metadata(output, &before).map_err(CopyError::Io)?;
        check(cancel)?;
        output.sync_all().map_err(CopyError::Io)?;
        let after = fs::fstat(&pin).map_err(io_error)?;
        if !same_content_observation(&before, &after) {
            return Err(CopyError::SourceChanged);
        }
        let publish = |name: &OsStr| {
            check(cancel)?;
            if let Some(before_publish) = before_publish {
                before_publish(name, identity).map_err(CopyError::PublicationCheckpoint)?;
            }
            verify_parent(source.parent, source.displayed_parent)?;
            verify_parent(self, displayed_parent)?;
            let observed = fs::statat(&source.parent.fd, source.name, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|e| {
                    if e == Errno::NOENT {
                        CopyError::SourceChanged
                    } else {
                        io_error(e)
                    }
                })?;
            verify_source(&observed, source.expected_file)?;
            if !same_content_observation(&before, &observed) {
                return Err(CopyError::SourceChanged);
            }
            #[cfg(test)]
            publication_probe::emit(publication_probe::Point::Before, name);
            check(cancel)?;
            staging.publish(name).map_err(|e| {
                if e == Errno::EXIST {
                    CopyError::DestinationExists
                } else {
                    io_error(e)
                }
            })?;
            #[cfg(test)]
            publication_probe::emit(publication_probe::Point::After, name);
            Ok(())
        };
        let name = match naming {
            PublishName::Literal(name) => {
                if let Some(durability) = durability {
                    check(cancel)?;
                    (durability.before_publish)(identity).map_err(CopyError::Io)?;
                    match publish(name) {
                        Ok(()) => durability.after_link(self, displayed_parent, name, output),
                        Err(CopyError::Io(reason)) => {
                            durability.evidence =
                                Some(DurableCopyEvidence::PublicationUnconfirmed(reason));
                        }
                        Err(error) => return Err(error),
                    }
                } else if let Some(tracking) = tracking {
                    check(cancel)?;
                    tracking.prepare(self, displayed_parent, name)?;
                    publish(name)?;
                    tracking.after_link(self, displayed_parent, name, output);
                } else {
                    publish(name)?;
                }
                name.to_os_string()
            }
            PublishName::Sibling => {
                for attempt in 1..=COPY_NAMES {
                    let name = sibling_copy_name(source.name, attempt);
                    match publish(&name) {
                        Ok(()) => {
                            return Ok(CopySiblingReceipt {
                                name,
                                bytes,
                                identity,
                            });
                        }
                        Err(CopyError::DestinationExists) => continue,
                        Err(error) => return Err(error),
                    }
                }
                return Err(CopyError::SiblingNamesExhausted);
            }
        };
        Ok(CopySiblingReceipt {
            name,
            bytes,
            identity,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy)]
    enum CheckpointCopyKind {
        Regular,
        Symlink,
        Managed,
        RegularSibling,
        SymlinkSibling,
    }

    fn checkpoint_copy(
        fixture: &TrackedFixture,
        kind: CheckpointCopyKind,
        checkpoint: PublicationCheckpoint<'_>,
    ) -> Result<CopySiblingReceipt, CopyError> {
        use std::os::unix::fs::{MetadataExt, symlink};
        let from_path = fixture.0.join("from");
        let target_path = fixture.0.join("to");
        let from = DirectoryHandle::open(&from_path).unwrap();
        let target = DirectoryHandle::open(&target_path).unwrap();
        let state = DirectoryHandle::open(&fixture.0.join("state")).unwrap();
        let name = if matches!(
            kind,
            CheckpointCopyKind::Symlink | CheckpointCopyKind::SymlinkSibling
        ) {
            symlink("missing raw target", from_path.join("link")).unwrap();
            OsStr::new("link")
        } else {
            OsStr::new("file")
        };
        let meta = std::fs::symlink_metadata(from_path.join(name)).unwrap();
        let source = CopySource {
            parent: &from,
            displayed_parent: &from_path,
            name,
            expected_file: FileIdentity {
                device: meta.dev(),
                inode: meta.ino(),
            },
        };
        let destination = CopyDestination {
            displayed_parent: &target_path,
            name: OsStr::new("target"),
        };
        let cancel = Cancellation::default();
        let fixed = |receipt: CopyReceipt| CopySiblingReceipt {
            name: "target".into(),
            bytes: receipt.bytes,
            identity: receipt.identity,
        };
        match kind {
            CheckpointCopyKind::Regular => target
                .copy_regular_no_replace_checkpointed_with_progress(
                    source,
                    destination,
                    &cancel,
                    &|_| {},
                    checkpoint,
                )
                .map(fixed),
            CheckpointCopyKind::Symlink => target
                .copy_symlink_no_replace_checkpointed_with_progress(
                    source,
                    destination,
                    &cancel,
                    &|_| {},
                    checkpoint,
                )
                .map(fixed),
            CheckpointCopyKind::Managed => target
                .copy_regular_managed_checkpointed_with_progress(
                    source,
                    destination,
                    &state,
                    &cancel,
                    &|_| {},
                    checkpoint,
                )
                .map(|(receipt, identity)| CopySiblingReceipt {
                    name: "target".into(),
                    bytes: receipt.bytes,
                    identity,
                })
                .map_err(|error| match error {
                    TrackedCopyError::Copy { error, .. } => error,
                    TrackedCopyError::Intent(error) => CopyError::Io(error),
                }),
            CheckpointCopyKind::RegularSibling => target
                .copy_regular_keep_both_checkpointed_with_progress(
                    source,
                    &target_path,
                    &cancel,
                    &|_| {},
                    checkpoint,
                ),
            CheckpointCopyKind::SymlinkSibling => target
                .copy_symlink_keep_both_checkpointed_with_progress(
                    source,
                    &target_path,
                    &cancel,
                    &|_| {},
                    checkpoint,
                ),
        }
    }

    #[test]
    fn checkpoint_refusal_never_publishes_any_leaf_copy_or_advances_a_sibling() {
        use std::cell::Cell;
        for kind in [
            CheckpointCopyKind::Regular,
            CheckpointCopyKind::Symlink,
            CheckpointCopyKind::Managed,
            CheckpointCopyKind::RegularSibling,
            CheckpointCopyKind::SymlinkSibling,
        ] {
            let fixture = TrackedFixture::new();
            let calls = Cell::new(0);
            let result = checkpoint_copy(&fixture, kind, &|name, identity| {
                calls.set(calls.get() + 1);
                assert!(!fixture.0.join("to").join(name).exists());
                assert_ne!(identity.inode, 0);
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "checkpoint refused",
                ))
            });
            assert!(
                matches!(result,Err(CopyError::PublicationCheckpoint(error)) if error.kind()==io::ErrorKind::AlreadyExists)
            );
            assert_eq!(calls.get(), 1);
            assert_eq!(std::fs::read_dir(fixture.0.join("to")).unwrap().count(), 0);
            assert_eq!(
                std::fs::read(fixture.0.join("from/file")).unwrap(),
                b"original"
            );
            if matches!(kind, CheckpointCopyKind::Managed) {
                let state = DirectoryHandle::open(&fixture.0.join("state")).unwrap();
                let journal = crate::inspect_managed_copy_journal(&state).unwrap();
                assert_eq!(journal.occupied().len(), 1);
                assert!(
                    matches!(&journal.occupied()[0].state,crate::CopyJournalSlotState::Readable(record) if matches!(record.state,CopyJournalState::Prepared))
                );
            }
        }
    }

    #[test]
    fn sibling_checkpoints_keep_one_staged_identity_and_retry_only_after_conflict() {
        use std::cell::RefCell;
        for kind in [
            CheckpointCopyKind::RegularSibling,
            CheckpointCopyKind::SymlinkSibling,
        ] {
            let fixture = TrackedFixture::new();
            let candidates = RefCell::new(Vec::new());
            let receipt = checkpoint_copy(&fixture, kind, &|name, identity| {
                let mut candidates = candidates.borrow_mut();
                if candidates.is_empty() {
                    std::fs::write(fixture.0.join("to").join(name), b"conflict sentinel").unwrap();
                }
                candidates.push((name.to_owned(), identity));
                Ok(())
            })
            .unwrap();
            let candidates = candidates.into_inner();
            assert_eq!(candidates.len(), 2);
            assert_ne!(candidates[0].0, candidates[1].0);
            assert_eq!(candidates[0].1, candidates[1].1);
            assert_eq!(candidates[1], (receipt.name.clone(), receipt.identity));
            assert_eq!(
                std::fs::read(fixture.0.join("to").join(&candidates[0].0)).unwrap(),
                b"conflict sentinel"
            );
        }
    }

    #[test]
    fn checkpointed_leaf_copy_revalidates_source_after_the_callback() {
        for kind in [CheckpointCopyKind::Regular, CheckpointCopyKind::Symlink] {
            let fixture = TrackedFixture::new();
            let name = if matches!(kind, CheckpointCopyKind::Symlink) {
                "link"
            } else {
                "file"
            };
            let result = checkpoint_copy(&fixture, kind, &|_, _| {
                std::fs::rename(
                    fixture.0.join("from").join(name),
                    fixture.0.join("from/held"),
                )
                .unwrap();
                std::fs::write(fixture.0.join("from").join(name), b"replacement").unwrap();
                Ok(())
            });
            assert!(matches!(result, Err(CopyError::SourceChanged)));
            assert_eq!(std::fs::read_dir(fixture.0.join("to")).unwrap().count(), 0);
            assert_eq!(
                std::fs::read(fixture.0.join("from").join(name)).unwrap(),
                b"replacement"
            );
        }
    }

    #[test]
    fn managed_identity_receipt_keeps_the_exact_output_across_late_replacement() {
        use std::os::unix::fs::MetadataExt;
        for replace in [false, true] {
            let fixture = TrackedFixture::new();
            let from_path = fixture.0.join("from");
            let to_path = fixture.0.join("to");
            let from = DirectoryHandle::open(&from_path).unwrap();
            let target = DirectoryHandle::open(&to_path).unwrap();
            let state = DirectoryHandle::open(&fixture.0.join("state")).unwrap();
            let source = std::fs::metadata(from_path.join("file")).unwrap();
            let changed = to_path.clone();
            let (receipt, identity) = publication_probe::with_probe(
                move |point, name| {
                    if replace && point == publication_probe::Point::After {
                        std::fs::rename(changed.join(name), changed.join("held-output")).unwrap();
                        std::fs::write(changed.join(name), b"sentinel").unwrap();
                    }
                },
                || {
                    target.copy_regular_managed_with_identity_and_progress(
                        CopySource {
                            parent: &from,
                            displayed_parent: &from_path,
                            name: OsStr::new("file"),
                            expected_file: FileIdentity {
                                device: source.dev(),
                                inode: source.ino(),
                            },
                        },
                        CopyDestination {
                            displayed_parent: &to_path,
                            name: OsStr::new("target"),
                        },
                        &state,
                        &Cancellation::default(),
                        &|_| {},
                    )
                },
            )
            .unwrap();
            let original =
                std::fs::metadata(to_path.join(if replace { "held-output" } else { "target" }))
                    .unwrap();
            assert_eq!(
                identity,
                FileIdentity {
                    device: original.dev(),
                    inode: original.ino()
                }
            );
            assert_eq!(receipt.bytes, 8);
            if replace {
                assert!(matches!(receipt.evidence, CopyEvidence::Unattributed));
                assert_ne!(
                    std::fs::metadata(to_path.join("target")).unwrap().ino(),
                    identity.inode
                );
            } else {
                assert!(matches!(receipt.evidence, CopyEvidence::Recorded));
            }
        }
    }

    fn durable_copy(
        fixture: &TrackedFixture,
        before_publish: &dyn Fn(FileIdentity) -> io::Result<()>,
        sync_destination: fn(&DirectoryHandle) -> io::Result<()>,
    ) -> Result<DurableCopyReceipt, CopyError> {
        use std::os::unix::fs::MetadataExt;
        let from_path = fixture.0.join("from");
        let to_path = fixture.0.join("to");
        let from = DirectoryHandle::open(&from_path).unwrap();
        let to = DirectoryHandle::open(&to_path).unwrap();
        let original = std::fs::metadata(from_path.join("file")).unwrap();
        to.copy_regular_durable_using(
            CopySource {
                parent: &from,
                displayed_parent: &from_path,
                name: OsStr::new("file"),
                expected_file: FileIdentity {
                    device: original.dev(),
                    inode: original.ino(),
                },
            },
            CopyDestination {
                displayed_parent: &to_path,
                name: OsStr::new("target"),
            },
            &Cancellation::default(),
            &|_| {},
            CopyDurability {
                before_publish,
                sync_destination,
                evidence: None,
            },
            None,
        )
    }

    #[test]
    fn durable_copy_callback_rejection_never_publishes() {
        let fixture = TrackedFixture::new();
        let calls = std::cell::Cell::new(0);
        let result = durable_copy(
            &fixture,
            &|_| {
                calls.set(calls.get() + 1);
                assert!(!fixture.0.join("to/target").exists());
                Err(io::Error::other("operation record unavailable"))
            },
            sync_destination_directory,
        );
        assert!(
            matches!(result, Err(CopyError::Io(error)) if error.to_string() == "operation record unavailable")
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(std::fs::read_dir(fixture.0.join("to")).unwrap().count(), 0);
        assert_eq!(
            std::fs::read(fixture.0.join("from/file")).unwrap(),
            b"original"
        );
    }

    #[test]
    fn durable_copy_returns_the_callback_identity_and_synced_observation() {
        use std::os::unix::fs::MetadataExt;
        let fixture = TrackedFixture::new();
        let staged = std::cell::Cell::new(None);
        let receipt = durable_copy(
            &fixture,
            &|identity| {
                assert!(!fixture.0.join("to/target").exists());
                assert!(staged.replace(Some(identity)).is_none());
                Ok(())
            },
            sync_destination_directory,
        )
        .unwrap();
        let DurableCopyEvidence::Synced(observation) = receipt.evidence else {
            panic!("stable output should be confirmed after directory sync");
        };
        assert_eq!(receipt.identity, staged.get().unwrap());
        assert_eq!(observation.file, receipt.identity);
        assert_eq!(observation.size, 8);
        assert_eq!(receipt.bytes, 8);
        let output = std::fs::metadata(fixture.0.join("to/target")).unwrap();
        assert_eq!(output.ino(), observation.file.inode);
        assert_eq!(output.dev(), observation.file.device);
        assert_eq!(
            std::fs::read(fixture.0.join("to/target")).unwrap(),
            b"original"
        );
    }

    #[test]
    fn durable_copy_revalidates_source_and_destination_after_callback() {
        for replace_source in [true, false] {
            let fixture = TrackedFixture::new();
            let result = durable_copy(
                &fixture,
                &|_| {
                    if replace_source {
                        std::fs::rename(fixture.0.join("from/file"), fixture.0.join("from/held"))?;
                        std::fs::write(fixture.0.join("from/file"), b"replacement")?;
                    } else {
                        std::fs::rename(fixture.0.join("to"), fixture.0.join("held-target"))?;
                        std::fs::create_dir(fixture.0.join("to"))?;
                    }
                    Ok(())
                },
                sync_destination_directory,
            );
            if replace_source {
                assert!(matches!(result, Err(CopyError::SourceChanged)));
            } else {
                assert!(matches!(result, Err(CopyError::ParentChanged)));
                assert_eq!(
                    std::fs::read_dir(fixture.0.join("held-target"))
                        .unwrap()
                        .count(),
                    0
                );
            }
            assert_eq!(std::fs::read_dir(fixture.0.join("to")).unwrap().count(), 0);
        }
    }

    #[test]
    fn durable_copy_linked_sync_failure_is_an_uncertain_receipt() {
        let fixture = TrackedFixture::new();
        let receipt = durable_copy(&fixture, &|_| Ok(()), |_| {
            Err(io::Error::other("injected directory sync failure"))
        })
        .unwrap();
        assert!(
            matches!(receipt.evidence, DurableCopyEvidence::PublishedUnconfirmed(error) if error.to_string() == "injected directory sync failure")
        );
        assert_eq!(
            std::fs::read(fixture.0.join("to/target")).unwrap(),
            b"original"
        );
        assert_eq!(
            std::fs::read(fixture.0.join("from/file")).unwrap(),
            b"original"
        );
        assert!(matches!(
            durable_copy(&fixture, &|_| Ok(()), sync_destination_directory),
            Err(CopyError::DestinationExists)
        ));
    }

    #[test]
    fn durable_copy_detects_replacement_during_directory_sync() {
        let fixture = TrackedFixture::new();
        let receipt = durable_copy(&fixture, &|_| Ok(()), |directory| {
            fs::renameat(&directory.fd, "target", &directory.fd, "held-output")?;
            let mut foreign = File::from(fs::openat(
                &directory.fd,
                "target",
                OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )?);
            foreign.write_all(b"sentinel")?;
            sync_destination_directory(directory)
        })
        .unwrap();
        assert!(matches!(
            receipt.evidence,
            DurableCopyEvidence::PublishedUnconfirmed(_)
        ));
        assert_eq!(
            std::fs::read(fixture.0.join("to/held-output")).unwrap(),
            b"original"
        );
        assert_eq!(
            std::fs::read(fixture.0.join("to/target")).unwrap(),
            b"sentinel"
        );
    }

    #[test]
    fn durable_copy_detects_replacement_immediately_after_link() {
        let fixture = TrackedFixture::new();
        let directory = fixture.0.join("to");
        let receipt = publication_probe::with_probe(
            move |point, name| {
                if point == publication_probe::Point::After {
                    std::fs::rename(directory.join(name), directory.join("held-output")).unwrap();
                    std::fs::write(directory.join(name), b"foreign").unwrap();
                }
            },
            || durable_copy(&fixture, &|_| Ok(()), sync_destination_directory),
        )
        .unwrap();
        assert!(matches!(
            receipt.evidence,
            DurableCopyEvidence::PublishedUnconfirmed(_)
        ));
        assert_eq!(
            std::fs::read(fixture.0.join("to/held-output")).unwrap(),
            b"original"
        );
        assert_eq!(
            std::fs::read(fixture.0.join("to/target")).unwrap(),
            b"foreign"
        );
    }

    #[test]
    fn durable_copy_publication_io_failure_remains_uncertain() {
        use std::os::unix::fs::MetadataExt;
        let fixture = TrackedFixture::new();
        let from_path = fixture.0.join("from");
        let to_path = fixture.0.join("to");
        let from = DirectoryHandle::open(&from_path).unwrap();
        let to = DirectoryHandle::open(&to_path).unwrap();
        let metadata = std::fs::metadata(from_path.join("file")).unwrap();
        let staged_identity = std::cell::Cell::new(None);
        // A single component beyond NAME_MAX deterministically exercises the
        // publication syscall's I/O error classification on this local fixture.
        let long_name = OsString::from("a".repeat(256));
        let receipt = to
            .copy_regular_durable_with_progress(
                CopySource {
                    parent: &from,
                    displayed_parent: &from_path,
                    name: OsStr::new("file"),
                    expected_file: FileIdentity {
                        device: metadata.dev(),
                        inode: metadata.ino(),
                    },
                },
                CopyDestination {
                    displayed_parent: &to_path,
                    name: &long_name,
                },
                &Cancellation::default(),
                &|_| {},
                &|identity| {
                    staged_identity.set(Some(identity));
                    Ok(())
                },
            )
            .unwrap();
        assert!(matches!(
            receipt.evidence,
            DurableCopyEvidence::PublicationUnconfirmed(_)
        ));
        assert_eq!(Some(receipt.identity), staged_identity.get());
        assert_eq!(std::fs::read_dir(to_path).unwrap().count(), 0);
        assert_eq!(std::fs::read(from_path.join("file")).unwrap(), b"original");
    }

    #[test]
    fn literal_copy_receipts_propagate_staged_regular_and_symlink_identity() {
        use std::os::unix::fs::{MetadataExt, symlink};
        let fixture = TrackedFixture::new();
        let path = fixture.0.join("from");
        let parent = DirectoryHandle::open(&path).unwrap();
        std::fs::write(path.join("regular"), b"payload").unwrap();
        symlink("missing", path.join("link")).unwrap();
        for (name, destination, link) in [
            ("regular", "regular-copy", false),
            ("link", "link-copy", true),
        ] {
            let source = std::fs::symlink_metadata(path.join(name)).unwrap();
            let from = CopySource {
                parent: &parent,
                displayed_parent: &path,
                name: OsStr::new(name),
                expected_file: FileIdentity {
                    device: source.dev(),
                    inode: source.ino(),
                },
            };
            let to = CopyDestination {
                displayed_parent: &path,
                name: OsStr::new(destination),
            };
            let receipt = if link {
                parent.copy_symlink_no_replace(from, to, &Cancellation::default())
            } else {
                parent.copy_regular_no_replace(from, to, &Cancellation::default())
            }
            .unwrap();
            let output = std::fs::symlink_metadata(path.join(destination)).unwrap();
            assert_eq!(
                receipt.identity,
                FileIdentity {
                    device: output.dev(),
                    inode: output.ino()
                }
            );
            assert_ne!(
                receipt.identity,
                FileIdentity {
                    device: source.dev(),
                    inode: source.ino()
                }
            );
            assert_eq!(receipt.bytes, if link { 0 } else { 7 });
        }
    }

    #[test]
    fn sibling_receipt_identity_survives_replacement_after_publication() {
        use std::os::unix::fs::MetadataExt;
        let fixture = TrackedFixture::new();
        let path = fixture.0.join("from");
        std::fs::write(path.join("source"), b"source").unwrap();
        let parent = DirectoryHandle::open(&path).unwrap();
        let source = std::fs::symlink_metadata(path.join("source")).unwrap();
        let changed = path.clone();
        let receipt = publication_probe::with_probe(
            move |point, name| {
                if point == publication_probe::Point::After {
                    std::fs::rename(changed.join(name), changed.join("held-output")).unwrap();
                    std::fs::write(changed.join(name), b"foreign").unwrap();
                }
            },
            || {
                parent.copy_regular_keep_both(
                    CopySource {
                        parent: &parent,
                        displayed_parent: &path,
                        name: OsStr::new("source"),
                        expected_file: FileIdentity {
                            device: source.dev(),
                            inode: source.ino(),
                        },
                    },
                    &path,
                    &Cancellation::default(),
                )
            },
        )
        .unwrap();
        let held = std::fs::symlink_metadata(path.join("held-output")).unwrap();
        let foreign = std::fs::symlink_metadata(path.join(&receipt.name)).unwrap();
        assert_eq!(
            receipt.identity,
            FileIdentity {
                device: held.dev(),
                inode: held.ino()
            }
        );
        assert_ne!(
            receipt.identity,
            FileIdentity {
                device: foreign.dev(),
                inode: foreign.ino()
            }
        );
    }

    #[test]
    fn symlink_keep_both_preserves_raw_targets_collisions_and_name_bound() {
        use std::os::unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, symlink},
        };
        let fixture = TrackedFixture::new();
        let path = fixture.0.join("from");
        let name = OsStr::from_bytes(b"link%\x80.tar.gz");
        let raw_target = OsStr::from_bytes(b"missing%\x81/leaf");
        symlink(raw_target, path.join(name)).unwrap();
        let metadata = std::fs::symlink_metadata(path.join(name)).unwrap();
        let parent = DirectoryHandle::open(&path).unwrap();
        let source = || CopySource {
            parent: &parent,
            displayed_parent: &path,
            name,
            expected_file: FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            },
        };
        let first = sibling_copy_name(name, 1);
        let second = sibling_copy_name(name, 2);
        std::fs::write(path.join(&first), b"existing regular sentinel").unwrap();
        symlink("existing-link-sentinel", path.join(&second)).unwrap();
        let events = std::cell::RefCell::new(Vec::new());
        let receipt = parent
            .copy_symlink_keep_both_with_progress(
                source(),
                &path,
                &Cancellation::default(),
                &|phase| events.borrow_mut().push(phase),
            )
            .unwrap();
        assert_eq!(receipt.name, sibling_copy_name(name, 3));
        assert_eq!(receipt.bytes, 0);
        let published = std::fs::symlink_metadata(path.join(&receipt.name)).unwrap();
        assert_eq!(
            receipt.identity,
            FileIdentity {
                device: published.dev(),
                inode: published.ino()
            }
        );
        assert_ne!(receipt.identity, source().expected_file);
        assert_eq!(
            *events.borrow(),
            [CopyProgress::Preparing, CopyProgress::Finalizing]
        );
        assert_eq!(
            std::fs::read_link(path.join(&receipt.name))
                .unwrap()
                .as_os_str(),
            raw_target
        );
        assert_ne!(
            std::fs::symlink_metadata(path.join(&receipt.name))
                .unwrap()
                .ino(),
            metadata.ino()
        );
        assert_eq!(
            std::fs::symlink_metadata(path.join(name)).unwrap().ino(),
            metadata.ino()
        );
        assert_eq!(
            std::fs::read_link(path.join(name)).unwrap().as_os_str(),
            raw_target
        );
        assert_eq!(
            std::fs::read(path.join(first)).unwrap(),
            b"existing regular sentinel"
        );
        assert_eq!(
            std::fs::read_link(path.join(second)).unwrap(),
            Path::new("existing-link-sentinel")
        );
        for attempt in 4..=COPY_NAMES {
            std::fs::write(path.join(sibling_copy_name(name, attempt)), b"occupied").unwrap();
        }
        let before = std::fs::read_dir(&path).unwrap().count();
        assert!(matches!(
            parent.copy_symlink_keep_both_with_progress(
                source(),
                &path,
                &Cancellation::default(),
                &|_| {},
            ),
            Err(CopyError::SiblingNamesExhausted)
        ));
        assert_eq!(std::fs::read_dir(&path).unwrap().count(), before);
    }

    #[test]
    fn symlink_keep_both_cancels_and_rejects_replaced_source_after_staging() {
        use std::os::unix::fs::{MetadataExt, symlink};
        for replace in [false, true] {
            let fixture = TrackedFixture::new();
            let from = fixture.0.join("from");
            let to = fixture.0.join("to");
            let name = OsStr::new("link");
            symlink("original-missing", from.join(name)).unwrap();
            let metadata = std::fs::symlink_metadata(from.join(name)).unwrap();
            let source_parent = DirectoryHandle::open(&from).unwrap();
            let target_parent = DirectoryHandle::open(&to).unwrap();
            let cancel = Cancellation::default();
            let result = target_parent.copy_symlink_keep_both_with_progress(
                CopySource {
                    parent: &source_parent,
                    displayed_parent: &from,
                    name,
                    expected_file: FileIdentity {
                        device: metadata.dev(),
                        inode: metadata.ino(),
                    },
                },
                &to,
                &cancel,
                &|phase| {
                    if phase == CopyProgress::Finalizing {
                        assert_eq!(std::fs::read_dir(&to).unwrap().count(), 1);
                        if replace {
                            std::fs::rename(from.join(name), from.join("held-original")).unwrap();
                            symlink("replacement-missing", from.join(name)).unwrap();
                        } else {
                            cancel.cancel();
                        }
                    }
                },
            );
            if replace {
                assert!(matches!(result, Err(CopyError::SourceChanged)));
                assert_eq!(
                    std::fs::read_link(from.join(name)).unwrap(),
                    Path::new("replacement-missing")
                );
                assert_eq!(
                    std::fs::symlink_metadata(from.join("held-original"))
                        .unwrap()
                        .ino(),
                    metadata.ino()
                );
            } else {
                assert!(matches!(result, Err(CopyError::Cancelled)));
            }
            assert_eq!(std::fs::read_dir(&to).unwrap().count(), 0);
        }
    }

    #[test]
    fn symlink_keep_both_rejects_replaced_destination_route_after_staging() {
        use std::os::unix::fs::{MetadataExt, symlink};
        let fixture = TrackedFixture::new();
        let from = fixture.0.join("from");
        let to = fixture.0.join("to");
        symlink("missing", from.join("link")).unwrap();
        let metadata = std::fs::symlink_metadata(from.join("link")).unwrap();
        let source_parent = DirectoryHandle::open(&from).unwrap();
        let target_parent = DirectoryHandle::open(&to).unwrap();
        let held = fixture.0.join("held-destination");
        let result = target_parent.copy_symlink_keep_both_with_progress(
            CopySource {
                parent: &source_parent,
                displayed_parent: &from,
                name: OsStr::new("link"),
                expected_file: FileIdentity {
                    device: metadata.dev(),
                    inode: metadata.ino(),
                },
            },
            &to,
            &Cancellation::default(),
            &|phase| {
                if phase == CopyProgress::Finalizing {
                    std::fs::rename(&to, &held).unwrap();
                    std::fs::create_dir(&to).unwrap();
                }
            },
        );
        assert!(matches!(result, Err(CopyError::ParentChanged)));
        assert_eq!(std::fs::read_dir(&to).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(&held).unwrap().count(), 0);
    }

    #[test]
    fn keep_both_preserves_existing_entries_and_is_bounded() {
        use std::os::unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, symlink},
        };

        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("jwm-copy-{}-{now}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let _cleanup = Cleanup(dir.clone());
        let original = OsStr::from_bytes(b"file-%20-\x80.txt");
        let first = sibling_copy_name(original, 1);
        let second = sibling_copy_name(original, 2);
        symlink("missing", dir.join(&first)).unwrap();
        std::fs::write(dir.join(original), b"source").unwrap();
        std::fs::write(dir.join(&second), b"old bytes").unwrap();
        let meta = std::fs::metadata(dir.join(original)).unwrap();
        let parent = DirectoryHandle::open(&dir).unwrap();
        let source = || CopySource {
            parent: &parent,
            displayed_parent: &dir,
            name: original,
            expected_file: FileIdentity {
                device: meta.dev(),
                inode: meta.ino(),
            },
        };

        let cancelled = Cancellation::default();
        cancelled.cancel();
        assert!(matches!(
            parent.copy_regular_keep_both(source(), &dir, &cancelled),
            Err(CopyError::Cancelled)
        ));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);
        let copy = parent
            .copy_regular_keep_both(source(), &dir, &Cancellation::default())
            .unwrap();
        assert_eq!(copy.name, sibling_copy_name(original, 3));
        let published = std::fs::symlink_metadata(dir.join(&copy.name)).unwrap();
        assert_eq!(
            copy.identity,
            FileIdentity {
                device: published.dev(),
                inode: published.ino()
            }
        );
        assert_ne!(copy.identity, source().expected_file);
        assert_eq!(copy.bytes, 6);
        assert_eq!(std::fs::read(dir.join(copy.name)).unwrap(), b"source");
        assert_eq!(
            std::fs::read_link(dir.join(first)).unwrap(),
            Path::new("missing")
        );
        assert_eq!(std::fs::read(dir.join(second)).unwrap(), b"old bytes");
        for number in 4..=COPY_NAMES {
            std::fs::write(dir.join(sibling_copy_name(original, number)), b"old").unwrap();
        }
        assert!(matches!(
            parent.copy_regular_keep_both(source(), &dir, &Cancellation::default()),
            Err(CopyError::SiblingNamesExhausted)
        ));
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            usize::from(COPY_NAMES) + 1
        );
        assert_eq!(std::fs::read(dir.join(original)).unwrap(), b"source");
    }

    struct TrackedFixture(std::path::PathBuf);

    impl TrackedFixture {
        fn new() -> Self {
            Self::new_in(&std::env::temp_dir())
        }

        fn new_in(parent: &Path) -> Self {
            use std::os::unix::fs::DirBuilderExt;
            use std::sync::atomic::{AtomicUsize, Ordering};

            // Parallel tests can observe the same clock tick on a hosted VM.
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let name = format!("jwm-tracked-copy-{}-{now}-{sequence}", std::process::id());
            let path = parent.join(name);
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .unwrap();
            for name in ["from", "to", "state"] {
                std::fs::create_dir(path.join(name)).unwrap();
            }
            std::fs::write(path.join("from/file"), b"original").unwrap();
            Self(path)
        }

        fn copy(&self, cancel: &Cancellation) -> Result<TrackedCopyReceipt, TrackedCopyError> {
            self.copy_using(cancel, JournalNamespace::Prototype)
        }

        fn copy_using(
            &self,
            cancel: &Cancellation,
            namespace: JournalNamespace,
        ) -> Result<TrackedCopyReceipt, TrackedCopyError> {
            self.copy_to(&self.0.join("to"), cancel, namespace, None)
        }

        fn copy_to(
            &self,
            to_path: &Path,
            cancel: &Cancellation,
            namespace: JournalNamespace,
            sync: Option<fn(&DirectoryHandle) -> io::Result<()>>,
        ) -> Result<TrackedCopyReceipt, TrackedCopyError> {
            use std::os::unix::fs::MetadataExt;

            let from_path = self.0.join("from");
            let from = DirectoryHandle::open(&from_path).unwrap();
            let to = DirectoryHandle::open(to_path).unwrap();
            let state = DirectoryHandle::open(&self.0.join("state")).unwrap();
            let original = std::fs::metadata(from_path.join("file")).unwrap();
            let source = CopySource {
                parent: &from,
                displayed_parent: &from_path,
                name: OsStr::new("file"),
                expected_file: FileIdentity {
                    device: original.dev(),
                    inode: original.ino(),
                },
            };
            let destination = CopyDestination {
                displayed_parent: to_path,
                name: OsStr::new("target"),
            };
            if let Some(sync) = sync {
                return to.copy_with_journal(source, destination, &state, cancel, namespace, sync);
            }
            match namespace {
                JournalNamespace::Prototype => {
                    to.copy_regular_tracked(source, destination, &state, cancel)
                }
                JournalNamespace::Managed => {
                    to.copy_regular_managed(source, destination, &state, cancel)
                }
            }
        }

        fn review(&self, slot: u8) -> crate::CopyReview {
            let state = DirectoryHandle::open(&self.0.join("state")).unwrap();
            crate::read_copy_journal(&state, slot).unwrap().review()
        }
    }

    impl Drop for TrackedFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn managed_copy_records_publication_only_in_its_own_namespace() {
        let f = TrackedFixture::new();
        let receipt = f
            .copy_using(&Cancellation::default(), JournalNamespace::Managed)
            .unwrap();
        assert_eq!(receipt.bytes, 8);
        assert!(matches!(receipt.evidence, CopyEvidence::Recorded));
        let state = DirectoryHandle::open(&f.0.join("state")).unwrap();
        let journal = crate::inspect_managed_journal(&state).unwrap();
        let [entry] = journal.numbered.occupied() else {
            panic!("expected one explicit managed record");
        };
        assert_eq!(entry.slot, receipt.slot);
        let crate::CopyJournalSlotState::Readable(record) = &entry.state else {
            panic!("expected readable managed copy evidence");
        };
        assert_eq!(record.review(), crate::CopyReview::MetadataMatches);
        assert!(!f.0.join("state/jwm-files-copy-journal-v1").exists());
        assert_eq!(std::fs::read(f.0.join("from/file")).unwrap(), b"original");
        assert_eq!(std::fs::read(f.0.join("to/target")).unwrap(), b"original");
    }

    #[test]
    fn managed_copy_syncs_the_link_before_recording_publication() {
        let f = TrackedFixture::new();
        let receipt = f
            .copy_to(
                &f.0.join("to"),
                &Cancellation::default(),
                JournalNamespace::Managed,
                Some(|directory| {
                    let linked = fs::statat(&directory.fd, "target", AtFlags::SYMLINK_NOFOLLOW)?;
                    assert_eq!(linked.st_size, 8);
                    assert!(
                        fs::statat(
                            &directory.fd,
                            "../state/jwm-files-copy-journal-v2/00/intent",
                            AtFlags::SYMLINK_NOFOLLOW
                        )
                        .is_ok()
                    );
                    assert!(matches!(
                        fs::statat(
                            &directory.fd,
                            "../state/jwm-files-copy-journal-v2/00/published",
                            AtFlags::SYMLINK_NOFOLLOW,
                        ),
                        Err(Errno::NOENT)
                    ));
                    sync_destination_directory(directory)
                }),
            )
            .unwrap();
        assert!(matches!(receipt.evidence, CopyEvidence::Recorded));
        assert_eq!(std::fs::read(f.0.join("from/file")).unwrap(), b"original");
        assert_eq!(std::fs::read(f.0.join("to/target")).unwrap(), b"original");
    }

    #[test]
    fn managed_copy_directory_sync_failure_is_published_without_retry() {
        let f = TrackedFixture::new();
        let receipt = f
            .copy_to(
                &f.0.join("to"),
                &Cancellation::default(),
                JournalNamespace::Managed,
                Some(|_| {
                    Err(io::Error::other(
                        "simulated destination directory sync failure",
                    ))
                }),
            )
            .unwrap();
        assert!(matches!(
            receipt.evidence,
            CopyEvidence::DestinationSyncUnconfirmed(_)
        ));
        let journal = f.0.join("state/jwm-files-copy-journal-v2/00");
        assert!(journal.join("intent").exists());
        assert!(!journal.join("published").exists());
        assert_eq!(std::fs::read(f.0.join("to/target")).unwrap(), b"original");
        assert_eq!(std::fs::read(f.0.join("from/file")).unwrap(), b"original");
        assert!(matches!(
            f.copy_using(&Cancellation::default(), JournalNamespace::Managed),
            Err(TrackedCopyError::Copy {
                error: CopyError::DestinationExists,
                ..
            })
        ));
        assert_eq!(std::fs::read(f.0.join("to/target")).unwrap(), b"original");
    }

    #[test]
    fn managed_copy_rechecks_the_exact_link_after_directory_sync() {
        let f = TrackedFixture::new();
        let receipt = f
            .copy_to(
                &f.0.join("to"),
                &Cancellation::default(),
                JournalNamespace::Managed,
                Some(|directory| {
                    fs::renameat(&directory.fd, "target", &directory.fd, "original-link")?;
                    let mut replacement = File::from(fs::openat(
                        &directory.fd,
                        "target",
                        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC,
                        Mode::RUSR | Mode::WUSR,
                    )?);
                    replacement.write_all(b"sentinel")?;
                    sync_destination_directory(directory)
                }),
            )
            .unwrap();
        assert!(matches!(receipt.evidence, CopyEvidence::Unattributed));
        let journal = f.0.join("state/jwm-files-copy-journal-v2/00");
        assert!(journal.join("intent").exists());
        assert!(!journal.join("published").exists());
        assert_eq!(std::fs::read(f.0.join("to/target")).unwrap(), b"sentinel");
        assert_eq!(
            std::fs::read(f.0.join("to/original-link")).unwrap(),
            b"original"
        );
        assert_eq!(std::fs::read(f.0.join("from/file")).unwrap(), b"original");
    }

    #[test]
    fn managed_copy_syncs_a_destination_on_another_device_without_source_removal() {
        use std::os::unix::fs::MetadataExt;

        let source = TrackedFixture::new_in(Path::new("/tmp"));
        let target = TrackedFixture::new_in(Path::new("/dev/shm"));
        let from_path = source.0.join("from/file");
        let to_path = target.0.join("to");
        let before = std::fs::metadata(&from_path).unwrap();
        assert_ne!(before.dev(), std::fs::metadata(&to_path).unwrap().dev());
        let receipt = source
            .copy_to(
                &to_path,
                &Cancellation::default(),
                JournalNamespace::Managed,
                None,
            )
            .unwrap();
        assert!(matches!(receipt.evidence, CopyEvidence::Recorded));
        assert_eq!(std::fs::read(to_path.join("target")).unwrap(), b"original");
        assert_eq!(std::fs::read(&from_path).unwrap(), b"original");
        assert_eq!(std::fs::metadata(&from_path).unwrap().ino(), before.ino());
    }

    #[test]
    fn prototype_copy_keeps_its_existing_directory_sync_contract() {
        let f = TrackedFixture::new();
        let receipt = f
            .copy_to(
                &f.0.join("to"),
                &Cancellation::default(),
                JournalNamespace::Prototype,
                Some(|_| panic!("prototype copy must not request managed directory sync")),
            )
            .unwrap();
        assert!(matches!(receipt.evidence, CopyEvidence::Recorded));
        assert_eq!(f.review(receipt.slot), crate::CopyReview::MetadataMatches);
    }

    #[test]
    fn managed_copy_full_journal_does_not_fallback_or_publish() {
        use std::os::unix::fs::DirBuilderExt as _;

        let f = TrackedFixture::new();
        let journal = f.0.join("state/jwm-files-copy-journal-v2");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&journal)
            .unwrap();
        for slot in 0..crate::COPY_JOURNAL_SLOTS {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(journal.join(format!("{slot:02}")))
                .unwrap();
        }
        assert!(matches!(
            f.copy_using(&Cancellation::default(), JournalNamespace::Managed),
            Err(TrackedCopyError::Intent(error)) if error.kind() == io::ErrorKind::StorageFull
        ));
        assert_eq!(std::fs::read_dir(f.0.join("to")).unwrap().count(), 0);
        assert!(!f.0.join("state/jwm-files-copy-journal-v1").exists());
        assert_eq!(std::fs::read(f.0.join("from/file")).unwrap(), b"original");
    }

    #[test]
    fn tracked_copy_records_the_exact_post_link_output() {
        let f = TrackedFixture::new();
        let receipt = f.copy(&Cancellation::default()).unwrap();
        assert_eq!(receipt.bytes, 8);
        assert!(matches!(receipt.evidence, CopyEvidence::Recorded));
        assert_eq!(f.review(receipt.slot), crate::CopyReview::MetadataMatches);
        assert_eq!(std::fs::read(f.0.join("to/target")).unwrap(), b"original");
        assert_eq!(std::fs::read(f.0.join("from/file")).unwrap(), b"original");
    }

    #[test]
    fn tracked_copy_never_attributes_a_same_size_post_link_replacement() {
        let f = TrackedFixture::new();
        let to = f.0.join("to");
        let receipt = publication_probe::with_probe(
            move |point, name| {
                if point == publication_probe::Point::After {
                    std::fs::rename(to.join(name), to.join("actual")).unwrap();
                    std::fs::write(to.join(name), b"sentinel").unwrap();
                }
            },
            || f.copy(&Cancellation::default()),
        )
        .unwrap();
        assert!(matches!(receipt.evidence, CopyEvidence::Unattributed));
        assert_eq!(
            f.review(receipt.slot),
            crate::CopyReview::PresentWithoutPublicationRecord
        );
        assert_eq!(std::fs::read(f.0.join("to/target")).unwrap(), b"sentinel");
        assert_eq!(std::fs::read(f.0.join("to/actual")).unwrap(), b"original");
        assert_eq!(std::fs::read(f.0.join("from/file")).unwrap(), b"original");
    }

    #[test]
    fn tracked_copy_refuses_publication_if_intent_storage_is_unsafe() {
        use std::os::unix::fs::symlink;

        let f = TrackedFixture::new();
        let journal = f.0.join("state/jwm-files-copy-journal-v1");
        symlink(f.0.join("to"), journal).unwrap();
        assert!(matches!(
            f.copy(&Cancellation::default()),
            Err(TrackedCopyError::Intent(_))
        ));
        assert_eq!(std::fs::read_dir(f.0.join("to")).unwrap().count(), 0);
        assert_eq!(std::fs::read(f.0.join("from/file")).unwrap(), b"original");
    }

    #[test]
    fn tracked_copy_at_capacity_with_no_readable_intents_never_links() {
        use std::os::unix::fs::DirBuilderExt;

        let f = TrackedFixture::new();
        let journal = f.0.join("state/jwm-files-copy-journal-v1");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&journal)
            .unwrap();
        for slot in 0..crate::COPY_JOURNAL_SLOTS {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(journal.join(format!("{slot:02}")))
                .unwrap();
        }

        let state = DirectoryHandle::open(&f.0.join("state")).unwrap();
        assert!(matches!(
            crate::read_copy_journal(&state, 0),
            Err(error) if error.kind() == io::ErrorKind::NotFound
        ));
        assert!(matches!(
            f.copy(&Cancellation::default()),
            Err(TrackedCopyError::Intent(error)) if error.kind() == io::ErrorKind::StorageFull
        ));
        assert_eq!(std::fs::read_dir(f.0.join("to")).unwrap().count(), 0);
        assert_eq!(std::fs::read(f.0.join("from/file")).unwrap(), b"original");
    }

    #[test]
    fn tracked_copy_cancellation_only_keeps_a_late_reserved_intent() {
        let f = TrackedFixture::new();
        let cancelled = Cancellation::default();
        cancelled.cancel();
        assert!(matches!(
            f.copy(&cancelled),
            Err(TrackedCopyError::Copy {
                error: CopyError::Cancelled,
                intent_slot: None
            })
        ));
        assert_eq!(std::fs::read_dir(f.0.join("state")).unwrap().count(), 0);
        let late = std::sync::Arc::new(Cancellation::default());
        let in_probe = late.clone();
        let result = publication_probe::with_probe(
            move |point, _| {
                if point == publication_probe::Point::Before {
                    in_probe.cancel();
                }
            },
            || f.copy(&late),
        );
        let Err(TrackedCopyError::Copy {
            error: CopyError::Cancelled,
            intent_slot: Some(slot),
        }) = result
        else {
            panic!("expected cancellation after recorded intent: {result:?}");
        };
        assert_eq!(f.review(slot), crate::CopyReview::DestinationMissing);
        assert!(!f.0.join("to/target").exists());
    }

    #[test]
    fn tracked_copy_does_not_turn_an_observation_failure_into_retry() {
        let f = TrackedFixture::new();
        let scratch =
            f.0.join("state/jwm-files-copy-journal-v1/00/.published.writing");
        let receipt = publication_probe::with_probe(
            move |point, _| {
                if point == publication_probe::Point::After {
                    std::fs::write(&scratch, b"interrupted").unwrap();
                }
            },
            || f.copy(&Cancellation::default()),
        )
        .unwrap();
        assert!(matches!(
            receipt.evidence,
            CopyEvidence::RecordUnavailable(_)
        ));
        assert_eq!(
            f.review(receipt.slot),
            crate::CopyReview::PresentWithoutPublicationRecord
        );
        assert_eq!(std::fs::read(f.0.join("to/target")).unwrap(), b"original");
    }

    #[test]
    fn progress_tracks_sparse_logical_bytes_before_publication_and_can_cancel() {
        use std::{
            cell::RefCell,
            os::unix::fs::{FileExt, MetadataExt},
        };

        let fixture = TrackedFixture::new();
        let source_path = fixture.0.join("from");
        let target_path = fixture.0.join("to");
        let input = std::fs::OpenOptions::new()
            .write(true)
            .open(source_path.join("file"))
            .unwrap();
        input.set_len(4 * 1024 * 1024).unwrap();
        input.write_at(b"tail", 2 * 1024 * 1024).unwrap();
        let metadata = input.metadata().unwrap();
        let source_parent = DirectoryHandle::open(&source_path).unwrap();
        let target_parent = DirectoryHandle::open(&target_path).unwrap();
        let source = || CopySource {
            parent: &source_parent,
            displayed_parent: &source_path,
            name: OsStr::new("file"),
            expected_file: FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            },
        };
        let destination = || CopyDestination {
            displayed_parent: &target_path,
            name: OsStr::new("copied"),
        };
        let events = RefCell::new(Vec::new());
        let progress = |event| {
            assert!(
                !target_path.join("copied").exists(),
                "progress is pre-publication"
            );
            events.borrow_mut().push(event);
        };
        let receipt = target_parent
            .copy_regular_no_replace_with_progress(
                source(),
                destination(),
                &Cancellation::default(),
                &progress,
            )
            .unwrap();
        assert_eq!(receipt.bytes, metadata.len());
        assert_eq!(
            std::fs::metadata(target_path.join("copied")).unwrap().len(),
            metadata.len()
        );
        let events = events.into_inner();
        assert_eq!(events.first(), Some(&CopyProgress::Preparing));
        assert_eq!(events.last(), Some(&CopyProgress::Finalizing));
        let bytes = events
            .iter()
            .filter_map(|event| match event {
                CopyProgress::Staging { completed, total } => {
                    assert_eq!(*total, metadata.len());
                    Some(*completed)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(bytes.first(), Some(&0));
        assert_eq!(bytes.last(), Some(&metadata.len()));
        assert!(bytes.windows(2).all(|pair| pair[0] <= pair[1]));
        std::fs::remove_file(target_path.join("copied")).unwrap();
        let cancel = Cancellation::default();
        let stop = |event| {
            if matches!(event, CopyProgress::Staging { completed, .. } if completed > 0) {
                cancel.cancel();
            }
        };
        assert!(matches!(
            target_parent.copy_regular_no_replace_with_progress(
                source(),
                destination(),
                &cancel,
                &stop
            ),
            Err(CopyError::Cancelled)
        ));
        assert!(!target_path.join("copied").exists());
        assert!(source_path.join("file").exists());
    }

    #[test]
    fn cancellation_between_chunks_and_source_size_changes_stop_copy() {
        struct Cancelling<'a>(&'a Cancellation);
        impl Read for Cancelling<'_> {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                self.0.cancel();
                output[0] = 7;
                Ok(1)
            }
        }
        let cancel = Cancellation::default();
        let mut output = Vec::new();
        assert!(matches!(
            copy_chunks(Cancelling(&cancel), &mut output, 2, &cancel, None),
            Err(CopyError::Cancelled)
        ));
        assert_eq!(output, [7]);
        for (input, expected) in [(b"a".as_slice(), 2), (b"ab".as_slice(), 1)] {
            assert!(matches!(
                copy_chunks(input, io::sink(), expected, &Cancellation::default(), None),
                Err(CopyError::SourceChanged)
            ));
        }
    }

    #[test]
    fn durable_observed_copy_refuses_source_version_edited_after_selection() {
        let fixture = TrackedFixture::new();
        let from_path = fixture.0.join("from");
        let to_path = fixture.0.join("to");
        let from = DirectoryHandle::open(&from_path).unwrap();
        let to = DirectoryHandle::open(&to_path).unwrap();
        let before = fs::statat(&from.fd, "file", AtFlags::SYMLINK_NOFOLLOW).unwrap();
        std::fs::write(from_path.join("file"), b"new version with same inode").unwrap();
        let result = to.copy_regular_durable_with_observation(
            CopySource {
                parent: &from,
                displayed_parent: &from_path,
                name: OsStr::new("file"),
                expected_file: FileIdentity {
                    device: before.st_dev,
                    inode: before.st_ino,
                },
            },
            CopyDestination {
                displayed_parent: &to_path,
                name: OsStr::new("output"),
            },
            &Cancellation::default(),
            content_observation(&before),
        );
        assert!(matches!(result, Err(CopyError::SourceChanged)));
        assert_eq!(std::fs::read_dir(to_path).unwrap().count(), 0);
    }
}
