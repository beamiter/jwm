//! Publish one streamed regular file from private staging on its destination.

use super::{
    CopyDestination, CopyError, DurableCopyEvidence, DurableCopyReceipt, check,
    confirm_publication, io_error, portable::FileStaging, same_content_observation,
    sync_destination_directory, verify_parent, verify_source,
};
use crate::{Cancellation, DirectoryHandle, FileIdentity};
use rustix::{
    fs::{self, AtFlags},
    io::Errno,
};
use std::{ffi::OsString, fs::File, path::PathBuf};

pub struct StagedRegularFile {
    staging: FileStaging<DirectoryHandle>,
    displayed_parent: PathBuf,
    name: OsString,
}

impl StagedRegularFile {
    /// Create a private writer on the target filesystem. The target name is
    /// checked here and protected again by the no-replace publication syscall.
    /// Dropping the stage discards bytes that were never published.
    pub fn create(destination: CopyDestination<'_>) -> Result<(Self, File), CopyError> {
        Self::prepare(destination, None, FileStaging::create)
    }

    /// Stage only in the previously observed destination directory. Compare
    /// the observation with the same descriptor used for staging and commit.
    pub fn create_observed(
        destination: CopyDestination<'_>,
        expected_parent: FileIdentity,
    ) -> Result<(Self, File), CopyError> {
        Self::prepare(destination, Some(expected_parent), FileStaging::create)
    }

    fn prepare(
        destination: CopyDestination<'_>,
        expected_parent: Option<FileIdentity>,
        create: impl FnOnce(DirectoryHandle) -> Result<FileStaging<DirectoryHandle>, CopyError>,
    ) -> Result<(Self, File), CopyError> {
        if !destination.displayed_parent.is_absolute()
            || !crate::mkdir::single_name(destination.name)
        {
            return Err(CopyError::InvalidName);
        }
        let parent = DirectoryHandle::open(destination.displayed_parent).map_err(CopyError::Io)?;
        if expected_parent.is_some_and(|expected| expected != parent.identity()) {
            return Err(CopyError::ParentChanged);
        }
        match fs::statat(&parent.fd, destination.name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => return Err(CopyError::DestinationExists),
            Err(Errno::NOENT) => (),
            Err(error) => return Err(io_error(error)),
        }
        let staging = create(parent)?;
        staging.verify_private()?;
        let writer = staging.file.try_clone().map_err(CopyError::Io)?;
        Ok((
            Self {
                staging,
                displayed_parent: destination.displayed_parent.to_owned(),
                name: destination.name.to_owned(),
            },
            writer,
        ))
    }

