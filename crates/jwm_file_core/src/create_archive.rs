//! Create a sibling tar.gz from observed local files and directories.
use crate::{
    COPY_BATCH_LIMIT, Cancellation, DirectoryHandle, FileEntry, FileIdentity, FileKind,
    archive::archive_sibling_name,
    copy::{Staging, content_observation, fd_path},
};
use flate2::{Compression, write::GzEncoder};
use rustix::{
    fd::OwnedFd,
    fs::{self, Dir, Mode, OFlags, ResolveFlags},
    io::Errno,
};
use std::{
    collections::HashSet,
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Read},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
};

fn check(cancel: &Cancellation) -> io::Result<()> {
    cancel
        .check()
        .map_err(|_| io::Error::new(io::ErrorKind::Interrupted, "已取消压缩"))
}

struct CancellableFile<'a> {
    file: File,
    cancel: &'a Cancellation,
}

impl Read for CancellableFile<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        // io::copy retries Interrupted reads. Abort the stream here and report
        // the cancellation to the caller outside the copy loop.
        self.cancel.check().map_err(io::Error::other)?;
        self.file.read(buffer)
    }
}

struct ArchiveWriter<'a> {
    tar: tar::Builder<GzEncoder<&'a File>>,
    cancel: &'a Cancellation,
    members: usize,
    bytes: u64,
}

impl ArchiveWriter<'_> {
    fn append(&mut self, pin: OwnedFd, path: &Path, depth: usize) -> io::Result<()> {
        check(self.cancel)?;
        self.members += 1;
        if self.members > 100_000 || depth > 128 {
            return Err(io::Error::other("归档超过条目数量或目录深度限制"));
        }
        if path.as_os_str().len() > 4095 {
            return Err(io::Error::other("归档中的路径过长"));
        }
        let pin = File::from(pin);
        let before = fs::fstat(&pin)?;
        let meta = pin.metadata()?;
        let mut header = tar::Header::new_gnu();
        header.set_metadata(&meta);
        header.set_mode(meta.mode() & 0o777);
        if meta.is_file() {
            self.bytes = self.bytes.saturating_add(meta.len());
            if self.bytes > 64 << 30 {
                return Err(io::Error::other("归档内容超过 64 GiB"));
            }
            let mut source = CancellableFile {
                file: File::open(fd_path(&pin))?,
                cancel: self.cancel,
            }
            .take(meta.len());
            let result = self.tar.append_data(&mut header, path, &mut source);
            check(self.cancel)?;
            result?;
            if source.limit() != 0 || source.get_mut().file.read(&mut [0])? != 0 {
                return Err(io::Error::other("压缩期间源文件长度发生变化"));
            }
        } else if meta.is_dir() {
            self.tar.append_data(&mut header, path, io::empty())?;
            let dir = File::open(fd_path(&pin))?;
            for entry in Dir::read_from(&dir)? {
                let entry = entry?;
                let name = entry.file_name();
                if matches!(name.to_bytes(), b"." | b"..") {
                    continue;
                }
                let child = fs::openat2(
                    &dir,
                    name,
                    OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                    ResolveFlags::BENEATH | ResolveFlags::NO_XDEV,
                )?;
                self.append(
                    child,
                    &path.join(OsStr::from_bytes(name.to_bytes())),
                    depth + 1,
                )?;
            }
        } else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "归档仅支持普通文件和文件夹：{}",
                    crate::display_native_name(path.as_os_str())
                ),
            ));
        }
        if content_observation(&before) != content_observation(&fs::fstat(&pin)?) {
            return Err(io::Error::other("压缩期间源文件或文件夹发生变化"));
        }
        Ok(())
    }
}

fn observed(entry: &FileEntry) -> io::Result<FileIdentity> {
    entry
        .identity
        .ok_or_else(|| io::Error::other("无法确认选中项的身份"))
}

