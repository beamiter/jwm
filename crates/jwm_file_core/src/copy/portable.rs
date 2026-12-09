//! Destination-side staging for filesystems without anonymous temporary files.
use super::{CopyError, fd_path};
use crate::{DirectoryHandle, FileIdentity};
use rustix::{
    fs::{self, AtFlags, CWD, FileType, Mode, OFlags, RenameFlags, Stat, Timestamps},
    io::Errno,
};
use std::{
    borrow::Borrow,
    ffi::{OsStr, OsString},
    fs::File,
    io,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

static NEXT: AtomicU64 = AtomicU64::new(0);

pub(crate) type Staging<'a> = FileStaging<&'a DirectoryHandle>;
pub(crate) type Namespace<'a> = StageNamespace<&'a DirectoryHandle>;

pub(crate) struct FileStaging<P: Borrow<DirectoryHandle>> {
    pub(crate) file: File,
    target: StageTarget<P>,
}

enum StageTarget<P: Borrow<DirectoryHandle>> {
    Anonymous(P),
    Named(StageNamespace<P>),
}

pub(super) fn temporary_name() -> OsString {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        ".jwm-files-part-{}-{stamp}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
    .into()
}

fn identity(stat: &Stat) -> FileIdentity {
    FileIdentity {
        device: stat.st_dev,
        inode: stat.st_ino,
    }
}

pub(crate) struct StageNamespace<P: Borrow<DirectoryHandle>> {
    parent: P,
    pub(crate) directory: DirectoryHandle,
    name: OsString,
    cleanup: bool,
}

impl<P: Borrow<DirectoryHandle>> StageNamespace<P> {
    pub(crate) fn create(parent: P) -> Result<Self, CopyError> {
        let directory_fd = &parent.borrow().fd;
        for _ in 0..32 {
            let name = temporary_name();
            match fs::mkdirat(directory_fd, &name, Mode::RWXU) {
                Ok(()) => {}
                Err(Errno::EXIST) => continue,
                Err(error) => return Err(CopyError::StagingUnavailable(error.into())),
            }
            let fd = fs::openat(
                directory_fd,
                &name,
                OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|error| CopyError::StagingUnavailable(error.into()))?;
            let directory =
                DirectoryHandle::from_directory_fd(fd).map_err(CopyError::StagingUnavailable)?;
            let current = fs::fstat(&directory.fd).map_err(super::io_error)?;
            if current.st_uid != rustix::process::geteuid().as_raw() || current.st_mode & 0o022 != 0
            {
                return Err(CopyError::StagingUnavailable(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "copy staging namespace is writable by another user",
                )));
            }
            return Ok(Self {
                parent,
                directory,
                name,
                cleanup: true,
            });
        }
        Err(CopyError::StagingUnavailable(
            io::ErrorKind::AlreadyExists.into(),
        ))
    }

    pub(crate) fn name(&self) -> &OsStr {
        &self.name
    }

    pub(crate) fn retain(&mut self) {
        self.cleanup = false;
    }

    pub(super) fn cleanup_on_drop(&mut self) {
        self.cleanup = true;
    }

    pub(crate) fn open_retained(
        parent: P,
        name: &OsStr,
        expected: FileIdentity,
    ) -> Result<Self, CopyError> {
        use std::os::unix::ffi::OsStrExt;
        if !crate::mkdir::single_name(name)
            || name.len() > 255
            || !name.as_bytes().starts_with(b".jwm-files-part-")
        {
            return Err(CopyError::InvalidName);
        }
        let fd = fs::openat(
            &parent.borrow().fd,
            name,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(super::io_error)?;
        let directory = DirectoryHandle::from_directory_fd(fd).map_err(CopyError::Io)?;
        let current = fs::fstat(&directory.fd).map_err(super::io_error)?;
        if directory.identity() != expected
            || current.st_uid != rustix::process::geteuid().as_raw()
            || !matches!(current.st_mode & 0o7777, 0o700 | 0o2700)
        {
            return Err(CopyError::Io(io::Error::other(
                "resumable copy namespace changed",
            )));
        }
        Ok(Self {
            parent,
            directory,
            name: name.to_owned(),
            cleanup: false,
        })
    }

    pub(crate) fn verify_name(&self) -> io::Result<()> {
        let held = fs::fstat(&self.directory.fd)?;
        let named = fs::statat(
            &self.parent.borrow().fd,
            &self.name,
            AtFlags::SYMLINK_NOFOLLOW,
        )?;
        if identity(&named) != self.directory.identity()
            || identity(&held) != self.directory.identity()
            || FileType::from_raw_mode(named.st_mode) != FileType::Directory
            || held.st_uid != rustix::process::geteuid().as_raw()
            || !matches!(held.st_mode & 0o7777, 0o700 | 0o2700)
        {
            return Err(io::Error::other("resumable copy namespace changed"));
        }
        Ok(())
    }

    pub(crate) fn remove_empty(&self) -> io::Result<()> {
        self.verify_name()?;
        fs::unlinkat(&self.parent.borrow().fd, &self.name, AtFlags::REMOVEDIR)?;
        Ok(())
    }

    pub(super) fn publish_payload(&self, file: &File, name: &OsStr) -> Result<(), Errno> {
        let pinned = fs::fstat(file)?;
        let named = fs::statat(&self.directory.fd, "payload", AtFlags::SYMLINK_NOFOLLOW)?;
        if identity(&pinned) != identity(&named)
            || FileType::from_raw_mode(named.st_mode) != FileType::RegularFile
        {
            return Err(Errno::STALE);
        }
        fs::renameat_with(
            &self.directory.fd,
            "payload",
            &self.parent.borrow().fd,
            name,
            RenameFlags::NOREPLACE,
        )
    }
}

impl<P: Borrow<DirectoryHandle>> Drop for StageNamespace<P> {
    fn drop(&mut self) {
        if self.cleanup
            && let Ok(current) = fs::statat(
                &self.parent.borrow().fd,
                &self.name,
                AtFlags::SYMLINK_NOFOLLOW,
            )
            && identity(&current) == self.directory.identity()
        {
            let _ = fs::unlinkat(&self.parent.borrow().fd, &self.name, AtFlags::REMOVEDIR);
        }
    }
}

impl<P: Borrow<DirectoryHandle>> FileStaging<P> {
    pub(crate) fn create(parent: P) -> Result<Self, CopyError> {
        match fs::openat(
            &parent.borrow().fd,
            ".",
            OFlags::TMPFILE | OFlags::WRONLY | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(fd) => Ok(Self {
                file: File::from(fd),
                target: StageTarget::Anonymous(parent),
            }),
            Err(Errno::OPNOTSUPP | Errno::ISDIR | Errno::INVAL | Errno::NOSYS) => {
                Self::create_named(parent)
            }
            Err(error) => Err(CopyError::StagingUnavailable(error.into())),
        }
    }

    pub(super) fn create_named(parent: P) -> Result<Self, CopyError> {
        let namespace = StageNamespace::create(parent)?;
        let file = fs::openat(
            &namespace.directory.fd,
            "payload",
            OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|error| CopyError::StagingUnavailable(error.into()))?;
        Ok(Self {
            file: File::from(file),
            target: StageTarget::Named(namespace),
        })
    }

    pub(super) fn parent(&self) -> &DirectoryHandle {
        match &self.target {
            StageTarget::Anonymous(parent) => parent.borrow(),
            StageTarget::Named(stage) => stage.parent.borrow(),
        }
    }

    pub(super) fn verify_private(&self) -> Result<Stat, CopyError> {
        let current = fs::fstat(&self.file).map_err(super::io_error)?;
        if let StageTarget::Named(stage) = &self.target {
            stage.verify_name().map_err(CopyError::StagingUnavailable)?;
            let payload = fs::statat(&stage.directory.fd, "payload", AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|error| CopyError::StagingUnavailable(error.into()))?;
            if identity(&current) != identity(&payload)
                || FileType::from_raw_mode(payload.st_mode) != FileType::RegularFile
            {
                return Err(CopyError::SourceChanged);
            }
        }
        if current.st_uid != rustix::process::geteuid().as_raw() || current.st_mode & 0o077 != 0 {
            return Err(CopyError::StagingUnavailable(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "file staging is visible to another user",
            )));
        }
        Ok(current)
    }

    pub(crate) fn publish(&self, name: &OsStr) -> Result<(), Errno> {
        match &self.target {
            StageTarget::Anonymous(parent) => fs::linkat(
                CWD,
                fd_path(&self.file),
                &parent.borrow().fd,
                name,
                AtFlags::SYMLINK_FOLLOW,
            ),
            StageTarget::Named(staged) => staged.publish_payload(&self.file, name),
        }
    }
}

