//! Extract a listed archive into a new sibling folder on a worker thread.
use crate::{
    Cancellation, DirectoryHandle, FileIdentity, FileKind,
    copy::{Namespace, PublicationCheckpoint, content_observation, fd_path},
    copy_names::prefix_within,
    mkdir::single_name,
};
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, ResolveFlags};
use std::{
    ffi::{OsStr, OsString},
    fs::{File, remove_dir_all},
    io,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        process::ExitStatusExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

const FORMATS: &[(&[u8], &str)] = &[
    (b".tar.gz", "gz"),
    (b".tgz", "gz"),
    (b".tar.bz2", "bz2"),
    (b".tbz2", "bz2"),
    (b".tbz", "bz2"),
    (b".tar.xz", "xz"),
    (b".txz", "xz"),
    (b".tar", "tar"),
    (b".zip", "zip"),
];

fn format_and_stem(name: &OsStr) -> Option<(&'static str, &OsStr)> {
    if !single_name(name) {
        return None;
    }
    let bytes = name.as_bytes();
    FORMATS.iter().find_map(|(ending, format)| {
        let (stem, suffix) = bytes.split_at(bytes.len().checked_sub(ending.len())?);
        let stem = OsStr::from_bytes(stem);
        suffix.eq_ignore_ascii_case(ending).then(|| {
            (
                *format,
                if single_name(stem) {
                    stem
                } else {
                    OsStr::new("Extracted")
                },
            )
        })
    })
}

/// Publication evidence for a newly chosen archive output name.
#[derive(Debug)]
pub enum ArchivePublicationEvidence {
    Synced,
    PublishedUnconfirmed(io::Error),
    PublicationUnconfirmed(io::Error),
}

#[derive(Debug)]
pub struct ArchiveOutputReceipt {
    pub name: OsString,
    /// Held staged identity, including when publication remains uncertain.
    pub identity: FileIdentity,
    pub evidence: ArchivePublicationEvidence,
    /// A historical private namespace hint, with no cleanup authority.
    pub staging_remains: Option<PathBuf>,
}

pub(crate) struct ArchivePublication<'a> {
    pub(crate) durable: bool,
    pub(crate) checkpoint: Option<PublicationCheckpoint<'a>>,
}

pub(crate) fn confirm_archive_output(
    parent: &DirectoryHandle,
    displayed_parent: &Path,
    name: &OsStr,
    identity: FileIdentity,
    kind: FileKind,
) -> io::Result<()> {
    let pin = parent.pin_listed_item(displayed_parent, name, identity, kind)?;
    let before = content_observation(&fs::fstat(&pin)?);
    sync_archive_directory(parent)?;
    parent.pin_listed_item(displayed_parent, name, identity, kind)?;
    if content_observation(&fs::fstat(&pin)?) != before {
        return Err(io::Error::other("归档输出在目录同步期间发生变化"));
    }
    Ok(())
}

fn sync_archive_directory(parent: &DirectoryHandle) -> io::Result<()> {
    #[cfg(test)]
    archive_sync_probe::check()?;
    crate::copy::sync_destination_directory(parent)
}

#[cfg(test)]
pub(crate) mod archive_sync_probe {
    use std::{cell::Cell, io};
    thread_local! { static FAIL: Cell<bool> = const { Cell::new(false) }; }
    pub(super) fn check() -> io::Result<()> {
        if FAIL.with(|flag| flag.replace(false)) {
            return Err(io::Error::other("injected archive namespace sync failure"));
        }
        Ok(())
    }
    pub(crate) fn with_failure<T>(run: impl FnOnce() -> T) -> T {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                FAIL.with(|flag| flag.set(false));
            }
        }
        FAIL.with(|flag| flag.set(true));
        let _reset = Reset;
        run()
    }
}