/// Compress a committed selection in its held parent. Publication is atomic and
/// never replaces a sibling. Call on a worker thread.
pub fn create_tar_gz(
    parent: &DirectoryHandle,
    displayed_parent: &Path,
    entries: &[FileEntry],
    cancel: &Cancellation,
) -> io::Result<OsString> {
    check(cancel)?;
    if entries.is_empty() || entries.len() > COPY_BATCH_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "请选择 1 至 128 项",
        ));
    }
    let mut names = HashSet::with_capacity(entries.len());
    for entry in entries {
        if !matches!(entry.kind, FileKind::Regular | FileKind::Directory)
            || !crate::mkdir::single_name(&entry.name)
            || !names.insert(&entry.name)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "无效的归档选中项",
            ));
        }
    }
    let stage = Staging::create(parent).map_err(io::Error::other)?;
    let mut writer = ArchiveWriter {
        tar: tar::Builder::new(GzEncoder::new(&stage.file, Compression::fast())),
        cancel,
        members: 0,
        bytes: 0,
    };
    for entry in entries {
        let pin =
            parent.pin_listed_item(displayed_parent, &entry.name, observed(entry)?, entry.kind)?;
        writer.append(pin, Path::new(&entry.name), 1)?;
    }
    writer.tar.into_inner()?.finish()?;
    stage.file.sync_all()?;
    for entry in entries {
        parent.pin_listed_item(displayed_parent, &entry.name, observed(entry)?, entry.kind)?;
    }
    let stem = if entries.len() == 1 {
        &entries[0].name
    } else {
        OsStr::new("归档")
    };
    for attempt in 1..=u16::MAX {
        check(cancel)?;
        let name = archive_sibling_name(stem, ".tar.gz", attempt);
        match stage.publish(&name) {
            Ok(()) => return Ok(name),
            Err(Errno::EXIST) => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "无法分配新的压缩包名称",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FileProvider, ListOptions, LocalProvider, Location};
    use std::{
        collections::BTreeMap,
        fs,
        os::unix::fs::{DirBuilderExt, symlink},
        path::PathBuf,
    };

    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Self {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir()
                .join(format!("jwm-create-archive-{}-{stamp}", std::process::id()));
            fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
            Self(root)
        }

        fn list(&self) -> Vec<FileEntry> {
            LocalProvider
                .list(
                    &Location::Local(self.0.clone()),
                    ListOptions::default(),
                    &Cancellation::default(),
                )
                .unwrap()
                .entries
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn compress_multiple_sources_preserves_empty_folders_native_names_and_conflicts() {
        let folder = Folder::new();
        let held = DirectoryHandle::open(&folder.0).unwrap();
        let dir = folder.0.join("资料");
        let raw = OsStr::from_bytes(b".native-\xff");
        fs::create_dir_all(dir.join("empty")).unwrap();
        fs::write(dir.join(raw), [0, 1, 255]).unwrap();
        fs::write(folder.0.join("notes"), b"note").unwrap();
        let selected = folder.list();
        fs::write(folder.0.join("归档.tar.gz"), b"existing").unwrap();
        let name = create_tar_gz(&held, &folder.0, &selected, &Cancellation::default()).unwrap();
        assert_eq!(name, OsStr::new("归档 (2).tar.gz"));
        let input = File::open(folder.0.join(name)).unwrap();
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(input));
        let mut files = BTreeMap::new();
        for member in tar.entries().unwrap() {
            let mut member = member.unwrap();
            let path = member.path().unwrap().into_owned();
            let kind = member.header().entry_type();
            let mut data = Vec::new();
            member.read_to_end(&mut data).unwrap();
            files.insert(path, (kind, data));
        }
        assert_eq!(files.len(), 4);
        assert!(files[Path::new("资料/empty")].0.is_dir());
        assert_eq!(files[&Path::new("资料").join(raw)].1, [0, 1, 255]);
        assert_eq!(files[Path::new("notes")].1, b"note");
        assert_eq!(fs::read(folder.0.join("归档.tar.gz")).unwrap(), b"existing");
    }

    #[test]
    fn unsupported_descendant_stale_selection_and_cancellation_leave_no_archive() {
        let folder = Folder::new();
        let held = DirectoryHandle::open(&folder.0).unwrap();
        let child = folder.0.join("tree");
        fs::create_dir(&child).unwrap();
        symlink(&folder.0, child.join("link")).unwrap();
        let selection = folder.list();
        let cancel = Cancellation::default();
        assert_eq!(
            create_tar_gz(&held, &folder.0, &selection, &cancel)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
        fs::rename(&child, folder.0.join("previous")).unwrap();
        fs::create_dir(child).unwrap();
        assert!(create_tar_gz(&held, &folder.0, &selection, &cancel).is_err());
        cancel.cancel();
        assert_eq!(
            create_tar_gz(&held, &folder.0, &folder.list(), &cancel)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(fs::read_dir(&folder.0).unwrap().count(), 2);
    }
}
