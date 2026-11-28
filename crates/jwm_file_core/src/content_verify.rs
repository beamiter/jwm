//! Read-only regular-file byte verification for local move recovery.
use crate::{Cancellation, DirectoryHandle, FileIdentity};
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, Stat};
use std::fs::File;
use std::os::{fd::AsRawFd, unix::fs::FileExt};
use std::{ffi::OsStr, fmt, io, path::Path};

const CHUNK: usize = 64 * 1024;

pub struct ContentSelection<'a> {
    pub parent: &'a DirectoryHandle,
    pub displayed_parent: &'a Path,
    pub name: &'a OsStr,
    pub identity: FileIdentity,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContentMatch {
    Equal,
    Different,
}

#[derive(Debug)]
pub enum ContentVerifyError {
    InvalidName,
    SelectionChanged,
    NotRegular,
    Cancelled,
    Io(io::Error),
}

impl fmt::Display for ContentVerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName => f.write_str("expected a single file name"),
            Self::SelectionChanged => f.write_str("file selection or contents changed"),
            Self::NotRegular => f.write_str("expected a regular file"),
            Self::Cancelled => f.write_str("file comparison cancelled"),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ContentVerifyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

fn check(cancel: &Cancellation) -> Result<(), ContentVerifyError> {
    cancel.check().map_err(|_| ContentVerifyError::Cancelled)
}

fn io_error(error: rustix::io::Errno) -> ContentVerifyError {
    path_error(error.into())
}

fn path_error(error: io::Error) -> ContentVerifyError {
    match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => {
            ContentVerifyError::SelectionChanged
        }
        _ => ContentVerifyError::Io(error),
    }
}

fn observation(stat: &Stat) -> Result<crate::CopyObservation, ContentVerifyError> {
    crate::CopyObservation::from_stat(stat).ok_or(ContentVerifyError::SelectionChanged)
}

impl ContentSelection<'_> {
    fn verify_parent(&self) -> Result<(), ContentVerifyError> {
        let path =
            DirectoryHandle::open_without_symlinks(self.displayed_parent).map_err(path_error)?;
        if path.identity() != self.parent.identity() {
            return Err(ContentVerifyError::SelectionChanged);
        }
        Ok(())
    }

    fn open(&self) -> Result<(File, crate::CopyObservation), ContentVerifyError> {
        if !crate::mkdir::single_name(self.name) {
            return Err(ContentVerifyError::InvalidName);
        }
        self.verify_parent()?;
        let pin = fs::openat(
            &self.parent.fd,
            self.name,
            OFlags::PATH | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(io_error)?;
        let stat = fs::fstat(&pin).map_err(io_error)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(ContentVerifyError::NotRegular);
        }
        let original = observation(&stat)?;
        if original.file != self.identity {
            return Err(ContentVerifyError::SelectionChanged);
        }
        let file = File::open(format!("/proc/self/fd/{}", pin.as_raw_fd()))
            .map_err(ContentVerifyError::Io)?;
        self.recheck(&file, original)?;
        Ok((file, original))
    }

    fn recheck(
        &self,
        file: &File,
        expected: crate::CopyObservation,
    ) -> Result<(), ContentVerifyError> {
        self.verify_parent()?;
        let pin = fs::fstat(file).map_err(io_error)?;
        let name =
            fs::statat(&self.parent.fd, self.name, AtFlags::SYMLINK_NOFOLLOW).map_err(io_error)?;
        if observation(&pin)? != expected || observation(&name)? != expected {
            return Err(ContentVerifyError::SelectionChanged);
        }
        Ok(())
    }
}

/// Compare the observed bytes of two selected regular files on a worker.
/// This never modifies a file namespace and uses bounded buffers. A matching
/// observation does not stop external writers or authorize source retirement.
pub fn compare_regular_content(
    left: ContentSelection<'_>,
    right: ContentSelection<'_>,
    cancel: &Cancellation,
) -> Result<ContentMatch, ContentVerifyError> {
    compare_regular_content_then(left, right, cancel, || {})
}

fn compare_regular_content_then(
    left: ContentSelection<'_>,
    right: ContentSelection<'_>,
    cancel: &Cancellation,
    before_recheck: impl FnOnce(),
) -> Result<ContentMatch, ContentVerifyError> {
    check(cancel)?;
    let (a, ao) = left.open()?;
    check(cancel)?;
    let (b, bo) = right.open()?;
    let result = if ao.size == bo.size {
        compare_bytes(&a, &b, ao.size, cancel)
    } else {
        Ok(ContentMatch::Different)
    };
    before_recheck();
    check(cancel)?;
    left.recheck(&a, ao)?;
    right.recheck(&b, bo)?;
    check(cancel)?;
    result
}