pub const ARCHIVE_PREVIEW_LIMIT: usize = 500;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArchiveEntryKind {
    Directory,
    Regular,
    Symlink,
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArchivePreviewEntry {
    pub name: String,
    pub kind: ArchiveEntryKind,
    pub bytes: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArchivePreview {
    pub format: &'static str,
    pub entries: Vec<ArchivePreviewEntry>,
    pub total_entries: usize,
    pub total_bytes: u64,
    pub truncated: bool,
    pub encrypted: bool,
}

fn format_label(format: &str) -> &'static str {
    match format {
        "zip" => "ZIP",
        "tar" => "TAR",
        "gz" => "TAR.GZ",
        "bz2" => "TAR.BZ2",
        "xz" => "TAR.XZ",
        _ => "ARCHIVE",
    }
}

/// Inspect a supported archive read-only on a worker thread without writing to disk.
pub fn read_archive_preview(
    parent: &DirectoryHandle,
    displayed_parent: &Path,
    name: &OsStr,
    expected: FileIdentity,
    cancel: &Cancellation,
) -> io::Result<ArchivePreview> {
    check_cancel(cancel)?;
    let (format, _) = format_and_stem(name)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "不支持此归档后缀"))?;
    let pin = parent.pin_listed_item(displayed_parent, name, expected, FileKind::Regular)?;
    let before = content_observation(&fs::fstat(&pin)?);
    let input = File::open(fd_path(&pin))?;
    let mut child = Command::new("python3")
        .args(["-I", "-S", "-c", include_str!("archive/list.py"), format])
        .stdin(Stdio::from(input))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("无法启动归档预览所需的 Python 3：{error}"),
            )
        })?;
    let mut stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("归档预览输出管道不可用"))?;
    let mut stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("归档预览错误管道不可用"))?;
    let stdout_reader = std::thread::Builder::new()
        .name("jwm-archive-preview-out".into())
        .spawn(move || {
            use std::io::Read;
            let mut buf = Vec::new();
            let _ = (&mut stdout_pipe)
                .take(2 * 1024 * 1024)
                .read_to_end(&mut buf);
            buf
        })?;
    let stderr_reader = std::thread::Builder::new()
        .name("jwm-archive-preview-err".into())
        .spawn(move || {
            use std::io::Read;
            let mut buf = Vec::new();
            let _ = (&mut stderr_pipe).take(64 * 1024).read_to_end(&mut buf);
            buf
        })?;

    let status = loop {
        match check_cancel(cancel).and_then(|_| child.try_wait()) {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(error);
            }
        }
    };
    let stdout = stdout_reader
        .join()
        .map_err(|_| io::Error::other("归档预览输出读取失败"))?;
    let stderr = stderr_reader
        .join()
        .map_err(|_| io::Error::other("归档预览错误读取失败"))?;
    if !status.success() {
        if status.signal() == Some(rustix::process::Signal::ALARM.as_raw()) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "归档预览超时"));
        }
        let message = String::from_utf8_lossy(&stderr);
        let trimmed = message.trim();
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            if trimmed.is_empty() {
                format!("无法读取归档内容（{status}）")
            } else {
                trimmed.to_owned()
            },
        ));
    }
    if content_observation(&fs::fstat(&pin)?) != before {
        return Err(io::Error::other("预览期间归档发生变化"));
    }
    parse_archive_preview(format_label(format), &String::from_utf8_lossy(&stdout))
}

fn parse_archive_preview(format: &'static str, text: &str) -> io::Result<ArchivePreview> {
    let mut lines = text.lines();
    let header = lines
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "归档预览输出为空"))?;
    let mut parts = header.split('\t');
    let total_entries = parts
        .next()
        .and_then(|value| value.parse::<usize>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "无效的归档条目数量"))?;
    let total_bytes = parts
        .next()
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "无效的归档字节数"))?;
    let truncated = parts.next() == Some("1");
    let encrypted = parts.next() == Some("1");
    let mut entries = Vec::new();
    for line in lines.take(ARCHIVE_PREVIEW_LIMIT) {
        let mut fields = line.splitn(3, '\t');
        let kind = match fields.next() {
            Some("d") => ArchiveEntryKind::Directory,
            Some("f") => ArchiveEntryKind::Regular,
            Some("l") => ArchiveEntryKind::Symlink,
            _ => ArchiveEntryKind::Other,
        };
        let bytes = fields
            .next()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);
        let Some(name) = fields.next() else {
            continue;
        };
        entries.push(ArchivePreviewEntry {
            name: name.to_owned(),
            kind,
            bytes,
        });
    }
    Ok(ArchivePreview {
        format,
        entries,
        total_entries,
        total_bytes,
        truncated,
        encrypted,
    })
}

/// Proposed folder name for a supported archive suffix, without filesystem I/O.
pub fn archive_output_name(name: &OsStr) -> Option<OsString> {
    format_and_stem(name).map(|(_, stem)| stem.to_owned())
}

