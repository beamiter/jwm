//! Create a sibling tar.gz from observed local files and directories.
use crate::{
    COPY_BATCH_LIMIT, Cancellation, DirectoryHandle, FileEntry, FileIdentity, FileKind,
    archive::{
        ArchiveOutputReceipt, ArchivePublication, ArchivePublicationEvidence, archive_sibling_name,
        confirm_archive_output,
    },
    copy::{Staging, content_observation, fd_path},
};
use flate2::{
    Compression,
    write::{DeflateEncoder, GzEncoder},
};
use rustix::{
    fd::OwnedFd,
    fs::{self, Dir, Mode, OFlags, ResolveFlags},
    io::Errno,
};
use std::{
    collections::HashSet,
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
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

fn validate_selection(entries: &[FileEntry]) -> io::Result<()> {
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
    Ok(())
}

fn publish_archive(
    stage: Staging,
    entries: &[FileEntry],
    suffix: &str,
    cancel: &Cancellation,
    parent: &DirectoryHandle,
    displayed_parent: &Path,
    publication: ArchivePublication<'_>,
) -> io::Result<ArchiveOutputReceipt> {
    let output = fs::fstat(&stage.file)?;
    let identity = FileIdentity {
        device: output.st_dev,
        inode: output.st_ino,
    };
    let stem = if entries.len() == 1 {
        &entries[0].name
    } else {
        OsStr::new("归档")
    };
    for attempt in 1..=u16::MAX {
        check(cancel)?;
        let name = archive_sibling_name(stem, suffix, attempt);
        if DirectoryHandle::open(displayed_parent)?.identity() != parent.identity() {
            return Err(io::Error::other("归档目标目录发生变化"));
        }
        if let Some(checkpoint) = publication.checkpoint {
            checkpoint(&name, identity)?;
            check(cancel)?;
            if DirectoryHandle::open(displayed_parent)?.identity() != parent.identity() {
                return Err(io::Error::other("归档目标目录发生变化"));
            }
            for entry in entries {
                parent.pin_listed_item(
                    displayed_parent,
                    &entry.name,
                    observed(entry)?,
                    entry.kind,
                )?;
            }
        }
        match stage.publish(&name) {
            Ok(()) => {
                let evidence = if publication.durable {
                    match confirm_archive_output(
                        parent,
                        displayed_parent,
                        &name,
                        identity,
                        FileKind::Regular,
                    ) {
                        Ok(()) => ArchivePublicationEvidence::Synced,
                        Err(error) => ArchivePublicationEvidence::PublishedUnconfirmed(error),
                    }
                } else {
                    ArchivePublicationEvidence::PublishedUnconfirmed(io::Error::other(
                        "legacy compression has no namespace-sync receipt",
                    ))
                };
                return Ok(ArchiveOutputReceipt {
                    name,
                    identity,
                    evidence,
                    staging_remains: None,
                });
            }
            Err(Errno::EXIST) => continue,
            Err(error) if publication.durable => {
                let staging_remains = std::fs::read_link(fd_path(&stage.file))
                    .ok()
                    .filter(|path| path.file_name() == Some(OsStr::new("payload")))
                    .and_then(|path| path.parent().map(Path::to_owned));
                return Ok(ArchiveOutputReceipt {
                    name,
                    identity,
                    evidence: ArchivePublicationEvidence::PublicationUnconfirmed(error.into()),
                    staging_remains,
                });
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "无法分配新的压缩包名称",
    ))
}

/// Compress a committed selection in its held parent. Publication is atomic and
/// never replaces a sibling. Call on a worker thread.
pub fn create_tar_gz(
    parent: &DirectoryHandle,
    displayed_parent: &Path,
    entries: &[FileEntry],
    cancel: &Cancellation,
) -> io::Result<OsString> {
    create_tar_gz_using(
        parent,
        displayed_parent,
        entries,
        cancel,
        ArchivePublication {
            durable: false,
            checkpoint: None,
        },
    )
    .map(|receipt| receipt.name)
}

/// Return exact publication and namespace-sync evidence for a new archive.
pub fn create_tar_gz_durable(
    parent: &DirectoryHandle,
    displayed_parent: &Path,
    entries: &[FileEntry],
    cancel: &Cancellation,
) -> io::Result<ArchiveOutputReceipt> {
    create_tar_gz_using(
        parent,
        displayed_parent,
        entries,
        cancel,
        ArchivePublication {
            durable: true,
            checkpoint: None,
        },
    )
}

/// Persist each exact candidate after archive data sync and before publication.
/// Checkpoint errors prevent publication and safely clean private staging.
pub fn create_tar_gz_checkpointed(
    parent: &DirectoryHandle,
    displayed_parent: &Path,
    entries: &[FileEntry],
    cancel: &Cancellation,
    checkpoint: &dyn Fn(&OsStr, FileIdentity) -> io::Result<()>,
) -> io::Result<ArchiveOutputReceipt> {
    create_tar_gz_using(
        parent,
        displayed_parent,
        entries,
        cancel,
        ArchivePublication {
            durable: true,
            checkpoint: Some(checkpoint),
        },
    )
}

fn create_tar_gz_using(
    parent: &DirectoryHandle,
    displayed_parent: &Path,
    entries: &[FileEntry],
    cancel: &Cancellation,
    publication: ArchivePublication<'_>,
) -> io::Result<ArchiveOutputReceipt> {
    check(cancel)?;
    validate_selection(entries)?;
    let stage = Staging::create(parent).map_err(io::Error::other)?;
    {
        let mut writer = ArchiveWriter {
            tar: tar::Builder::new(GzEncoder::new(&stage.file, Compression::fast())),
            cancel,
            members: 0,
            bytes: 0,
        };
        for entry in entries {
            let pin = parent.pin_listed_item(
                displayed_parent,
                &entry.name,
                observed(entry)?,
                entry.kind,
            )?;
            writer.append(pin, Path::new(&entry.name), 1)?;
        }
        writer.tar.into_inner()?.finish()?;
    }
    stage.file.sync_all()?;
    for entry in entries {
        parent.pin_listed_item(displayed_parent, &entry.name, observed(entry)?, entry.kind)?;
    }
    publish_archive(
        stage,
        entries,
        ".tar.gz",
        cancel,
        parent,
        displayed_parent,
        publication,
    )
}

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut j = 0;
        while j < 8 {
            c = if c & 1 != 0 {
                0xedb8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            j += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    crc = !crc;
    for &b in bytes {
        crc = CRC32_TABLE[((crc ^ u32::from(b)) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

fn dos_timestamp(unix_secs: i64) -> (u16, u16) {
    // Convert Unix epoch seconds to UTC calendar date for DOS ZIP headers.
    let clamped = unix_secs.clamp(315_532_800, 4_354_819_199); // 1980-01-01 .. 2107-12-31
    let days = clamped.div_euclid(86_400);
    let secs_of_day = clamped.rem_euclid(86_400) as u32;
    let hour = (secs_of_day / 3600) as u16;
    let minute = ((secs_of_day % 3600) / 60) as u16;
    let second = ((secs_of_day % 60) / 2) as u16;

    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u16;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u16;
    let year = (if month <= 2 { y + 1 } else { y }).clamp(1980, 2107) as u16;

    let dos_time = (hour << 11) | (minute << 5) | second;
    let dos_date = ((year - 1980) << 9) | (month << 5) | day;
    (dos_time, dos_date)
}

struct ZipRecord {
    name: Vec<u8>,
    flags: u16,
    method: u16,
    dos_time: u16,
    dos_date: u16,
    crc32: u32,
    compressed_size: u32,
    uncompressed_size: u32,
    external_attr: u32,
    local_header_offset: u32,
}

struct ZipWriter<'a> {
    out: &'a mut File,
    cancel: &'a Cancellation,
    records: Vec<ZipRecord>,
    total_uncompressed: u64,
}

impl ZipWriter<'_> {
    fn write_entry(&mut self, pin: OwnedFd, rel_path: &Path, depth: usize) -> io::Result<()> {
        check(self.cancel)?;
        if self.records.len() >= 65_535 || depth > 128 {
            return Err(io::Error::other("ZIP 归档超过条目数量或目录深度限制"));
        }
        let pin = File::from(pin);
        let before = fs::fstat(&pin)?;
        let meta = pin.metadata()?;
        let (dos_time, dos_date) = dos_timestamp(before.st_mtime);
        let mut raw_name = rel_path.as_os_str().as_bytes().to_vec();
        if meta.is_dir() && !raw_name.ends_with(b"/") {
            raw_name.push(b'/');
        }
        if raw_name.len() > 4095 {
            return Err(io::Error::other("归档中的路径过长"));
        }
        let flags = if std::str::from_utf8(&raw_name).is_ok() {
            0x0800u16 // UTF-8 filename flag
        } else {
            0u16
        };

        let header_offset = self.out.stream_position()?;
        let local_header_offset = u32::try_from(header_offset)
            .map_err(|_| io::Error::other("ZIP 归档体积超过 4 GiB 限制"))?;

        if meta.is_file() {
            let expected_len = meta.len();
            let uncompressed_size = u32::try_from(expected_len)
                .map_err(|_| io::Error::other("单个文件超过 ZIP32 4 GiB 限制"))?;
            self.total_uncompressed = self.total_uncompressed.saturating_add(expected_len);
            if self.total_uncompressed > 4 * (1u64 << 30) {
                return Err(io::Error::other("ZIP 归档未压缩总大小超过 4 GiB 限制"));
            }
            let method = if expected_len == 0 { 0u16 } else { 8u16 };
            let external_attr = (0o100_000 | (meta.mode() & 0o777)) << 16;
            self.write_local_header(&raw_name, flags, method, dos_time, dos_date, 0, 0, 0)?;

            let data_start = self.out.stream_position()?;
            let mut crc = 0u32;
            let mut read_total = 0u64;
            if expected_len > 0 {
                let mut source = CancellableFile {
                    file: File::open(fd_path(&pin))?,
                    cancel: self.cancel,
                };
                let mut encoder = DeflateEncoder::new(&mut *self.out, Compression::fast());
                // Directory recursion must not reserve a file's streaming
                // buffer on every stack frame up to the supported depth.
                let mut buf = vec![0u8; 32 * 1024];
                loop {
                    check(self.cancel)?;
                    let n = source.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    read_total = read_total.saturating_add(n as u64);
                    if read_total > expected_len {
                        return Err(io::Error::other("压缩期间源文件长度发生变化"));
                    }
                    crc = crc32_update(crc, &buf[..n]);
                    encoder.write_all(&buf[..n])?;
                }
                encoder.finish()?;
                if read_total != expected_len {
                    return Err(io::Error::other("压缩期间源文件长度发生变化"));
                }
            }
            let data_end = self.out.stream_position()?;
            let compressed_size = u32::try_from(data_end - data_start)
                .map_err(|_| io::Error::other("ZIP 归档体积超过 4 GiB 限制"))?;

            // Patch CRC32, compressed size, and uncompressed size in Local File Header.
            self.out.seek(SeekFrom::Start(header_offset + 14))?;
            self.out.write_all(&crc.to_le_bytes())?;
            self.out.write_all(&compressed_size.to_le_bytes())?;
            self.out.write_all(&uncompressed_size.to_le_bytes())?;
            self.out.seek(SeekFrom::Start(data_end))?;

            self.records.push(ZipRecord {
                name: raw_name,
                flags,
                method,
                dos_time,
                dos_date,
                crc32: crc,
                compressed_size,
                uncompressed_size,
                external_attr,
                local_header_offset,
            });
        } else if meta.is_dir() {
            let external_attr = ((0o040_000 | (meta.mode() & 0o777)) << 16) | 0x10;
            self.write_local_header(&raw_name, flags, 0, dos_time, dos_date, 0, 0, 0)?;
            self.records.push(ZipRecord {
                name: raw_name,
                flags,
                method: 0,
                dos_time,
                dos_date,
                crc32: 0,
                compressed_size: 0,
                uncompressed_size: 0,
                external_attr,
                local_header_offset,
            });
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
                self.write_entry(
                    child,
                    &rel_path.join(OsStr::from_bytes(name.to_bytes())),
                    depth + 1,
                )?;
            }
        } else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "归档仅支持普通文件和文件夹：{}",
                    crate::display_native_name(rel_path.as_os_str())
                ),
            ));
        }

        if content_observation(&before) != content_observation(&fs::fstat(&pin)?) {
            return Err(io::Error::other("压缩期间源文件或文件夹发生变化"));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn write_local_header(
        &mut self,
        name: &[u8],
        flags: u16,
        method: u16,
        dos_time: u16,
        dos_date: u16,
        crc32: u32,
        compressed: u32,
        uncompressed: u32,
    ) -> io::Result<()> {
        self.out.write_all(&0x0403_4b50u32.to_le_bytes())?;
        self.out.write_all(&20u16.to_le_bytes())?; // version needed: 2.0
        self.out.write_all(&flags.to_le_bytes())?;
        self.out.write_all(&method.to_le_bytes())?;
        self.out.write_all(&dos_time.to_le_bytes())?;
        self.out.write_all(&dos_date.to_le_bytes())?;
        self.out.write_all(&crc32.to_le_bytes())?;
        self.out.write_all(&compressed.to_le_bytes())?;
        self.out.write_all(&uncompressed.to_le_bytes())?;
        self.out.write_all(&(name.len() as u16).to_le_bytes())?;
        self.out.write_all(&0u16.to_le_bytes())?; // extra length
        self.out.write_all(name)?;
        Ok(())
    }

    fn finish(self) -> io::Result<()> {
        let cd_offset = u32::try_from(self.out.stream_position()?)
            .map_err(|_| io::Error::other("ZIP 归档体积超过 4 GiB 限制"))?;
        for record in &self.records {
            self.out.write_all(&0x0201_4b50u32.to_le_bytes())?;
            self.out.write_all(&((3u16 << 8) | 20u16).to_le_bytes())?; // Unix + 2.0
            self.out.write_all(&20u16.to_le_bytes())?; // version needed: 2.0
            self.out.write_all(&record.flags.to_le_bytes())?;
            self.out.write_all(&record.method.to_le_bytes())?;
            self.out.write_all(&record.dos_time.to_le_bytes())?;
            self.out.write_all(&record.dos_date.to_le_bytes())?;
            self.out.write_all(&record.crc32.to_le_bytes())?;
            self.out.write_all(&record.compressed_size.to_le_bytes())?;
            self.out
                .write_all(&record.uncompressed_size.to_le_bytes())?;
            self.out
                .write_all(&(record.name.len() as u16).to_le_bytes())?;
            self.out.write_all(&0u16.to_le_bytes())?; // extra len
            self.out.write_all(&0u16.to_le_bytes())?; // comment len
            self.out.write_all(&0u16.to_le_bytes())?; // disk number
            self.out.write_all(&0u16.to_le_bytes())?; // internal attrs
            self.out.write_all(&record.external_attr.to_le_bytes())?;
            self.out
                .write_all(&record.local_header_offset.to_le_bytes())?;
            self.out.write_all(&record.name)?;
        }
        let cd_end = self.out.stream_position()?;
        let cd_size = u32::try_from(cd_end - u64::from(cd_offset))
            .map_err(|_| io::Error::other("ZIP 中央目录超过 4 GiB 限制"))?;
        let count = self.records.len() as u16;
        self.out.write_all(&0x0605_4b50u32.to_le_bytes())?;
        self.out.write_all(&0u16.to_le_bytes())?; // disk
        self.out.write_all(&0u16.to_le_bytes())?; // cd start disk
        self.out.write_all(&count.to_le_bytes())?;
        self.out.write_all(&count.to_le_bytes())?;
        self.out.write_all(&cd_size.to_le_bytes())?;
        self.out.write_all(&cd_offset.to_le_bytes())?;
        self.out.write_all(&0u16.to_le_bytes())?; // comment len
        self.out.flush()?;
        Ok(())
    }
}

/// Compress a committed selection into a sibling `.zip` archive in its held
/// parent using pure Rust Deflate streaming. Publication is atomic and never
/// replaces an existing entry. Call on a worker thread.
pub fn create_zip(
    parent: &DirectoryHandle,
    displayed_parent: &Path,
    entries: &[FileEntry],
    cancel: &Cancellation,
) -> io::Result<OsString> {
    create_zip_using(
        parent,
        displayed_parent,
        entries,
        cancel,
        ArchivePublication {
            durable: false,
            checkpoint: None,
        },
    )
    .map(|receipt| receipt.name)
}

/// Return exact publication and namespace-sync evidence for a new archive.
pub fn create_zip_durable(
    parent: &DirectoryHandle,
    displayed_parent: &Path,
    entries: &[FileEntry],
    cancel: &Cancellation,
) -> io::Result<ArchiveOutputReceipt> {
    create_zip_using(
        parent,
        displayed_parent,
        entries,
        cancel,
        ArchivePublication {
            durable: true,
            checkpoint: None,
        },
    )
}

/// Persist each exact candidate after archive data sync and before publication.
/// Checkpoint errors prevent publication and safely clean private staging.
pub fn create_zip_checkpointed(
    parent: &DirectoryHandle,
    displayed_parent: &Path,
    entries: &[FileEntry],
    cancel: &Cancellation,
    checkpoint: &dyn Fn(&OsStr, FileIdentity) -> io::Result<()>,
) -> io::Result<ArchiveOutputReceipt> {
    create_zip_using(
        parent,
        displayed_parent,
        entries,
        cancel,
        ArchivePublication {
            durable: true,
            checkpoint: Some(checkpoint),
        },
    )
}

fn create_zip_using(
    parent: &DirectoryHandle,
    displayed_parent: &Path,
    entries: &[FileEntry],
    cancel: &Cancellation,
    publication: ArchivePublication<'_>,
) -> io::Result<ArchiveOutputReceipt> {
    check(cancel)?;
    validate_selection(entries)?;
    let mut stage = Staging::create(parent).map_err(io::Error::other)?;
    {
        let mut writer = ZipWriter {
            out: &mut stage.file,
            cancel,
            records: Vec::new(),
            total_uncompressed: 0,
        };
        for entry in entries {
            let pin = parent.pin_listed_item(
                displayed_parent,
                &entry.name,
                observed(entry)?,
                entry.kind,
            )?;
            writer.write_entry(pin, Path::new(&entry.name), 1)?;
        }
        writer.finish()?;
    }
    stage.file.sync_all()?;
    for entry in entries {
        parent.pin_listed_item(displayed_parent, &entry.name, observed(entry)?, entry.kind)?;
    }
    publish_archive(
        stage,
        entries,
        ".zip",
        cancel,
        parent,
        displayed_parent,
        publication,
    )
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

    #[test]
    fn create_zip_round_trips_preview_extraction_empty_dirs_and_conflicts() {
        let folder = Folder::new();
        let held = DirectoryHandle::open(&folder.0).unwrap();
        let dir = folder.0.join("文档");
        fs::create_dir_all(dir.join("空目录")).unwrap();
        fs::write(dir.join("hello.txt"), b"Hello ZIP world!\n".repeat(64)).unwrap();
        fs::write(folder.0.join("empty.bin"), b"").unwrap();
        fs::write(folder.0.join("归档.zip"), b"keep existing").unwrap();

        let selected: Vec<_> = folder
            .list()
            .into_iter()
            .filter(|e| e.name != OsStr::new("归档.zip"))
            .collect();
        let archive_name =
            create_zip(&held, &folder.0, &selected, &Cancellation::default()).unwrap();
        assert_eq!(archive_name, OsStr::new("归档 (2).zip"));
        assert_eq!(
            fs::read(folder.0.join("归档.zip")).unwrap(),
            b"keep existing"
        );

        let zip_entry = folder
            .list()
            .into_iter()
            .find(|e| e.name == archive_name)
            .unwrap();
        let preview = crate::read_archive_preview(
            &held,
            &folder.0,
            &archive_name,
            zip_entry.identity.unwrap(),
            &Cancellation::default(),
        )
        .unwrap();
        assert_eq!(preview.format, "ZIP");
        assert!(preview.total_entries >= 4);

        let extracted_name = crate::extract_archive(
            &held,
            &folder.0,
            &archive_name,
            zip_entry.identity.unwrap(),
            &Cancellation::default(),
        )
        .unwrap();
        let out = folder.0.join(&extracted_name);
        assert!(out.join("文档/空目录").is_dir());
        assert_eq!(
            fs::read(out.join("文档/hello.txt")).unwrap(),
            b"Hello ZIP world!\n".repeat(64)
        );
        assert_eq!(fs::read(out.join("empty.bin")).unwrap(), b"");
    }

    #[test]
    fn durable_archive_publication_preserves_conflicts_and_exact_outputs() {
        for zip in [false, true] {
            let folder = Folder::new();
            let held = DirectoryHandle::open(&folder.0).unwrap();
            fs::write(folder.0.join("input.txt"), b"archive input bytes").unwrap();
            let entries = folder.list();
            let occupied = if zip {
                "input.txt.zip"
            } else {
                "input.txt.tar.gz"
            };
            fs::write(folder.0.join(occupied), b"existing sibling").unwrap();
            let receipt = if zip {
                create_zip_durable(&held, &folder.0, &entries, &Cancellation::default())
            } else {
                create_tar_gz_durable(&held, &folder.0, &entries, &Cancellation::default())
            }
            .unwrap();
            assert!(matches!(
                receipt.evidence,
                ArchivePublicationEvidence::Synced
            ));
            assert_ne!(receipt.name, OsStr::new(occupied));
            assert_eq!(
                fs::read(folder.0.join(occupied)).unwrap(),
                b"existing sibling"
            );
            let stat = rustix::fs::statat(
                &held.fd,
                &receipt.name,
                rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
            )
            .unwrap();
            assert_eq!(
                receipt.identity,
                FileIdentity {
                    device: stat.st_dev,
                    inode: stat.st_ino
                }
            );
            let extracted = crate::extract_archive_durable(
                &held,
                &folder.0,
                &receipt.name,
                receipt.identity,
                &Cancellation::default(),
            )
            .unwrap();
            assert!(matches!(
                extracted.evidence,
                ArchivePublicationEvidence::Synced
            ));
            assert_eq!(
                fs::read(folder.0.join(&extracted.name).join("input.txt")).unwrap(),
                b"archive input bytes"
            );
        }
    }

    #[test]
    fn durable_archive_sync_failure_retains_published_names_and_source_bytes() {
        for zip in [false, true] {
            let folder = Folder::new();
            let held = DirectoryHandle::open(&folder.0).unwrap();
            fs::write(folder.0.join("input.txt"), b"source survives sync fault").unwrap();
            let entries = folder.list();
            let receipt = crate::archive::archive_sync_probe::with_failure(|| {
                if zip {
                    create_zip_durable(&held, &folder.0, &entries, &Cancellation::default())
                } else {
                    create_tar_gz_durable(&held, &folder.0, &entries, &Cancellation::default())
                }
            })
            .unwrap();
            assert!(matches!(
                receipt.evidence,
                ArchivePublicationEvidence::PublishedUnconfirmed(_)
            ));
            assert!(folder.0.join(&receipt.name).is_file());
            let extracted = crate::archive::archive_sync_probe::with_failure(|| {
                crate::extract_archive_durable(
                    &held,
                    &folder.0,
                    &receipt.name,
                    receipt.identity,
                    &Cancellation::default(),
                )
            })
            .unwrap();
            assert!(matches!(
                extracted.evidence,
                ArchivePublicationEvidence::PublishedUnconfirmed(_)
            ));
            assert_eq!(
                fs::read(folder.0.join(&extracted.name).join("input.txt")).unwrap(),
                b"source survives sync fault"
            );
            assert_eq!(
                fs::read(folder.0.join("input.txt")).unwrap(),
                b"source survives sync fault"
            );
        }
    }

    #[test]
    fn durable_extraction_preserves_supported_deep_tree_limits() {
        let folder = Folder::new();
        let held = DirectoryHandle::open(&folder.0).unwrap();
        let mut relative = PathBuf::from("tree");
        fs::create_dir(folder.0.join(&relative)).unwrap();
        for depth in 0..126 {
            relative.push(format!("d{depth}"));
            fs::create_dir(folder.0.join(&relative)).unwrap();
        }
        relative.push("payload");
        fs::write(folder.0.join(&relative), b"deep tree bytes").unwrap();
        let receipt =
            create_zip_durable(&held, &folder.0, &folder.list(), &Cancellation::default()).unwrap();
        let extracted = crate::extract_archive_durable(
            &held,
            &folder.0,
            &receipt.name,
            receipt.identity,
            &Cancellation::default(),
        )
        .unwrap();
        assert!(matches!(
            extracted.evidence,
            ArchivePublicationEvidence::Synced
        ));
        assert_eq!(
            fs::read(folder.0.join(extracted.name).join(relative)).unwrap(),
            b"deep tree bytes"
        );
    }

    #[test]
    fn archive_checkpoints_precede_each_actual_publication_attempt() {
        use std::cell::RefCell;
        for zip in [false, true] {
            let folder = Folder::new();
            let held = DirectoryHandle::open(&folder.0).unwrap();
            fs::write(folder.0.join("input.txt"), b"checkpoint payload").unwrap();
            let selected = folder.list();
            let candidates = RefCell::new(Vec::new());
            let checkpoint = |name: &OsStr, identity: FileIdentity| {
                let mut candidates = candidates.borrow_mut();
                if candidates.is_empty() {
                    assert!(
                        !folder.0.join(name).exists(),
                        "candidate is journaled before publication"
                    );
                    fs::write(folder.0.join(name), b"concurrent target").unwrap();
                } else {
                    assert!(!folder.0.join(name).exists());
                }
                candidates.push((name.to_owned(), identity));
                Ok(())
            };
            let receipt = if zip {
                create_zip_checkpointed(
                    &held,
                    &folder.0,
                    &selected,
                    &Cancellation::default(),
                    &checkpoint,
                )
            } else {
                create_tar_gz_checkpointed(
                    &held,
                    &folder.0,
                    &selected,
                    &Cancellation::default(),
                    &checkpoint,
                )
            }
            .unwrap();
            assert!(matches!(
                receipt.evidence,
                ArchivePublicationEvidence::Synced
            ));
            let candidates = candidates.into_inner();
            assert_eq!(candidates.len(), 2);
            assert_eq!(receipt.name, candidates[1].0);
            assert!(
                candidates
                    .iter()
                    .all(|(_, identity)| *identity == receipt.identity)
            );
            assert_eq!(
                fs::read(folder.0.join(&candidates[0].0)).unwrap(),
                b"concurrent target"
            );
            let extracted_candidates = RefCell::new(Vec::new());
            let extracted = crate::extract_archive_checkpointed(
                &held,
                &folder.0,
                &receipt.name,
                receipt.identity,
                &Cancellation::default(),
                &|name, identity| {
                    let mut candidates = extracted_candidates.borrow_mut();
                    assert!(!folder.0.join(name).exists());
                    if candidates.is_empty() {
                        fs::write(folder.0.join(name), b"concurrent extraction target").unwrap();
                    }
                    candidates.push((name.to_owned(), identity));
                    Ok(())
                },
            )
            .unwrap();
            let candidates = extracted_candidates.into_inner();
            assert_eq!(candidates.len(), 2);
            assert_eq!(extracted.name, candidates[1].0);
            assert!(
                candidates
                    .iter()
                    .all(|(_, identity)| *identity == extracted.identity)
            );
            assert_eq!(
                fs::read(folder.0.join(&candidates[0].0)).unwrap(),
                b"concurrent extraction target"
            );
            assert_eq!(
                fs::read(folder.0.join(extracted.name).join("input.txt")).unwrap(),
                b"checkpoint payload"
            );
        }
    }

    #[test]
    fn archive_checkpoint_refusal_never_publishes_or_advances_the_candidate() {
        use std::cell::Cell;
        for zip in [false, true] {
            let folder = Folder::new();
            let held = DirectoryHandle::open(&folder.0).unwrap();
            fs::write(folder.0.join("input.txt"), b"intact source").unwrap();
            let selected = folder.list();
            let calls = Cell::new(0);
            let refuse = |_: &OsStr, _: FileIdentity| {
                calls.set(calls.get() + 1);
                Err(io::Error::other("injected checkpoint refusal"))
            };
            let failed = if zip {
                create_zip_checkpointed(
                    &held,
                    &folder.0,
                    &selected,
                    &Cancellation::default(),
                    &refuse,
                )
            } else {
                create_tar_gz_checkpointed(
                    &held,
                    &folder.0,
                    &selected,
                    &Cancellation::default(),
                    &refuse,
                )
            };
            assert!(failed.is_err());
            assert_eq!(calls.get(), 1);
            assert_eq!(fs::read_dir(&folder.0).unwrap().count(), 1);
            let name = create_zip(&held, &folder.0, &selected, &Cancellation::default()).unwrap();
            let stat =
                rustix::fs::statat(&held.fd, &name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW).unwrap();
            calls.set(0);
            let failed = crate::extract_archive_checkpointed(
                &held,
                &folder.0,
                &name,
                FileIdentity {
                    device: stat.st_dev,
                    inode: stat.st_ino,
                },
                &Cancellation::default(),
                &refuse,
            );
            assert!(failed.is_err());
            assert_eq!(
                calls.get(),
                1,
                "a checkpoint failure cannot select another basename"
            );
            assert_eq!(fs::read_dir(&folder.0).unwrap().count(), 2);
            assert_eq!(
                fs::read(folder.0.join("input.txt")).unwrap(),
                b"intact source"
            );
        }
    }
}