    /// Publish the specified writer's inode after the stream completes. Call
    /// on a worker, with writes finished. A successful syscall whose namespace
    /// sync or identity cannot be confirmed remains distinct from rejection.
    pub fn publish(
        self,
        writer: &File,
        cancel: &Cancellation,
    ) -> Result<DurableCopyReceipt, CopyError> {
        check(cancel)?;
        let output = &self.staging.file;
        let before = self.staging.verify_private()?;
        let identity = FileIdentity {
            device: before.st_dev,
            inode: before.st_ino,
        };
        verify_source(&fs::fstat(writer).map_err(io_error)?, identity)?;
        let bytes = u64::try_from(before.st_size).map_err(|_| CopyError::SourceChanged)?;
        output.sync_all().map_err(CopyError::Io)?;

        #[cfg(test)]
        super::publication_probe::emit(super::publication_probe::Point::Before, &self.name);
        let parent = self.staging.parent();
        verify_parent(parent, &self.displayed_parent)?;
        if !same_content_observation(&before, &self.staging.verify_private()?) {
            return Err(CopyError::SourceChanged);
        }
        check(cancel)?;

        let evidence = match self.staging.publish(&self.name) {
            Ok(()) => {
                #[cfg(test)]
                super::publication_probe::emit(super::publication_probe::Point::After, &self.name);
                confirm_publication(
                    parent,
                    &self.displayed_parent,
                    &self.name,
                    output,
                    sync_destination_directory,
                )
            }
            Err(Errno::EXIST) => return Err(CopyError::DestinationExists),
            Err(error) => DurableCopyEvidence::PublicationUnconfirmed(error.into()),
        };
        Ok(DurableCopyReceipt {
            bytes,
            identity,
            evidence,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::copy::{portable::temporary_name, publication_probe};
    use std::{
        ffi::OsStr,
        fs,
        io::Write,
        os::unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, PermissionsExt, symlink},
        },
        path::Path,
    };

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(temporary_name());
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn named_stage_path(&self) -> PathBuf {
            fs::read_dir(&self.0)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| {
                    path.file_name()
                        .unwrap()
                        .as_bytes()
                        .starts_with(b".jwm-files-part-")
                })
                .unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn target<'a>(parent: &'a Path, name: &'a OsStr) -> CopyDestination<'a> {
        CopyDestination {
            displayed_parent: parent,
            name,
        }
    }

    #[test]
    fn both_staging_modes_publish_the_exact_written_inode() {
        let name = OsStr::from_bytes(b"-native\xff\n");
        let bytes = b"contents\0\xff";
        let cancel = Cancellation::default();
        for create in [
            FileStaging::<DirectoryHandle>::create,
            FileStaging::create_named,
        ] {
            let fixture = Fixture::new();
            let (stage, mut writer) =
                StagedRegularFile::prepare(target(&fixture.0, name), None, create).unwrap();
            let path = fixture.0.join(name);
            let written_inode = writer.metadata().unwrap().ino();
            let target_device = fs::metadata(&fixture.0).unwrap().dev();
            assert_eq!(writer.metadata().unwrap().dev(), target_device);
            writer.write_all(bytes).unwrap();
            assert!(!path.exists());

            let receipt = stage.publish(&writer, &cancel).unwrap();
            let DurableCopyEvidence::Synced(observed) = receipt.evidence else {
                panic!("{receipt:?}");
            };
            assert_eq!(observed.file.inode, written_inode);
            assert_eq!(observed.file.device, target_device);
            assert_eq!(observed.size, bytes.len() as u64);
            assert_eq!(fs::metadata(&path).unwrap().ino(), written_inode);
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o077, 0);
            assert_eq!(fs::read(&path).unwrap(), bytes);
            assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 1);
        }
    }

    #[test]
    fn collisions_preserve_existing_entries_and_discard_the_losing_stage() {
        let fixture = Fixture::new();
        let destination = target(&fixture.0, OsStr::new("file"));
        let (stage, mut writer) =
            StagedRegularFile::prepare(destination, None, FileStaging::create_named).unwrap();
        writer.write_all(b"unpublished").unwrap();
        symlink("missing", fixture.0.join("file")).unwrap();

        assert!(matches!(
            stage.publish(&writer, &Cancellation::default()),
            Err(CopyError::DestinationExists)
        ));
        assert!(matches!(
            StagedRegularFile::create(destination),
            Err(CopyError::DestinationExists)
        ));
        assert_eq!(
            fs::read_link(fixture.0.join("file")).unwrap(),
            Path::new("missing")
        );
        assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 1);
    }

    #[test]
    fn cancellation_at_the_commit_boundary_cleans_a_named_stage() {
        let fixture = Fixture::new();
        let (stage, mut writer) = StagedRegularFile::prepare(
            target(&fixture.0, OsStr::new("file")),
            None,
            FileStaging::create_named,
        )
        .unwrap();
        writer.write_all(b"unpublished").unwrap();
        let cancel = Cancellation::default();
        let stop = cancel.clone();
        let result = publication_probe::with_probe(
            move |point, _| {
                if point == publication_probe::Point::Before {
                    stop.cancel();
                }
            },
            || stage.publish(&writer, &cancel),
        );
        assert!(matches!(result, Err(CopyError::Cancelled)));
        assert!(fs::read_dir(&fixture.0).unwrap().next().is_none());
    }

    #[test]
    fn changed_parent_and_wrong_writer_are_rejected_before_publication() {
        let fixture = Fixture::new();
        let selected = fixture.0.join("selected");
        let original = fixture.0.join("original");
        let replacement = fixture.0.join("replacement");
        fs::create_dir(&original).unwrap();
        fs::create_dir(&replacement).unwrap();
        symlink(&original, &selected).unwrap();
        let observed = DirectoryHandle::open(&selected).unwrap().identity();
        let destination = target(&selected, OsStr::new("file"));
        let (stage, mut writer) =
            StagedRegularFile::create_observed(destination, observed).unwrap();
        writer.write_all(b"unpublished").unwrap();
        let alias = fixture.0.join("alias");
        symlink(&replacement, &alias).unwrap();
        fs::rename(&alias, &selected).unwrap();
        assert!(matches!(
            StagedRegularFile::create_observed(destination, observed),
            Err(CopyError::ParentChanged)
        ));
        assert!(matches!(
            stage.publish(&writer, &Cancellation::default()),
            Err(CopyError::ParentChanged)
        ));
        assert!(fs::read_dir(&selected).unwrap().next().is_none());
        assert!(fs::read_dir(&original).unwrap().next().is_none());

        let (stage, _) = StagedRegularFile::create(target(&selected, OsStr::new("file"))).unwrap();
        let unrelated = File::create(fixture.0.join("unrelated")).unwrap();
        assert!(matches!(
            stage.publish(&unrelated, &Cancellation::default()),
            Err(CopyError::SourceChanged)
        ));
        assert!(fs::read_dir(&selected).unwrap().next().is_none());
    }

    #[test]
    fn named_namespace_changes_do_not_publish_or_remove_foreign_payloads() {
        let fixture = Fixture::new();
        let destination = target(&fixture.0, OsStr::new("file"));
        let (stage, mut writer) =
            StagedRegularFile::prepare(destination, None, FileStaging::create_named).unwrap();
        writer.write_all(b"private data").unwrap();
        let hidden = fixture.named_stage_path();
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            stage.publish(&writer, &Cancellation::default()),
            Err(CopyError::StagingUnavailable(_))
        ));
        assert!(fs::read_dir(&fixture.0).unwrap().next().is_none());

        let (stage, mut writer) =
            StagedRegularFile::prepare(destination, None, FileStaging::create_named).unwrap();
        writer.write_all(b"own staged data").unwrap();
        let hidden = fixture.named_stage_path();
        fs::rename(hidden.join("payload"), hidden.join("moved")).unwrap();
        fs::write(hidden.join("payload"), b"foreign data").unwrap();
        assert!(matches!(
            stage.publish(&writer, &Cancellation::default()),
            Err(CopyError::SourceChanged)
        ));
        assert!(!fixture.0.join("file").exists());
        assert_eq!(fs::read(hidden.join("payload")).unwrap(), b"foreign data");
    }

    #[test]
    fn replaced_publication_is_reported_as_unconfirmed() {
        let fixture = Fixture::new();
        let (stage, mut writer) =
            StagedRegularFile::create(target(&fixture.0, OsStr::new("file"))).unwrap();
        writer.write_all(b"staged data").unwrap();
        let parent = fixture.0.clone();
        let receipt = publication_probe::with_probe(
            move |point, name| {
                if point == publication_probe::Point::After {
                    fs::rename(parent.join(name), parent.join("published")).unwrap();
                    fs::write(parent.join(name), b"replacement").unwrap();
                }
            },
            || stage.publish(&writer, &Cancellation::default()),
        )
        .unwrap();
        assert!(matches!(
            receipt.evidence,
            DurableCopyEvidence::PublishedUnconfirmed(_)
        ));
        assert_eq!(fs::read(fixture.0.join("file")).unwrap(), b"replacement");
        assert_eq!(
            fs::read(fixture.0.join("published")).unwrap(),
            b"staged data"
        );
    }
}