pub(crate) fn archive_sibling_name(stem: &OsStr, suffix: &str, attempt: u16) -> OsString {
    let numbering = if attempt == 1 {
        String::new()
    } else {
        format!(" ({attempt})")
    };
    let bytes = prefix_within(stem.as_bytes(), 255 - numbering.len() - suffix.len());
    let mut name = OsString::from_vec(bytes.to_vec());
    name.push(numbering);
    name.push(suffix);
    name
}

fn check_cancel(cancel: &Cancellation) -> io::Result<()> {
    cancel
        .check()
        .map_err(|_| io::Error::new(io::ErrorKind::Interrupted, "已取消解压"))
}

fn decode(file: File, stage: &Path, format: &str, cancel: &Cancellation) -> io::Result<()> {
    // Isolate parser allocations and codec failures from the graphical process.
    // Pass the source as stdin and the private output tree as the working directory.
    let mut child = Command::new("python3")
        .args(["-I", "-S", "-c", include_str!("archive/extract.py"), format])
        .current_dir(stage)
        .stdin(Stdio::from(file))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("无法启动解压所需的 Python 3：{error}"),
            )
        })?;

    loop {
        match check_cancel(cancel).and_then(|_| child.try_wait()) {
            Ok(Some(_)) => break,
            Ok(None) => std::thread::sleep(Duration::from_millis(40)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        }
    }
    let output = child.wait_with_output()?;
    if output.status.success() {
        return Ok(());
    }
    if output.status.signal() == Some(rustix::process::Signal::ALARM.as_raw()) {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "解压进程已 15 分钟无进展",
        ));
    }
    let message = String::from_utf8_lossy(&output.stderr);
    if message.trim().is_empty() {
        return Err(io::Error::other(format!(
            "解压进程已退出（{}）",
            output.status
        )));
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        message.trim().to_owned(),
    ))
}

/// Decode and publish the complete tree with no replacement. Paths and source
/// identity come from the same directory listing. Returns the actual basename.
pub fn extract_archive(
    parent: &DirectoryHandle,
    displayed_parent: &Path,
    name: &OsStr,
    expected: FileIdentity,
    cancel: &Cancellation,
) -> io::Result<OsString> {
    extract_archive_using(
        parent,
        displayed_parent,
        name,
        expected,
        cancel,
        ArchivePublication {
            durable: false,
            checkpoint: None,
        },
    )
    .map(|receipt| receipt.name)
}

/// Sync decoded payloads and their directories before no-replace publication.
/// Publication uncertainty retains the chosen raw name and staged identity.
pub fn extract_archive_durable(
    parent: &DirectoryHandle,
    displayed_parent: &Path,
    name: &OsStr,
    expected: FileIdentity,
    cancel: &Cancellation,
) -> io::Result<ArchiveOutputReceipt> {
    extract_archive_using(
        parent,
        displayed_parent,
        name,
        expected,
        cancel,
        ArchivePublication {
            durable: true,
            checkpoint: None,
        },
    )
}

/// Persist each exact candidate after staging has synced and before its
/// no-replace rename. A refused checkpoint prevents publication and uses the
/// normal identity-guarded cleanup of the private staging directory.
pub fn extract_archive_checkpointed(
    parent: &DirectoryHandle,
    displayed_parent: &Path,
    name: &OsStr,
    expected: FileIdentity,
    cancel: &Cancellation,
    checkpoint: &dyn Fn(&OsStr, FileIdentity) -> io::Result<()>,
) -> io::Result<ArchiveOutputReceipt> {
    extract_archive_using(
        parent,
        displayed_parent,
        name,
        expected,
        cancel,
        ArchivePublication {
            durable: true,
            checkpoint: Some(checkpoint),
        },
    )
}

