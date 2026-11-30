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
pub(crate) use portable::preserve_metadata;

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

pub struct CopySource<'a> {
    pub parent: &'a DirectoryHandle,
    pub displayed_parent: &'a Path,
    pub name: &'a OsStr,
    pub expected_file: FileIdentity,
}

pub struct CopyDestination<'a> {
    pub displayed_parent: &'a Path,
    pub name: &'a OsStr,
}

#[derive(Debug, Eq, PartialEq)]
pub struct CopyReceipt {
    pub bytes: u64,
}

#[derive(Debug, Eq, PartialEq)]
pub struct CopySiblingReceipt {
    pub name: OsString,
    pub bytes: u64,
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
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for CopyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::StagingUnavailable(error) | Self::Io(error) => Some(error),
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

fn fd_path(file: &impl AsRawFd) -> String {
    format!("/proc/self/fd/{}", file.as_raw_fd())
}

fn copy_chunks(
    mut source: impl Read,
    mut destination: impl Write,
    expected: u64,
    cancel: &Cancellation,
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
        }
        cursor = end;
    }
    check(cancel)?;
    // This creates any trailing hole and handles a completely sparse file.
    output.set_len(size).map_err(CopyError::Io)?;
    Ok(true)
}

fn copy_payload(
    input: &File,
    output: &File,
    size: u64,
    cancel: &Cancellation,
) -> Result<u64, CopyError> {
    if size == 0 {
        // Some virtual files report zero bytes but produce data. Keep the
        // existing exact-size check instead of claiming an empty copy.
        return copy_chunks(input, output, size, cancel);
    }
    if copy_reported_extents(input, output, size, cancel)? {
        return Ok(size);
    }
    check(cancel)?;
    // Some providers cannot enumerate extents. Reset private staging before
    // repeating the ordinary capped copy, including on a late unsupported seek.
    output.set_len(0).map_err(CopyError::Io)?;
    fs::seek(input, SeekFrom::Start(0)).map_err(io_error)?;
    fs::seek(output, SeekFrom::Start(0)).map_err(io_error)?;
    copy_chunks(input, output, size, cancel)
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
        check(cancel)?;
        if !crate::mkdir::single_name(source.name) || !crate::mkdir::single_name(destination.name) {
            return Err(CopyError::InvalidName);
        }
        verify_parent(source.parent, source.displayed_parent)?;
        verify_parent(self, destination.displayed_parent)?;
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
        verify_parent(source.parent, source.displayed_parent)?;
        verify_parent(self, destination.displayed_parent)?;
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
        staging.publish(destination.name)?;
        Ok(CopyReceipt { bytes: 0 })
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
            None,
            Some(&mut tracking),
        );
        let intent_slot = tracking.intent.as_ref().map(CopyJournalReservation::slot);
        match result {
            Ok(receipt) => Ok(TrackedCopyReceipt {
                bytes: receipt.bytes,
                // Only this literal operation accepts tracking; its link
                // cannot execute until a reservation has supplied this slot.
                slot: intent_slot.expect("tracked publication has a journal intent"),
                evidence: tracking.evidence,
            }),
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
            None,
            None,
        )
    }

    pub(crate) fn copy_with_observation(
        &self,
        source: CopySource<'_>,
        destination: CopyDestination<'_>,
        cancel: &Cancellation,
        expected: Option<[i128; 5]>,
    ) -> Result<CopyReceipt, CopyError> {
        self.copy_with_naming(
            source,
            destination.displayed_parent,
            PublishName::Literal(destination.name),
            cancel,
            expected,
            None,
        )
        .map(|receipt| CopyReceipt {
            bytes: receipt.bytes,
        })
    }

    fn copy_with_naming(
        &self,
        source: CopySource<'_>,
        displayed_parent: &Path,
        naming: PublishName<'_>,
        cancel: &Cancellation,
        expected: Option<[i128; 5]>,
        tracking: Option<&mut CopyTracking<'_>>,
    ) -> Result<CopySiblingReceipt, CopyError> {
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
        let size = u64::try_from(before.st_size).map_err(|_| CopyError::SourceChanged)?;
        let bytes = copy_payload(&input, output, size, cancel)?;
        preserve_metadata(output, &before).map_err(CopyError::Io)?;
        check(cancel)?;
        output.sync_all().map_err(CopyError::Io)?;
        let after = fs::fstat(&pin).map_err(io_error)?;
        if !same_content_observation(&before, &after) {
            return Err(CopyError::SourceChanged);
        }
        let publish = |name: &OsStr| {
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
                if let Some(tracking) = tracking {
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
                        Ok(()) => return Ok(CopySiblingReceipt { name, bytes }),
                        Err(CopyError::DestinationExists) => continue,
                        Err(error) => return Err(error),
                    }
                }
                return Err(CopyError::SiblingNamesExhausted);
            }
        };
        Ok(CopySiblingReceipt { name, bytes })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let name = format!("jwm-tracked-copy-{}-{now}", std::process::id());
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
            copy_chunks(Cancelling(&cancel), &mut output, 2, &cancel),
            Err(CopyError::Cancelled)
        ));
        assert_eq!(output, [7]);
        for (input, expected) in [(b"a".as_slice(), 2), (b"ab".as_slice(), 1)] {
            assert!(matches!(
                copy_chunks(input, io::sink(), expected, &Cancellation::default()),
                Err(CopyError::SourceChanged)
            ));
        }
    }
}