impl<P: Borrow<DirectoryHandle>> Drop for FileStaging<P> {
    fn drop(&mut self) {
        if let StageTarget::Named(name) = &self.target
            && let (Ok(named), Ok(pinned)) = (
                fs::statat(&name.directory.fd, "payload", AtFlags::SYMLINK_NOFOLLOW),
                fs::fstat(&self.file),
            )
            && identity(&named) == identity(&pinned)
        {
            let _ = fs::unlinkat(&name.directory.fd, "payload", AtFlags::empty());
        }
    }
}

/// Preserve ordinary permissions, including execute bits, without propagating
/// setuid or setgid. Filesystems may round timestamps to their own precision.
pub(crate) fn preserve_metadata(output: &File, source: &Stat) -> io::Result<()> {
    fs::fchmod(output, Mode::from_raw_mode(source.st_mode & 0o777))?;
    fs::futimens(
        output,
        &Timestamps {
            last_access: fs::Timespec {
                tv_sec: source.st_atime,
                tv_nsec: source.st_atime_nsec as _,
            },
            last_modification: fs::Timespec {
                tv_sec: source.st_mtime,
                tv_nsec: source.st_mtime_nsec as _,
            },
        },
    )?;
    Ok(())
}

pub(super) struct StagedLink<'a> {
    namespace: Namespace<'a>,
    identity: FileIdentity,
}