fn compare_bytes(
    left: &File,
    right: &File,
    size: u64,
    cancel: &Cancellation,
) -> Result<ContentMatch, ContentVerifyError> {
    let (mut a, mut b) = (vec![0; CHUNK], vec![0; CHUNK]);
    let mut offset = 0;
    while offset < size {
        check(cancel)?;
        let len = (size - offset).min(CHUNK as u64) as usize;
        left.read_exact_at(&mut a[..len], offset)
            .map_err(ContentVerifyError::Io)?;
        check(cancel)?;
        right
            .read_exact_at(&mut b[..len], offset)
            .map_err(ContentVerifyError::Io)?;
        if a[..len] != b[..len] {
            return Ok(ContentMatch::Different);
        }
        offset += len as u64;
    }
    for file in [left, right] {
        check(cancel)?;
        loop {
            match file.read_at(&mut a[..1], size) {
                Ok(0) => break,
                Ok(_) => return Err(ContentVerifyError::SelectionChanged),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => check(cancel)?,
                Err(error) => return Err(ContentVerifyError::Io(error)),
            }
        }
    }
    Ok(ContentMatch::Equal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, symlink};
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Fixture {
        root: PathBuf,
        parent: DirectoryHandle,
    }

    impl Fixture {
        fn new() -> Self {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("jwm-content-{}-{now}", std::process::id()));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&root)
                .unwrap();
            let parent = DirectoryHandle::open(&root).unwrap();
            Self { root, parent }
        }

        fn item<'a>(&'a self, name: &'a str) -> ContentSelection<'a> {
            let info = std::fs::symlink_metadata(self.root.join(name)).unwrap();
            ContentSelection {
                parent: &self.parent,
                displayed_parent: &self.root,
                name: OsStr::new(name),
                identity: FileIdentity {
                    device: info.dev(),
                    inode: info.ino(),
                },
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn content_compare_checks_chunks_and_empty_files() {
        let f = Fixture::new();
        let a = f.root.join("a");
        let b = f.root.join("b");
        let cancel = Cancellation::default();
        let compare = || compare_regular_content(f.item("a"), f.item("b"), &cancel).unwrap();
        std::fs::write(&a, []).unwrap();
        std::fs::write(&b, []).unwrap();
        assert_eq!(compare(), ContentMatch::Equal);
        let body = vec![7; CHUNK * 2 + 3];
        std::fs::write(&a, &body).unwrap();
        assert_eq!(compare(), ContentMatch::Different);
        std::fs::write(&b, &body).unwrap();
        assert_eq!(compare(), ContentMatch::Equal);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&b)
            .unwrap()
            .write_all_at(&[9], (CHUNK * 2) as u64)
            .unwrap();
        assert_eq!(compare(), ContentMatch::Different);
        assert_eq!(std::fs::read(&a).unwrap(), body);
    }

    #[test]
    fn content_compare_refuses_equivalent_replacement_and_unsafe_leaf() {
        let f = Fixture::new();
        let a = f.root.join("a");
        let b = f.root.join("b");
        let retired = f.root.join("retired");
        std::fs::write(&a, b"same").unwrap();
        std::fs::write(&b, b"same").unwrap();
        let cancel = Cancellation::default();
        let result = compare_regular_content_then(f.item("a"), f.item("b"), &cancel, || {
            std::fs::rename(&b, &retired).unwrap();
            std::fs::write(&b, b"same").unwrap();
        });
        assert!(matches!(result, Err(ContentVerifyError::SelectionChanged)));
        assert_eq!(std::fs::read(&b).unwrap(), b"same");
        assert_eq!(std::fs::read(&retired).unwrap(), b"same");
        symlink(&retired, f.root.join("alias")).unwrap();
        assert!(matches!(
            compare_regular_content(f.item("a"), f.item("alias"), &cancel),
            Err(ContentVerifyError::NotRegular)
        ));
    }

    #[test]
    fn content_compare_does_not_equate_later_writes_through_held_source() {
        let f = Fixture::new();
        let source = f.root.join("source");
        let held = f.root.join("held");
        let target = f.root.join("target");
        std::fs::write(&source, b"first").unwrap();
        std::fs::write(&target, b"first").unwrap();
        let old_writer = std::fs::OpenOptions::new()
            .write(true)
            .open(&source)
            .unwrap();
        std::fs::rename(&source, &held).unwrap();
        std::fs::write(&source, b"new independent entry").unwrap();
        let cancel = Cancellation::default();
        assert_eq!(
            compare_regular_content(f.item("held"), f.item("target"), &cancel).unwrap(),
            ContentMatch::Equal
        );
        let outcome =
            compare_regular_content_then(f.item("held"), f.item("target"), &cancel, || {
                old_writer.write_all_at(b"later", 0).unwrap();
                old_writer
                    .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1))
                    .unwrap();
            });
        assert!(matches!(outcome, Err(ContentVerifyError::SelectionChanged)));
        assert_eq!(
            compare_regular_content(f.item("held"), f.item("target"), &cancel).unwrap(),
            ContentMatch::Different
        );
        assert_eq!(std::fs::read(held).unwrap(), b"later");
        assert_eq!(std::fs::read(target).unwrap(), b"first");
        assert_eq!(std::fs::read(source).unwrap(), b"new independent entry");
    }

    #[test]
    fn content_compare_reports_cancel_and_read_failure_without_a_match() {
        let f = Fixture::new();
        let a = f.root.join("a");
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(f.root.join("b"), b"x").unwrap();
        let cancel = Cancellation::default();
        assert!(matches!(
            compare_regular_content_then(f.item("a"), f.item("b"), &cancel, || cancel.cancel()),
            Err(ContentVerifyError::Cancelled)
        ));
        assert!(matches!(
            compare_regular_content(f.item("a"), f.item("b"), &cancel),
            Err(ContentVerifyError::Cancelled)
        ));
        let file = File::open(a).unwrap();
        assert!(matches!(
            compare_bytes(&file, &file, 2, &Cancellation::default()),
            Err(ContentVerifyError::Io(error)) if error.kind() == io::ErrorKind::UnexpectedEof
        ));
    }
}