fn extract_archive_using(
    parent: &DirectoryHandle,
    displayed_parent: &Path,
    name: &OsStr,
    expected: FileIdentity,
    cancel: &Cancellation,
    publication: ArchivePublication<'_>,
) -> io::Result<ArchiveOutputReceipt> {
    check_cancel(cancel)?;
    let (format, stem) = format_and_stem(name)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "不支持此归档后缀"))?;
    let pin = parent.pin_listed_item(displayed_parent, name, expected, FileKind::Regular)?;
    let before = content_observation(&fs::fstat(&pin)?);
    let input = File::open(fd_path(&pin))?;
    let namespace = Namespace::create(parent).map_err(io::Error::other)?;
    let stage = PathBuf::from(fd_path(&namespace.directory.fd)).join("tree");
    fs::mkdirat(&namespace.directory.fd, "tree", Mode::RWXU)?;
    let tree = DirectoryHandle::open_tree_node(&stage)?;
    let verify_tree = || {
        if DirectoryHandle::open_tree_node(&stage)?.identity() == tree.identity() {
            Ok(())
        } else {
            Err(io::Error::other("解压临时目录发生变化"))
        }
    };
    let verify_input = || -> io::Result<()> {
        parent.pin_listed_item(displayed_parent, name, expected, FileKind::Regular)?;
        if content_observation(&fs::fstat(&pin)?) != before {
            return Err(io::Error::other("解压期间归档发生变化"));
        }
        Ok(())
    };
    let result = (|| {
        decode(input, Path::new(&fd_path(&tree.fd)), format, cancel)?;
        verify_input()?;
        if publication.durable {
            sync_extracted_tree(&tree, cancel, 0, &mut 0)?;
        }
        for attempt in 1..=u16::MAX {
            check_cancel(cancel)?;
            verify_tree()?;
            verify_input()?;
            let folder = archive_sibling_name(stem, "", attempt);
            if let Some(checkpoint) = publication.checkpoint {
                checkpoint(&folder, tree.identity())?;
                check_cancel(cancel)?;
                verify_tree()?;
                verify_input()?;
            }
            match fs::renameat_with(
                &namespace.directory.fd,
                "tree",
                &parent.fd,
                &folder,
                RenameFlags::NOREPLACE,
            ) {
                Ok(()) => {
                    let evidence = if publication.durable {
                        match confirm_archive_output(
                            parent,
                            displayed_parent,
                            &folder,
                            tree.identity(),
                            FileKind::Directory,
                        ) {
                            Ok(()) => ArchivePublicationEvidence::Synced,
                            Err(error) => ArchivePublicationEvidence::PublishedUnconfirmed(error),
                        }
                    } else {
                        ArchivePublicationEvidence::PublishedUnconfirmed(io::Error::other(
                            "legacy extraction has no namespace-sync receipt",
                        ))
                    };
                    return Ok(ArchiveOutputReceipt {
                        name: folder,
                        identity: tree.identity(),
                        evidence,
                        staging_remains: None,
                    });
                }
                Err(rustix::io::Errno::EXIST) => continue,
                Err(error) if publication.durable => {
                    let staging_remains = std::fs::read_link(fd_path(&namespace.directory.fd)).ok();
                    return Ok(ArchiveOutputReceipt {
                        name: folder,
                        identity: tree.identity(),
                        evidence: ArchivePublicationEvidence::PublicationUnconfirmed(error.into()),
                        staging_remains,
                    });
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "没有可用的解压目录名称",
        ))
    })();
    if let Err(original) = &result
        && let Err(cleanup) = verify_tree().and_then(|_| remove_dir_all(&stage))
    {
        return Err(io::Error::other(format!(
            "{original}，无法清理解压临时目录：{cleanup}"
        )));
    }
    result
}

fn sync_extracted_tree(
    root: &DirectoryHandle,
    cancel: &Cancellation,
    depth: usize,
    nodes: &mut usize,
) -> io::Result<()> {
    if depth > 128 {
        return Err(io::Error::other("解压目录超过 128 层"));
    }
    check_cancel(cancel)?;
    let directory = fs::openat(
        &root.fd,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let before = content_observation(&fs::fstat(&directory)?);
    for entry in Dir::read_from(&directory)? {
        check_cancel(cancel)?;
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        *nodes += 1;
        if *nodes > 100_000 {
            return Err(io::Error::other("解压目录超过 100,000 个条目"));
        }
        let child = fs::openat2(
            &directory,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )?;
        let observed = fs::fstat(&child)?;
        match FileType::from_raw_mode(observed.st_mode) {
            FileType::RegularFile => fs::fsync(&child)?,
            FileType::Directory => {
                let child = DirectoryHandle::from_directory_fd(child)?;
                sync_extracted_tree(&child, cancel, depth + 1, nodes)?;
            }
            _ => return Err(io::Error::other("解压目录包含链接或特殊文件")),
        }
        let current = fs::statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if current.st_dev != observed.st_dev
            || current.st_ino != observed.st_ino
            || content_observation(&current) != content_observation(&observed)
        {
            return Err(io::Error::other("解压内容在同步期间发生变化"));
        }
    }
    fs::fsync(&directory)?;
    if content_observation(&fs::fstat(&directory)?) != before {
        return Err(io::Error::other("解压目录在同步期间发生变化"));
    }
    Ok(())
}