impl<'a> StagedLink<'a> {
    pub(super) fn identity(&self) -> FileIdentity {
        self.identity
    }

    pub(super) fn create(
        parent: &'a DirectoryHandle,
        target: &std::ffi::CStr,
    ) -> Result<Self, CopyError> {
        let namespace = Namespace::create(parent)?;
        fs::symlinkat(target, &namespace.directory.fd, "payload").map_err(super::io_error)?;
        let stat = fs::statat(
            &namespace.directory.fd,
            "payload",
            AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(super::io_error)?;
        Ok(Self {
            namespace,
            identity: identity(&stat),
        })
    }

    pub(super) fn publish(&self, name: &OsStr) -> Result<(), CopyError> {
        let current = fs::statat(
            &self.namespace.directory.fd,
            "payload",
            AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(super::io_error)?;
        if identity(&current) != self.identity
            || FileType::from_raw_mode(current.st_mode) != FileType::Symlink
        {
            return Err(CopyError::SourceChanged);
        }
        fs::renameat_with(
            &self.namespace.directory.fd,
            "payload",
            &self.namespace.parent.fd,
            name,
            RenameFlags::NOREPLACE,
        )
        .map_err(|error| {
            if error == Errno::EXIST {
                CopyError::DestinationExists
            } else {
                super::io_error(error)
            }
        })
    }
}

impl Drop for StagedLink<'_> {
    fn drop(&mut self) {
        if let Ok(current) = fs::statat(
            &self.namespace.directory.fd,
            "payload",
            AtFlags::SYMLINK_NOFOLLOW,
        ) && identity(&current) == self.identity
        {
            let _ = fs::unlinkat(&self.namespace.directory.fd, "payload", AtFlags::empty());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::{
        io::Write,
        os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    };

    #[test]
    #[ignore = "requires a disposable mounted non-O_TMPFILE filesystem"]
    fn portable_volume_copies_files_and_folders_without_overwrite() {
        use crate::{
            Cancellation, CopyDestination, CopySource, DurableCopyEvidence, StagedRegularFile,
            copy_tree_no_replace, plan_tree_copy,
        };
        let root = std::env::var_os("JWM_FILE_PORTABLE_DESTINATION")
            .map(std::path::PathBuf::from)
            .expect("disposable destination mount required");
        let destination = DirectoryHandle::open_without_symlinks(&root).unwrap();
        assert!(matches!(
            fs::openat(
                &destination.fd,
                ".",
                OFlags::TMPFILE | OFlags::WRONLY,
                Mode::RUSR | Mode::WUSR
            ),
            Err(Errno::OPNOTSUPP | Errno::ISDIR | Errno::INVAL)
        ));
        let source_path = std::env::temp_dir().join(temporary_name());
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&source_path)
            .unwrap();
        let source = DirectoryHandle::open_without_symlinks(&source_path).unwrap();
        let name = OsStr::new("report space 中文.txt");
        std::fs::write(source_path.join(name), b"portable contents").unwrap();
        let meta = fs::statat(&source.fd, name, AtFlags::SYMLINK_NOFOLLOW).unwrap();
        let input = || CopySource {
            parent: &source,
            displayed_parent: &source_path,
            name,
            expected_file: identity(&meta),
        };
        let output = || CopyDestination {
            displayed_parent: &root,
            name,
        };
        let receipt = destination
            .copy_regular_no_replace(input(), output(), &Cancellation::default())
            .unwrap();
        assert_eq!(receipt.bytes, 17);
        assert_eq!(
            std::fs::read(root.join(name)).unwrap(),
            b"portable contents"
        );
        assert!(matches!(
            destination.copy_regular_no_replace(input(), output(), &Cancellation::default()),
            Err(CopyError::DestinationExists)
        ));
        let stream_name = OsStr::new("streamed 资料.bin");
        let streamed = CopyDestination {
            displayed_parent: &root,
            name: stream_name,
        };
        let (stage, mut writer) = StagedRegularFile::create(streamed).unwrap();
        writer.write_all(b"streamed\0bytes").unwrap();
        let staged_identity = identity(&fs::fstat(&writer).unwrap());
        let receipt = stage.publish(&writer, &Cancellation::default()).unwrap();
        assert!(
            matches!(receipt.evidence, DurableCopyEvidence::Synced(observation) if observation.file == staged_identity)
        );
        drop(writer);
        assert_eq!(
            std::fs::read(root.join(stream_name)).unwrap(),
            b"streamed\0bytes"
        );
        assert!(matches!(
            StagedRegularFile::create(streamed),
            Err(CopyError::DestinationExists)
        ));
        let folder = source_path.join("folder");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("leaf"), b"nested bytes").unwrap();
        let source_folder = DirectoryHandle::open_without_symlinks(&folder).unwrap();
        let plan =
            plan_tree_copy(&folder, source_folder.identity(), &Cancellation::default()).unwrap();
        copy_tree_no_replace(
            &plan,
            &destination,
            &root,
            OsStr::new("folder"),
            &Cancellation::default(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read(root.join("folder/leaf")).unwrap(),
            b"nested bytes"
        );
        for (leaf, directory) in [("move-file", false), ("move-folder", true)] {
            let path = source_path.join(leaf);
            if directory {
                std::fs::create_dir(&path).unwrap();
                std::fs::write(path.join("payload"), b"moved folder").unwrap();
            } else {
                std::fs::write(&path, b"moved file").unwrap();
            }
            let identity =
                identity(&fs::statat(&source.fd, leaf, AtFlags::SYMLINK_NOFOLLOW).unwrap());
            let outcome = if directory {
                crate::move_folder_across_mounts_no_replace(
                    crate::FolderMoveSource {
                        parent: &source,
                        displayed_parent: &source_path,
                        name: OsStr::new(leaf),
                        identity,
                    },
                    &destination,
                    &root,
                    &Cancellation::default(),
                )
            } else {
                crate::move_regular_across_mounts_no_replace(
                    crate::RegularMoveSource {
                        parent: &source,
                        displayed_parent: &source_path,
                        name: OsStr::new(leaf),
                        identity,
                    },
                    &destination,
                    &root,
                    &Cancellation::default(),
                )
            }
            .unwrap();
            assert!(
                matches!(outcome, crate::MoveAcrossOutcome::Moved),
                "{outcome:?}"
            );
            assert!(!path.exists());
        }
        assert_eq!(
            std::fs::read(root.join("move-file")).unwrap(),
            b"moved file"
        );
        assert_eq!(
            std::fs::read(root.join("move-folder/payload")).unwrap(),
            b"moved folder"
        );
        std::os::unix::fs::symlink("missing", source_path.join("move-link")).unwrap();
        let link_meta = fs::statat(&source.fd, "move-link", AtFlags::SYMLINK_NOFOLLOW).unwrap();
        assert!(
            crate::move_symlink_across_mounts_no_replace(
                crate::RegularMoveSource {
                    parent: &source,
                    displayed_parent: &source_path,
                    name: OsStr::new("move-link"),
                    identity: identity(&link_meta),
                },
                &destination,
                &root,
                &Cancellation::default()
            )
            .is_err()
        );
        assert_eq!(
            std::fs::read_link(source_path.join("move-link")).unwrap(),
            Path::new("missing")
        );
        assert_eq!(
            std::fs::read_dir(&root)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name() != OsStr::new("lost+found"))
                .count(),
            5
        );
        std::fs::remove_dir_all(&source_path).unwrap();
        println!(
            "Portable filesystem: files streamed, copied and moved with verified bytes; conflicts and unsupported symlinks preserve source; temporary names cleaned"
        );
    }

    #[test]
    fn named_staging_keeps_conflicts_publishes_mode_and_cleans_cancelled_bytes() {
        let path = std::env::temp_dir().join(temporary_name());
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        let parent = DirectoryHandle::open_without_symlinks(&path).unwrap();
        let source = path.join("source");
        std::fs::write(&source, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o751)).unwrap();
        let source_meta = fs::statat(&parent.fd, "source", AtFlags::SYMLINK_NOFOLLOW).unwrap();
        std::fs::write(path.join("occupied"), b"keep").unwrap();
        {
            let mut stage = Staging::create_named(&parent).unwrap();
            stage.file.write_all(b"#!/bin/sh\n").unwrap();
            preserve_metadata(&stage.file, &source_meta).unwrap();
            stage.file.sync_all().unwrap();
            assert_eq!(stage.publish(OsStr::new("occupied")), Err(Errno::EXIST));
            assert_eq!(std::fs::read(path.join("occupied")).unwrap(), b"keep");
            stage.publish(OsStr::new("copy")).unwrap();
        }
        assert_eq!(
            std::fs::metadata(path.join("copy")).unwrap().mode() & 0o777,
            0o751
        );
        assert_eq!(
            std::fs::metadata(path.join("copy")).unwrap().mtime_nsec(),
            source_meta.st_mtime_nsec as i64
        );
        {
            let mut cancelled = Staging::create_named(&parent).unwrap();
            cancelled.file.write_all(b"partial").unwrap();
        }
        assert_eq!(std::fs::read_dir(&path).unwrap().count(), 3);
        std::fs::remove_dir_all(&path).unwrap();
    }
}
