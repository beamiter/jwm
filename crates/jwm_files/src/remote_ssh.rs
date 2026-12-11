//! SFTP access through the desktop's GIO backend.

use crate::{
    profile_route,
    remote_copy::{Input, RelayWriter},
    remote_download::{self, Target},
    remote_location::{RemoteEntry, RemoteEntryKind, RemoteLocation},
    remote_rename::{self, Outcome},
    remote_transfer::Progress,
    remote_upload::{SelectedSource, Source},
};
use futures_channel::oneshot;
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    fs,
    io::{self, Read, Write},
    os::fd::AsRawFd,
    path::Component,
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const ATTRIBUTES: &str = "standard::name,standard::type,standard::size,time::modified,time::modified-usec,time::modified-nsec";
const BATCH_SIZE: i32 = 128;
const SFTP_ENUMERATION_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(100),
    Duration::from_millis(250),
    Duration::from_millis(500),
];
const PREVIEW_LIMIT: usize = jwm_file_core::IMAGE_PREVIEW_BYTE_LIMIT + 1;
const PREVIEW_TIMEOUT: Duration = Duration::from_secs(30);
const DOCUMENT_LIMIT: usize = 64 * 1024 * 1024;
const DOCUMENT_TIMEOUT: Duration = Duration::from_secs(90);
const RENAME_TIMEOUT: Duration = Duration::from_secs(20);
const WITNESS_TIMEOUT: Duration = Duration::from_secs(8);
const UPLOAD_CONTROL_TIMEOUT: Duration = Duration::from_secs(15);
const DIAGNOSTIC_LIMIT: usize = 4096;
const WITNESS_ATTRIBUTES: &str = "standard::type,standard::size";
const READ_FILE_CHANGED: &str = "读取期间 SFTP 源文件已变化。";
const READ_VERSION_ATTRIBUTES: [&str; 10] = [
    "time::modified",
    "time::modified-usec",
    "time::modified-nsec",
    "time::changed",
    "time::changed-usec",
    "time::changed-nsec",
    "id::file",
    "unix::device",
    "unix::inode",
    "etag::value",
];

async fn wait_for<T>(
    start: impl FnOnce(oneshot::Sender<Result<T, glib::Error>>),
) -> Result<T, glib::Error> {
    let (send, receive) = oneshot::channel();
    start(send);
    receive
        .await
        .map_err(|_| glib::Error::new(gio::IOErrorEnum::Failed, "SFTP 操作未返回结果。"))?
}

async fn enumerate(
    file: &gio::File,
    cancel: &gio::Cancellable,
) -> Result<gio::FileEnumerator, glib::Error> {
    wait_for(|send| {
        file.enumerate_children_async(
            ATTRIBUTES,
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            glib::Priority::DEFAULT,
            Some(cancel),
            move |result| {
                let _ = send.send(result);
            },
        );
    })
    .await
}

async fn mount(
    file: &gio::File,
    parent: &gtk::ApplicationWindow,
    cancel: &gio::Cancellable,
) -> Result<(), glib::Error> {
    // GVfs delegates SSH authentication and host verification to its SSH
    // client. The GTK operation displays the backend's prompts in this window.
    let operation = gtk::MountOperation::new(Some(parent));
    let result = wait_for(|send| {
        file.mount_enclosing_volume(
            gio::MountMountFlags::NONE,
            Some(&operation),
            Some(cancel),
            move |result| {
                let _ = send.send(result);
            },
        );
    })
    .await;
    match result {
        Err(error) if error.matches(gio::IOErrorEnum::AlreadyMounted) => Ok(()),
        result => result,
    }
}

/// Authenticate/mount an exact saved history root before nofollow inspection.
/// Does not enumerate or expose any rows. Command profiles use their own checked transport.
pub(super) async fn ensure_history_mount(
    uri: &str,
    parent: &gtk::ApplicationWindow,
    cancel: &gio::Cancellable,
) -> Result<(), String> {
    if cancel.is_cancelled() {
        return Err("已取消远程历史查询。".into());
    }
    if profile_route::is_profile_uri(uri) {
        return Ok(());
    }
    mount(&gio::File::for_uri(uri), parent, cancel)
        .await
        .map_err(error_message)
}

fn entry(info: gio::FileInfo) -> Result<RemoteEntry, glib::Error> {
    let invalid_name =
        || glib::Error::new(gio::IOErrorEnum::InvalidData, "SFTP 返回了无效的文件名。");
    if !info.has_attribute("standard::name") {
        return Err(invalid_name());
    }
    let name = info.name().into_os_string();
    if !matches!(std::path::Path::new(&name).components().next(), Some(Component::Normal(part)) if part == name)
    {
        return Err(invalid_name());
    }
    let kind = match info.file_type() {
        gio::FileType::Directory => RemoteEntryKind::Directory,
        gio::FileType::Regular => RemoteEntryKind::File,
        gio::FileType::SymbolicLink => RemoteEntryKind::Symlink,
        _ => RemoteEntryKind::Other,
    };
    let size = (kind == RemoteEntryKind::File && info.has_attribute("standard::size"))
        .then(|| u64::try_from(info.size()).ok())
        .flatten();
    Ok(RemoteEntry {
        name,
        kind,
        size,
        modified: modified(&info),
    })
}

fn modified(info: &gio::FileInfo) -> Option<SystemTime> {
    if info.attribute_type("time::modified") != gio::FileAttributeType::Uint64 {
        return None;
    }
    let subseconds = |attribute: &str, units_per_second| {
        (info.attribute_type(attribute) == gio::FileAttributeType::Uint32)
            .then(|| info.attribute_uint32(attribute))
            .filter(|value| *value < units_per_second)
    };
    let nanos = subseconds("time::modified-nsec", 1_000_000_000)
        .or_else(|| subseconds("time::modified-usec", 1_000_000).map(|micros| micros * 1000))
        .unwrap_or_default();
    UNIX_EPOCH.checked_add(Duration::new(
        info.attribute_uint64("time::modified"),
        nanos,
    ))
}

async fn read_entries(
    enumerator: &gio::FileEnumerator,
    cancel: &gio::Cancellable,
) -> Result<Vec<RemoteEntry>, glib::Error> {
    let mut entries = Vec::new();
    loop {
        let batch = wait_for(|send| {
            enumerator.next_files_async(
                BATCH_SIZE,
                glib::Priority::DEFAULT,
                Some(cancel),
                move |result| {
                    let _ = send.send(result);
                },
            );
        })
        .await?;
        if batch.is_empty() {
            return Ok(entries);
        }
        for info in batch {
            entries.push(entry(info)?);
        }
    }
}

fn error_message(error: glib::Error) -> String {
    if error.matches(gio::IOErrorEnum::NotSupported) {
        return format!(
            "当前桌面会话无法使用 SFTP。请安装 GVfs 的 SFTP 后端并确认用户 D-Bus 会话可用。{error}"
        );
    }
    error.to_string()
}

async fn enumerate_with_mount(
    file: &gio::File,
    parent: &gtk::ApplicationWindow,
    cancel: &gio::Cancellable,
) -> Result<gio::FileEnumerator, glib::Error> {
    match enumerate(file, cancel).await {
        Err(error) if error.matches(gio::IOErrorEnum::NotMounted) => {
            mount(file, parent, cancel).await?;
            enumerate(file, cancel).await
        }
        result => result,
    }
}

async fn retry_not_mounted<T, F, Fut>(
    cancel: &gio::Cancellable,
    delays: &[Duration],
    mut attempt: F,
) -> Result<T, glib::Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, glib::Error>>,
{
    let mut delays = delays.iter();
    loop {
        if cancel.is_cancelled() {
            return Err(glib::Error::new(
                gio::IOErrorEnum::Cancelled,
                "已取消读取 SFTP 目录。",
            ));
        }
        match attempt().await {
            Err(error) if error.matches(gio::IOErrorEnum::NotMounted) && !cancel.is_cancelled() => {
                let Some(&delay) = delays.next() else {
                    return Err(error);
                };
                glib::timeout_future(delay).await;
            }
            result => return result,
        }
    }
}

async fn list_once(
    file: &gio::File,
    parent: &gtk::ApplicationWindow,
    cancel: &gio::Cancellable,
) -> Result<Vec<RemoteEntry>, glib::Error> {
    let enumerator = enumerate_with_mount(file, parent, cancel).await?;
    let result = read_entries(&enumerator, cancel).await;
    // Release the enumerator independently of the listing's cancellation token.
    enumerator.close_async(glib::Priority::DEFAULT, gio::Cancellable::NONE, |_| {});
    result
}

pub(super) async fn list(
    uri: &str,
    parent: &gtk::ApplicationWindow,
    cancel: &gio::Cancellable,
) -> Result<Vec<RemoteEntry>, String> {
    if profile_route::is_profile_uri(uri) {
        let uri = uri.to_owned();
        return worker(cancel, move |cancel| profile_route::list(&uri, cancel)).await;
    }
    let file = gio::File::for_uri(uri);
    // GVfs can keep a disconnected backend registered while it unmounts.
    // Retry the read-only listing on NotMounted. Partial rows are discarded;
    // this path never replays an open, write, or permission error.
    retry_not_mounted(cancel, &SFTP_ENUMERATION_RETRY_DELAYS, || {
        list_once(&file, parent, cancel)
    })
    .await
    .map_err(error_message)
}

/// Enumerate fresh actual metadata with bounded per-directory buffering. No cache.
/// False means the visitor stopped before EOF; callers must disclose partial coverage.
pub(super) async fn visit_directory(
    uri: &str,
    parent: &gtk::ApplicationWindow,
    cancel: &gio::Cancellable,
    emit: &mut dyn FnMut(RemoteEntry) -> bool,
) -> Result<bool, String> {
    let child = gio::Cancellable::new();
    let linked = child.clone();
    let handler = cancel.connect_cancelled(move |_| linked.cancel());
    let guard = PreviewRequest {
        caller: cancel,
        handler,
        cancellable: child.clone(),
    };
    if cancel.is_cancelled() {
        child.cancel();
    }
    let cancel = &child;
    if profile_route::is_profile_uri(uri) {
        enum Item {
            Entry(RemoteEntry),
            Done(Result<bool, String>),
        }
        let (send, receive) = mpsc::sync_channel(128);
        let worker_cancel = child.clone();
        let uri = uri.to_owned();
        std::thread::Builder::new()
            .name("jwm-history-directory".into())
            .spawn(move || {
                let result = profile_route::visit_directory(&uri, &worker_cancel, |entry| {
                    send.send(Item::Entry(entry)).is_ok()
                });
                let _ = send.send(Item::Done(result));
            })
            .map_err(|_| "无法启动远端目录读取。".to_owned())?;
        loop {
            if cancel.is_cancelled() {
                return Err("已取消远程历史查询。".into());
            }
            match receive.try_recv() {
                Ok(Item::Entry(entry)) => {
                    if !emit(entry) {
                        return Ok(false);
                    }
                }
                Ok(Item::Done(result)) => {
                    drop(guard);
                    return result;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err("远端目录读取意外结束。".into());
                }
                Err(mpsc::TryRecvError::Empty) => {
                    glib::timeout_future(Duration::from_millis(2)).await
                }
            }
        }
    }
    let file = gio::File::for_uri(uri);
    let enumerator = enumerate_with_mount(&file, parent, cancel)
        .await
        .map_err(error_message)?;
    let result = async {
        loop {
            if cancel.is_cancelled() {
                return Err("已取消远程历史查询。".into());
            }
            let batch = wait_for(|send| {
                enumerator.next_files_async(
                    BATCH_SIZE,
                    glib::Priority::DEFAULT,
                    Some(cancel),
                    move |result| {
                        let _ = send.send(result);
                    },
                )
            })
            .await
            .map_err(error_message)?;
            if batch.is_empty() {
                return Ok(true);
            }
            for info in batch {
                if !emit(entry(info).map_err(error_message)?) {
                    return Ok(false);
                }
            }
        }
    }
    .await;
    enumerator.close_async(glib::Priority::DEFAULT, gio::Cancellable::NONE, |_| {});
    result
}

pub(super) async fn nofollow_kind(
    uri: &str,
    cancel: &gio::Cancellable,
) -> Result<Option<RemoteEntryKind>, String> {
    let uri = uri.to_owned();
    worker(cancel, move |cancel| {
        if profile_route::is_profile_uri(&uri) {
            return profile_route::lstat(&uri, cancel);
        }
        let file = gio::File::for_uri(&uri);
        match file.query_info(
            "standard::type,standard::is-symlink",
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            Some(cancel),
        ) {
            Ok(info) => Ok(Some(if info.is_symlink() {
                RemoteEntryKind::Symlink
            } else {
                match info.file_type() {
                    gio::FileType::Directory => RemoteEntryKind::Directory,
                    gio::FileType::Regular => RemoteEntryKind::File,
                    gio::FileType::SymbolicLink => RemoteEntryKind::Symlink,
                    _ => RemoteEntryKind::Other,
                }
            })),
            Err(error) if error.matches(gio::IOErrorEnum::NotFound) => Ok(None),
            Err(error) => Err(error_message(error)),
        }
    })
    .await
}

fn read_preview_on_worker(
    uri: &str,
    byte_limit: usize,
    cancel: &gio::Cancellable,
) -> Result<Vec<u8>, String> {
    with_regular_reader(uri, cancel, |reader| {
        let reader = reader.with_unknown_zero_size();
        let capacity = reader.size.unwrap_or(0).min(byte_limit as u64) as usize;
        let mut bytes = Vec::with_capacity(capacity);
        reader.transfer(Some(byte_limit), |chunk| {
            bytes.extend_from_slice(chunk);
            Ok(())
        })?;
        Ok(bytes)
    })
}

struct PreviewRequest<'a> {
    caller: &'a gio::Cancellable,
    handler: Option<gio::CancelledHandlerId>,
    cancellable: gio::Cancellable,
}

impl Drop for PreviewRequest<'_> {
    fn drop(&mut self) {
        self.cancellable.cancel();
        if let Some(handler) = self.handler.take() {
            self.caller.disconnect_cancelled(handler);
        }
    }
}

pub(super) async fn read_preview(
    uri: &str,
    byte_limit: usize,
    cancel: &gio::Cancellable,
) -> Result<Vec<u8>, String> {
    if byte_limit > PREVIEW_LIMIT {
        return Err("SFTP 预览请求超出字节限制".into());
    }
    let uri = uri.to_owned();
    read_with_timeout(cancel, PREVIEW_TIMEOUT, move |cancel| {
        read_preview_on_worker(&uri, byte_limit, cancel)
    })
    .await
}

/// Read the full verified file for a format that cannot use a truncated prefix.
pub(crate) async fn read_document(
    uri: &str,
    max_bytes: usize,
    cancel: &gio::Cancellable,
) -> Result<Vec<u8>, String> {
    if max_bytes > DOCUMENT_LIMIT {
        return Err("SFTP 文档预览请求超出字节限制。".into());
    }
    let uri = uri.to_owned();
    read_with_timeout(cancel, DOCUMENT_TIMEOUT, move |cancel| {
        with_regular_reader(&uri, cancel, |reader| {
            let reader = reader.with_unknown_zero_size();
            let too_large = || {
                format!(
                    "远程文件超过 {} MiB 的预览上限。",
                    max_bytes / (1024 * 1024)
                )
            };
            if reader.size.is_some_and(|size| size > max_bytes as u64) {
                return Err(too_large());
            }
            let mut bytes = Vec::with_capacity(reader.size.unwrap_or(0) as usize);
            reader.transfer(Some(max_bytes + 1), |chunk| {
                if bytes.len() + chunk.len() > max_bytes {
                    return Err(too_large());
                }
                bytes.extend_from_slice(chunk);
                Ok(())
            })?;
            Ok(bytes)
        })
    })
    .await
}

async fn read_with_timeout(
    cancel: &gio::Cancellable,
    timeout: Duration,
    read: impl FnOnce(&gio::Cancellable) -> Result<Vec<u8>, String> + Send + 'static,
) -> Result<Vec<u8>, String> {
    let cancellable = gio::Cancellable::new();
    let request = PreviewRequest {
        caller: cancel,
        handler: cancel.connect_cancelled({
            let cancellable = cancellable.clone();
            move |_| cancellable.cancel()
        }),
        cancellable,
    };
    glib::future_with_timeout(timeout, worker(&request.cancellable, read))
        .await
        .map_err(|_| "读取 SFTP 预览超时。".to_owned())?
}

fn download_on_worker(
    uri: &str,
    destination: &Target,
    cancel: &gio::Cancellable,
    progress: &Progress,
) -> Result<(), String> {
    let (stage, file, transferred) = with_regular_reader(uri, cancel, |reader| {
        let reader = reader.with_unknown_zero_size();
        if let Some(size) = reader.size {
            destination.check_length(size)?;
            progress.set_total(size);
        }
        let (stage, mut file) = remote_download::staged_file(destination)?;
        progress.transferring();
        let mut written = 0;
        let transferred = reader.transfer(None, |chunk| {
            written += chunk.len() as u64;
            destination.check_length(written)?;
            file.write_all(chunk).map_err(|error| error.to_string())?;
            progress.advance(chunk.len() as u64);
            Ok(())
        })?;
        Ok((stage, file, transferred))
    })?;
    progress.set_total(transferred);
    stage.publish(&file, cancel, progress)
}

pub(super) async fn download(
    uri: &str,
    destination: &Target,
    cancel: &gio::Cancellable,
    progress: &Progress,
) -> Result<(), String> {
    let (uri, destination) = (uri.to_owned(), destination.clone());
    let progress = progress.clone();
    worker(cancel, move |cancel| {
        download_on_worker(&uri, &destination, cancel, &progress)
    })
    .await
}

#[derive(PartialEq, Eq)]
struct ReadWitness {
    size: Option<u64>,
    version: [Option<glib::GString>; READ_VERSION_ATTRIBUTES.len()],
}

impl ReadWitness {
    fn new(info: gio::FileInfo) -> Result<Self, String> {
        if info.file_type() != gio::FileType::Regular || info.is_symlink() {
            return Err("只能读取 SFTP 普通文件。".into());
        }
        let size = info
            .has_attribute("standard::size")
            .then(|| u64::try_from(info.size()).map_err(|_| "SFTP 返回了无效的源文件大小。"))
            .transpose()?;
        let version = READ_VERSION_ATTRIBUTES.map(|attribute| info.attribute_as_string(attribute));
        Ok(Self { size, version })
    }

    fn agrees(&self, opened: &Self) -> bool {
        !matches!((self.size, opened.size), (Some(path), Some(handle)) if path != handle)
            && self.version.iter().zip(&opened.version).all(|(path, handle)| {
                !matches!((path, handle), (Some(path), Some(handle)) if path != handle)
            })
    }
}

struct RegularReader<'a> {
    stream: ReadInput<'a>,
    cancel: &'a gio::Cancellable,
    size: Option<u64>,
}

#[derive(Clone, Copy)]
enum ReadInput<'a> {
    Desktop(&'a gio::FileInputStream),
    Profile(&'a profile_route::Reader),
}

impl ReadInput<'_> {
    fn read(
        self,
        offset: u64,
        buffer: &mut [u8],
        cancel: &gio::Cancellable,
    ) -> Result<usize, String> {
        match self {
            Self::Desktop(stream) => stream.read(buffer, Some(cancel)).map_err(error_message),
            Self::Profile(stream) => stream.read_at(offset, buffer),
        }
    }
}

/// A pinned SFTP input used by a single media relay worker. Its path and open
/// handle retain the same witnesses for the lifetime of the relay.
pub(crate) struct MediaReader(MediaInput);

enum MediaInput {
    Desktop(Box<DesktopMediaReader>),
    Profile(Box<profile_route::Reader>),
}

impl MediaReader {
    pub(crate) fn open(uri: &str, cancel: &gio::Cancellable) -> Result<Self, String> {
        if profile_route::is_profile_uri(uri) {
            // A media relay can be stopped independently while another preview
            // is still reading the same SSH profile.
            let input = profile_route::Reader::open(uri, cancel, false)?;
            if input.len()? == 0 {
                return Err("远程媒体文件为空。".into());
            }
            Ok(Self(MediaInput::Profile(Box::new(input))))
        } else {
            let input = DesktopMediaReader::open(uri, cancel)?;
            Ok(Self(MediaInput::Desktop(Box::new(input))))
        }
    }

    pub(crate) fn len(&self) -> Result<u64, String> {
        match &self.0 {
            MediaInput::Desktop(input) => input.len(),
            MediaInput::Profile(input) => input.len(),
        }
    }

    pub(crate) fn verify(&self) -> Result<(), String> {
        match &self.0 {
            MediaInput::Desktop(input) => input.verify(),
            MediaInput::Profile(input) => input.verify(),
        }
    }

    pub(crate) fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, String> {
        match &self.0 {
            MediaInput::Desktop(input) => input.read_at(offset, buffer),
            MediaInput::Profile(input) => input.read_at(offset, buffer),
        }
    }
}

struct DesktopMediaReader {
    source: gio::File,
    stream: gio::FileInputStream,
    before: ReadWitness,
    opened: ReadWitness,
    cancel: gio::Cancellable,
    attributes: String,
}

impl DesktopMediaReader {
    pub(crate) fn open(uri: &str, cancel: &gio::Cancellable) -> Result<Self, String> {
        check_cancel(cancel)?;
        let source = gio::File::for_uri(uri);
        verify_media_route(&source, cancel)?;
        let attributes = format!(
            "{WITNESS_ATTRIBUTES},standard::is-symlink,{}",
            READ_VERSION_ATTRIBUTES.join(",")
        );
        let before = ReadWitness::new(
            source
                .query_info(
                    &attributes,
                    gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                    Some(cancel),
                )
                .map_err(error_message)?,
        )?;
        let stream = source.read(Some(cancel)).map_err(error_message)?;
        let opened = ReadWitness::new(
            stream
                .query_info(&attributes, Some(cancel))
                .map_err(error_message)?,
        )?;
        if !before.agrees(&opened) || !stream.can_seek() {
            let _ = stream.close(gio::Cancellable::NONE);
            return Err("远程媒体不支持已验证的随机读取。".into());
        }
        let reader = Self {
            source,
            stream,
            before,
            opened,
            cancel: cancel.clone(),
            attributes,
        };
        reader.verify()?;
        if reader.len()? == 0 {
            return Err("远程媒体文件为空。".into());
        }
        Ok(reader)
    }

    pub(crate) fn len(&self) -> Result<u64, String> {
        self.opened
            .size
            .or(self.before.size)
            .ok_or_else(|| "无法确认远程媒体文件大小。".into())
    }

    pub(crate) fn verify(&self) -> Result<(), String> {
        check_cancel(&self.cancel)?;
        verify_media_route(&self.source, &self.cancel)?;
        let path = ReadWitness::new(
            self.source
                .query_info(
                    &self.attributes,
                    gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                    Some(&self.cancel),
                )
                .map_err(error_message)?,
        )?;
        let opened = ReadWitness::new(
            self.stream
                .query_info(&self.attributes, Some(&self.cancel))
                .map_err(error_message)?,
        )?;
        if path != self.before || opened != self.opened {
            return Err(READ_FILE_CHANGED.into());
        }
        Ok(())
    }

    pub(crate) fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, String> {
        check_cancel(&self.cancel)?;
        let offset = i64::try_from(offset).map_err(|_| "远程媒体偏移超出范围。")?;
        self.stream
            .seek(offset, glib::SeekType::Set, Some(&self.cancel))
            .map_err(error_message)?;
        self.stream
            .read(buffer, Some(&self.cancel))
            .map_err(error_message)
    }
}

fn verify_media_route(source: &gio::File, cancel: &gio::Cancellable) -> Result<(), String> {
    let mut parent = source.parent();
    let mut depth = 0;
    while let Some(directory) = parent {
        check_cancel(cancel)?;
        if depth >= 48 {
            return Err("远程媒体目录层级超出读取限制。".into());
        }
        let info = directory
            .query_info(
                "standard::type,standard::is-symlink",
                gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                Some(cancel),
            )
            .map_err(error_message)?;
        if info.file_type() != gio::FileType::Directory || info.is_symlink() {
            return Err("远程媒体目录已改变。".into());
        }
        parent = directory.parent();
        depth += 1;
    }
    Ok(())
}

impl Drop for DesktopMediaReader {
    fn drop(&mut self) {
        let _ = self.stream.close(gio::Cancellable::NONE);
    }
}

impl RegularReader<'_> {
    fn with_unknown_zero_size(&self) -> Self {
        // A pseudo-file such as /proc/version can report zero and still return bytes.
        Self {
            size: self.size.filter(|&size| size != 0),
            ..*self
        }
    }

    fn transfer(
        &self,
        prefix: Option<usize>,
        mut consume: impl FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<u64, String> {
        let limit = match (self.size, prefix) {
            (Some(size), Some(prefix)) => Some(size.min(prefix as u64)),
            (None, Some(prefix)) => Some(prefix as u64),
            (size, None) => size,
        };
        let mut transferred = 0;
        let mut buffer = [0; 64 * 1024];
        while limit != Some(transferred) {
            check_cancel(self.cancel)?;
            let chunk = limit.map_or(buffer.len(), |limit| {
                (limit - transferred).min(buffer.len() as u64) as usize
            });
            let read = self
                .stream
                .read(transferred, &mut buffer[..chunk], self.cancel)?;
            if read == 0 {
                return if self.size.is_some() {
                    Err(READ_FILE_CHANGED.into())
                } else {
                    Ok(transferred)
                };
            }
            consume(&buffer[..read])?;
            transferred += read as u64;
        }
        // Full transfers require EOF. A preview must stay within its prefix.
        if prefix.is_none()
            && self
                .stream
                .read(transferred, &mut buffer[..1], self.cancel)?
                != 0
        {
            return Err(READ_FILE_CHANGED.into());
        }
        Ok(transferred)
    }
}

fn with_regular_reader<T>(
    uri: &str,
    cancel: &gio::Cancellable,
    consume: impl FnOnce(&RegularReader<'_>) -> Result<T, String>,
) -> Result<T, String> {
    check_cancel(cancel)?;
    if profile_route::is_profile_uri(uri) {
        let stream = profile_route::Reader::open(uri, cancel, true)?;
        let result = consume(&RegularReader {
            stream: ReadInput::Profile(&stream),
            cancel,
            size: Some(stream.len()?),
        })?;
        stream.verify()?;
        stream.close()?;
        check_cancel(cancel)?;
        return Ok(result);
    }
    let source = gio::File::for_uri(uri);
    let attributes = format!(
        "{WITNESS_ATTRIBUTES},standard::is-symlink,{}",
        READ_VERSION_ATTRIBUTES.join(",")
    );
    let path_witness = || {
        ReadWitness::new(
            source
                .query_info(
                    &attributes,
                    gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                    Some(cancel),
                )
                .map_err(error_message)?,
        )
    };
    let before = path_witness()?;
    let stream = source.read(Some(cancel)).map_err(error_message)?;
    let handle_witness = || {
        ReadWitness::new(
            stream
                .query_info(&attributes, Some(cancel))
                .map_err(error_message)?,
        )
    };
    let transfer = (|| {
        // GVfs SFTP uses LSTAT for path queries and FSTAT for the open handle.
        // Compare both before consuming bytes and again around close.
        let opened = handle_witness()?;
        if !before.agrees(&opened) || path_witness()? != before {
            return Err(READ_FILE_CHANGED.into());
        }
        let result = consume(&RegularReader {
            stream: ReadInput::Desktop(&stream),
            cancel,
            size: opened.size.or(before.size),
        })?;
        if handle_witness()? != opened {
            return Err(READ_FILE_CHANGED.into());
        }
        Ok::<_, String>(result)
    })();
    let closed = stream.close(Some(cancel));
    let result = transfer?;
    closed.map_err(error_message)?;
    if path_witness()? != before {
        return Err(READ_FILE_CHANGED.into());
    }
    check_cancel(cancel)?;
    Ok(result)
}

pub(super) fn copy_source(
    uri: &str,
    writer: &mut RelayWriter,
    cancel: &gio::Cancellable,
) -> Result<(), String> {
    with_regular_reader(uri, cancel, |reader| {
        writer.begin(reader.size.ok_or("SFTP 未提供源文件大小，无法直接复制。")?)?;
        reader.transfer(None, |chunk| writer.write(chunk))?;
        Ok(())
    })
}

async fn worker<T: Send + 'static>(
    cancel: &gio::Cancellable,
    work: impl FnOnce(&gio::Cancellable) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let (send, receive) = oneshot::channel();
    let cancel = cancel.clone();
    std::thread::Builder::new()
        .name("jwm-files-sftp".into())
        .spawn(move || {
            let _ = send.send(work(&cancel));
        })
        .map_err(|error| error.to_string())?;
    receive.await.map_err(|error| error.to_string())?
}

fn check_cancel(cancel: &gio::Cancellable) -> Result<(), String> {
    cancel
        .set_error_if_cancelled()
        .map_err(|_| "已取消 SFTP 操作。".into())
}

fn write_upload(
    input: &mut dyn Input,
    length: u64,
    stream: &gio::FileOutputStream,
    cancel: &gio::Cancellable,
    progress: &Progress,
) -> Result<(), String> {
    let mut buffer = [0; 64 * 1024];
    let mut remaining = length;
    while remaining != 0 {
        check_cancel(cancel)?;
        let limit = remaining.min(buffer.len() as u64) as usize;
        let count = input.read(&mut buffer[..limit], cancel)?;
        if count == 0 || count > limit {
            return Err("源文件的实际字节数与预期不符。".into());
        }
        let (written, error) = stream
            .write_all(&buffer[..count], Some(cancel))
            .map_err(|error| error.to_string())?;
        progress.advance(written as u64);
        if let Some(error) = error {
            return Err(error.to_string());
        }
        if written != count {
            return Err("远程暂存文件写入不完整。".into());
        }
        remaining -= count as u64;
    }
    if input.read(&mut buffer[..1], cancel)? != 0 {
        return Err("源文件的实际字节数与预期不符。".into());
    }
    input.verify(cancel)
}

fn rejected_mutation(error: &glib::Error) -> bool {
    use gio::IOErrorEnum::*;
    matches!(
        error.kind::<gio::IOErrorEnum>(),
        Some(
            Exists
                | IsDirectory
                | WouldMerge
                | NotFound
                | NotDirectory
                | PermissionDenied
                | ReadOnly
                | NoSpace
                | NotSupported
                | NotMounted
                | InvalidFilename
                | FilenameTooLong
                | InvalidArgument
        )
    )
}

fn discard_upload(stage: &gio::File, error: String) -> String {
    match upload_control(|deadline| stage.delete(Some(deadline))) {
        Err(cleanup) if !cleanup.matches(gio::IOErrorEnum::NotFound) => {
            format!("{error} 无法清理远程暂存文件 {}。{cleanup}", stage.uri())
        }
        _ => error,
    }
}

fn upload_control<T>(
    request: impl FnOnce(&gio::Cancellable) -> Result<T, glib::Error>,
) -> Result<T, glib::Error> {
    let deadline = IoDeadline::new(UPLOAD_CONTROL_TIMEOUT)
        .map_err(|error| glib::Error::new(gio::IOErrorEnum::Failed, &error.to_string()))?;
    request(&deadline.cancel).map_err(|error| {
        if deadline.cancel.is_cancelled() && error.matches(gio::IOErrorEnum::Cancelled) {
            glib::Error::new(gio::IOErrorEnum::TimedOut, "等待 SFTP 服务器确认超时。")
        } else {
            error
        }
    })
}

fn upload_on_worker(
    source: &SelectedSource,
    destination_uri: &str,
    cancel: &gio::Cancellable,
    progress: &Progress,
) -> Result<(), String> {
    check_cancel(cancel)?;
    let mut source = Source::open(source)?;
    upload_input_on_worker(&mut source, destination_uri, cancel, progress)
}

fn upload_input_on_worker(
    input: &mut dyn Input,
    destination_uri: &str,
    cancel: &gio::Cancellable,
    progress: &Progress,
) -> Result<(), String> {
    if profile_route::is_profile_uri(destination_uri) {
        return Err("SSH 命令来源以只读方式打开。".into());
    }
    check_cancel(cancel)?;
    let length = input.length();
    progress.set_total(length);
    let destination = gio::File::for_uri(destination_uri);
    let parent = destination.parent().ok_or("上传目标必须是远程文件。")?;
    match destination.query_info(
        "standard::type",
        gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
        Some(cancel),
    ) {
        Ok(_) => return Err("目标名称已被占用，现有项目已保留。".into()),
        Err(error) if error.matches(gio::IOErrorEnum::NotFound) => {}
        Err(error) => return Err(error_message(error)),
    }
    let stage = parent.child(format!(".jwm-upload-{}", glib::uuid_string_random()));
    check_cancel(cancel)?;
    // Do not clean up until the server has confirmed exclusive creation.
    let stream =
        upload_control(|deadline| stage.create(gio::FileCreateFlags::PRIVATE, Some(deadline)))
            .map_err(|error| format!("无法创建远程暂存文件 {}。{error}", stage.uri()))?;
    progress.transferring();
    let transfer = write_upload(input, length, &stream, cancel, progress);
    let closed = upload_control(|deadline| stream.close(Some(deadline)));
    if !stream.is_closed() {
        // Avoid an implicit uncancellable close if starting the deadline failed.
        let abort = gio::Cancellable::new();
        abort.cancel();
        let _ = stream.close(Some(&abort));
    }
    let ready = transfer
        .and_then(|()| closed.map_err(|error| error.to_string()))
        .and_then(|()| check_cancel(cancel));
    if let Err(error) = ready {
        return Err(discard_upload(&stage, error));
    }

    // Once the native no-overwrite request is in flight, caller cancellation
    // must not discard the stage until the server returns a definite refusal.
    progress.confirming();
    progress.publication_possible(true);
    match upload_control(|deadline| {
        stage.move_(
            &destination,
            gio::FileCopyFlags::NO_FALLBACK_FOR_MOVE | gio::FileCopyFlags::NOFOLLOW_SYMLINKS,
            Some(deadline),
            None,
        )
    }) {
        Ok(()) => Ok(()),
        Err(error) if rejected_mutation(&error) => {
            progress.publication_possible(false);
            Err(discard_upload(&stage, error.to_string()))
        }
        Err(error) => Err(format!(
            "无法确认远程文件是否已发布，请刷新目录后核对。暂存地址为 {}。{error}",
            stage.uri()
        )),
    }
}

pub(super) async fn upload(
    source: &SelectedSource,
    destination_uri: &str,
    cancel: &gio::Cancellable,
    progress: &Progress,
) -> Result<(), String> {
    let (source, destination) = (source.clone(), destination_uri.to_owned());
    let progress = progress.clone();
    worker(cancel, move |cancel| {
        upload_on_worker(&source, &destination, cancel, &progress)
    })
    .await
}

pub(super) async fn upload_stream(
    mut input: Box<dyn Input>,
    destination_uri: &str,
    cancel: &gio::Cancellable,
    progress: &Progress,
) -> Result<(), String> {
    let destination = destination_uri.to_owned();
    let progress = progress.clone();
    worker(cancel, move |cancel| {
        upload_input_on_worker(input.as_mut(), &destination, cancel, &progress)
    })
    .await
}

pub(super) async fn make_directory(uri: &str, cancel: &gio::Cancellable) -> Result<(), String> {
    if profile_route::is_profile_uri(uri) {
        return Err("SSH 命令来源以只读方式打开。".into());
    }
    let uri = uri.to_owned();
    worker(cancel, move |cancel| {
        check_cancel(cancel)?;
        let directory = gio::File::for_uri(&uri);
        match directory.make_directory(gio::Cancellable::NONE) {
            Ok(()) => Ok(()),
            Err(error) if rejected_mutation(&error) => Err(error.to_string()),
            Err(error) => Err(format!(
                "无法确认远程文件夹是否已创建，请刷新目录后核对。{error}"
            )),
        }
    })
    .await
}

struct RenameWitness {
    file: gio::File,
    name: String,
    token: [u8; 32],
}

struct IoDeadline {
    cancel: gio::Cancellable,
    _stop: mpsc::Sender<()>,
}

impl IoDeadline {
    fn new(timeout: Duration) -> io::Result<Self> {
        let cancel = gio::Cancellable::new();
        let (stop, stopped) = mpsc::channel();
        let deadline = cancel.clone();
        std::thread::Builder::new()
            .name("jwm-files-sftp-deadline".into())
            .spawn(move || {
                if stopped.recv_timeout(timeout) == Err(mpsc::RecvTimeoutError::Timeout) {
                    deadline.cancel();
                }
            })?;
        Ok(Self {
            cancel,
            _stop: stop,
        })
    }
}

impl RenameWitness {
    fn create(parent: &gio::File) -> Result<Self, String> {
        let mut random = [0; 48];
        fs::File::open("/dev/urandom")
            .and_then(|mut entropy| entropy.read_exact(&mut random))
            .map_err(|error| format!("无法生成 SSH 目录验证标记。{error}"))?;
        let name = format!(".jwm-rename-{}", remote_rename::hex(&random[..16]));
        let witness = Self {
            file: parent.child(&name),
            name,
            token: random[16..].try_into().expect("32-byte witness token"),
        };
        // Wait for exclusive creation to finish before taking responsibility
        // for this name. An uncertain create is never followed by an unlink.
        let deadline = IoDeadline::new(WITNESS_TIMEOUT).map_err(|error| error.to_string())?;
        let cancel = Some(&deadline.cancel);
        let stream = witness
            .file
            .create(gio::FileCreateFlags::PRIVATE, cancel)
            .map_err(|error| {
                let operation = if deadline.cancel.is_cancelled() {
                    "创建 SSH 目录验证标记超时"
                } else {
                    "无法创建 SSH 目录验证标记"
                };
                format!("{operation} {}。{error}", witness.file.uri())
            })?;
        let write = stream.write_all(&witness.token, cancel);
        let close = stream.close(cancel);
        let timed_out = deadline.cancel.is_cancelled();
        drop(deadline);
        let written = match write {
            Ok((count, None)) if count == witness.token.len() => Ok(()),
            Ok((_, Some(error))) | Err(error) => Err(error.to_string()),
            Ok(_) => Err("SSH 目录验证标记写入不完整。".into()),
        };
        if let Err(error) = written.and_then(|()| close.map_err(|error| error.to_string())) {
            let error = if timed_out {
                format!("写入 SSH 目录验证标记超时。{error}")
            } else {
                error
            };
            return Err(match witness.cleanup_error() {
                Some(warning) => format!("{error} {warning}"),
                None => error,
            });
        }
        Ok(witness)
    }

    fn remove(&self, cancel: &gio::Cancellable) -> Result<(), glib::Error> {
        let info = self.file.query_info(
            WITNESS_ATTRIBUTES,
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            Some(cancel),
        )?;
        let changed = || glib::Error::new(gio::IOErrorEnum::InvalidData, "验证标记内容已变化。");
        if info.file_type() != gio::FileType::Regular || info.size() != self.token.len() as i64 {
            return Err(changed());
        }
        let input = self.file.read(Some(cancel))?;
        let mut observed = [0; 33];
        let read = input.read_all(&mut observed, Some(cancel));
        let close = input.close(Some(cancel));
        let (count, error) = read?;
        close?;
        if let Some(error) = error {
            return Err(error);
        }
        if count != self.token.len() || observed[..count] != self.token {
            return Err(changed());
        }
        self.file.delete(Some(cancel))
    }

    fn cleanup_error(&self) -> Option<String> {
        let error = match IoDeadline::new(WITNESS_TIMEOUT) {
            Ok(deadline) => match self.remove(&deadline.cancel) {
                Ok(()) => return None,
                Err(error) if error.matches(gio::IOErrorEnum::NotFound) => return None,
                Err(error) if deadline.cancel.is_cancelled() => format!("等待清理超时。{error}"),
                Err(error) => error.to_string(),
            },
            Err(error) => error.to_string(),
        };
        Some(format!(
            "无法清理 SSH 目录验证标记 {}。{error}",
            self.file.uri()
        ))
    }
}

fn ssh_command(server: &str, arguments: &[String; 5]) -> Result<Command, String> {
    // `server` comes from RemoteLocation, so user info is escaped, IPv6 is
    // bracketed, and an optional port has already been validated.
    let mut command = Command::new("ssh");
    command.args([
        "-T",
        "-oBatchMode=yes",
        "-oConnectTimeout=8",
        "-oClearAllForwardings=yes",
        "-oStdinNull=no",
    ]);
    let host_port = if let Some((user, host_port)) = server.split_once('@') {
        let bytes = glib::Uri::unescape_bytes(user, None).map_err(|error| error.to_string())?;
        let user = std::str::from_utf8(&bytes).map_err(|error| error.to_string())?;
        command.args(["-l", user]);
        host_port
    } else {
        server
    };
    let (host, port) = match host_port.strip_prefix('[') {
        Some(ip) => {
            let (host, suffix) = ip.split_once(']').ok_or("SSH 主机地址无效。")?;
            (host, suffix.strip_prefix(':'))
        }
        None => host_port
            .split_once(':')
            .map_or((host_port, None), |(host, port)| (host, Some(port))),
    };
    if let Some(port) = port {
        command.args(["-p", port]);
    }
    command
        .args(["--", host, "python3", "-I", "-"])
        .args(arguments);
    Ok(command)
}

struct RenameChild(Child);

impl Drop for RenameChild {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[derive(Default)]
struct SshReceipt {
    output: Vec<u8>,
    error: Vec<u8>,
    output_closed: bool,
}

fn read_ssh_reply(
    mut child: RenameChild,
    mut script: &[u8],
    cancel: &gio::Cancellable,
    receipt: &mut SshReceipt,
) -> Result<ExitStatus, String> {
    let mut input = child.0.stdin.take();
    let mut output = child.0.stdout.take().expect("SSH stdout pipe");
    let mut error = child.0.stderr.take().expect("SSH stderr pipe");
    let input_fd = input.as_ref().expect("SSH stdin pipe").as_raw_fd();
    // SAFETY: input_fd belongs to the live, private child stdin pipe.
    let flags = unsafe { libc::fcntl(input_fd, libc::F_GETFL) };
    if flags == -1
        || unsafe { libc::fcntl(input_fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1
    {
        return Err(io::Error::last_os_error().to_string());
    }
    let mut descriptors = [
        libc::pollfd {
            fd: output.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: error.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: input_fd,
            events: libc::POLLOUT,
            revents: 0,
        },
    ];
    let mut streams = [
        (
            &mut output as &mut dyn Read,
            &mut receipt.output,
            remote_rename::RECEIPT_LIMIT + 1,
        ),
        (
            &mut error as &mut dyn Read,
            &mut receipt.error,
            DIAGNOSTIC_LIMIT,
        ),
    ];
    let mut buffer = [0; 4096];
    let deadline = Instant::now() + RENAME_TIMEOUT;
    loop {
        if descriptors.iter().all(|descriptor| descriptor.fd < 0)
            && let Some(status) = child.0.try_wait().map_err(|error| error.to_string())?
        {
            return Ok(status);
        }
        check_cancel(cancel)?;
        if Instant::now() >= deadline {
            return Err("等待 SSH 重命名回执超时。".into());
        }
        // SAFETY: poll borrows the live pipe FDs (or -1) and all three records.
        if unsafe { libc::poll(descriptors.as_mut_ptr(), descriptors.len() as _, 50) } == -1 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.to_string());
        }
        for (index, (descriptor, (pipe, bytes, limit))) in
            descriptors.iter_mut().zip(&mut streams).enumerate()
        {
            if descriptor.revents == 0 {
                continue;
            }
            match pipe.read(&mut buffer) {
                Ok(0) => {
                    descriptor.fd = -1;
                    receipt.output_closed |= index == 0;
                }
                Ok(count) => bytes.extend_from_slice(&buffer[..count.min(*limit - bytes.len())]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.to_string()),
            }
        }
        let writer = &mut descriptors[2];
        if writer.revents & libc::POLLOUT != 0 {
            match input.as_mut().expect("active SSH stdin").write(script) {
                Ok(written) => script = &script[written..],
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) => {}
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => script = &[],
                Err(error) => return Err(error.to_string()),
            }
        }
        if script.is_empty()
            || writer.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0
        {
            input.take();
            writer.fd = -1;
        }
    }
}

fn run_rename(mut command: Command, witness: &RenameWitness, cancel: &gio::Cancellable) -> Outcome {
    let token = remote_rename::hex(&witness.token);
    let script = format!(
        "import sys\ncode = bytes.fromhex('{}')\nsys.argv.extend(['{}', '{token}'])\nexec(code)\n",
        remote_rename::hex(remote_rename::SCRIPT.as_bytes()),
        remote_rename::hex(witness.name.as_bytes()),
    );
    if let Err(error) = check_cancel(cancel) {
        return Outcome::Rejected(error);
    }
    let child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let child = match child {
        Ok(child) => RenameChild(child),
        Err(error) => return Outcome::Rejected(format!("无法启动 OpenSSH 客户端。{error}")),
    };
    let mut receipt = SshReceipt::default();
    let status = read_ssh_reply(child, script.as_bytes(), cancel, &mut receipt);
    let diagnostic = String::from_utf8_lossy(&receipt.error).replace(&token, "[目录验证标记]");
    let output = if receipt.output_closed {
        &receipt.output
    } else {
        &[][..]
    };
    if let Ok(status) = &status {
        if output == b"This service allows sftp connections only.\n" {
            return Outcome::Rejected(
                "此 SSH 服务器仅允许 SFTP。安全重命名需要 SSH 命令权限。".into(),
            );
        }
        if output.is_empty() && status.code() == Some(127) && diagnostic.contains("python3") {
            return Outcome::Rejected("安全重命名需要远程主机提供 Python 3。".into());
        }
        if output.is_empty()
            && status.code() == Some(255)
            && (diagnostic.contains("Permission denied (")
                || diagnostic.contains("Host key verification failed."))
        {
            return Outcome::Rejected(format!(
                "无法通过 OpenSSH 执行安全重命名。{}",
                diagnostic.trim()
            ));
        }
    }
    let diagnostic = status.err().or_else(|| {
        let diagnostic = diagnostic.trim();
        (!diagnostic.is_empty()).then(|| diagnostic.to_owned())
    });
    remote_rename::interpret(output, diagnostic)
}

fn rename_on_worker(
    source: &str,
    target: &str,
    expected: &RemoteEntry,
    cancel: &gio::Cancellable,
) -> Result<Outcome, String> {
    let parse = |uri: &str| match RemoteLocation::parse(uri) {
        Some(Ok(RemoteLocation::Sftp { server, path })) => Ok((server, path)),
        _ => Err("SFTP 重命名地址无效。"),
    };
    let (server, source_path) = parse(source)?;
    let (target_server, target_path) = parse(target)?;
    if server != target_server {
        return Err("只能在同一 SFTP 目录中重命名。".into());
    }
    let arguments = remote_rename::arguments(&source_path, &target_path, expected)?;
    let command = ssh_command(&server, &arguments)?;
    check_cancel(cancel)?;
    let source = gio::File::for_uri(
        &RemoteLocation::Sftp {
            server,
            path: source_path,
        }
        .uri(),
    );
    let parent = source.parent().ok_or("SFTP 重命名需要上级目录。")?;
    let observed = source
        .query_info(
            ATTRIBUTES,
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            Some(cancel),
        )
        .and_then(entry)
        .map_err(error_message)?;
    if observed.name != expected.name
        || observed.kind != expected.kind
        || expected
            .size
            .is_some_and(|size| observed.size != Some(size))
    {
        return Err("所选项目已变化，请刷新目录后重试。".into());
    }
    check_cancel(cancel)?;
    let witness = RenameWitness::create(&parent)?;
    let mut outcome = run_rename(command, &witness, cancel);
    if let Some(warning) = witness.cleanup_error() {
        match &mut outcome {
            Outcome::RenamedWithWarning(message)
            | Outcome::Rejected(message)
            | Outcome::Uncertain(message) => {
                message.push(' ');
                message.push_str(&warning);
            }
            Outcome::Renamed => outcome = Outcome::RenamedWithWarning(warning),
        }
    }
    Ok(outcome)
}

pub(super) async fn rename(
    source: &str,
    target: &str,
    expected: &RemoteEntry,
    cancel: &gio::Cancellable,
) -> Outcome {
    if profile_route::is_profile_uri(source) || profile_route::is_profile_uri(target) {
        return Outcome::Rejected("SSH 命令来源以只读方式打开。".into());
    }
    let (source, target, expected) = (source.to_owned(), target.to_owned(), expected.clone());
    worker(cancel, move |cancel| {
        Ok(rename_on_worker(&source, &target, &expected, cancel).unwrap_or_else(Outcome::Rejected))
    })
    .await
    .unwrap_or_else(Outcome::Uncertain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        ffi::OsStr,
        fs,
        os::unix::ffi::OsStrExt,
        path::{Path, PathBuf},
    };

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "jwm-files-sftp-test-{}",
                glib::uuid_string_random()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn sftp_listing_retries_only_the_bounded_unmount_window() {
        use std::cell::Cell;

        let cancel = gio::Cancellable::new();
        let ctx = glib::MainContext::new();
        let delays = [Duration::ZERO; SFTP_ENUMERATION_RETRY_DELAYS.len()];
        let attempts = Cell::new(0);
        let result = ctx.block_on(retry_not_mounted(&cancel, &delays, || {
            let count = attempts.get() + 1;
            attempts.set(count);
            std::future::ready(if count <= 2 {
                Err(glib::Error::new(gio::IOErrorEnum::NotMounted, "unmounting"))
            } else {
                Ok("fresh directory")
            })
        }));
        assert_eq!(result.unwrap(), "fresh directory");
        assert_eq!(attempts.get(), 3);

        attempts.set(0);
        let exhausted = ctx
            .block_on(retry_not_mounted(&cancel, &delays, || {
                attempts.set(attempts.get() + 1);
                std::future::ready(Err::<(), _>(glib::Error::new(
                    gio::IOErrorEnum::NotMounted,
                    "unmounting",
                )))
            }))
            .unwrap_err();
        assert!(exhausted.matches(gio::IOErrorEnum::NotMounted));
        assert_eq!(attempts.get(), delays.len() + 1);

        for kind in [
            gio::IOErrorEnum::PermissionDenied,
            gio::IOErrorEnum::HostUnreachable,
            gio::IOErrorEnum::Failed,
            gio::IOErrorEnum::Cancelled,
        ] {
            attempts.set(0);
            let error = ctx
                .block_on(retry_not_mounted(&cancel, &delays, || {
                    attempts.set(attempts.get() + 1);
                    std::future::ready(Err::<(), _>(glib::Error::new(kind, "no retry")))
                }))
                .unwrap_err();
            assert!(error.matches(kind));
            assert_eq!(attempts.get(), 1);
        }
    }

    #[test]
    fn sftp_listing_unmount_retry_does_not_restart_after_cancellation() {
        let cancel = gio::Cancellable::new();
        let cancel_from_timer = cancel.clone();
        let ctx = glib::MainContext::new();
        let attempts = std::cell::Cell::new(0);
        let error = ctx.block_on(async {
            glib::spawn_future_local(async move {
                glib::timeout_future(Duration::from_millis(5)).await;
                cancel_from_timer.cancel();
            });
            retry_not_mounted(&cancel, &[Duration::from_millis(40)], || {
                attempts.set(attempts.get() + 1);
                std::future::ready(Err::<(), _>(glib::Error::new(
                    gio::IOErrorEnum::NotMounted,
                    "unmounting",
                )))
            })
            .await
            .unwrap_err()
        });
        assert!(error.matches(gio::IOErrorEnum::Cancelled));
        assert_eq!(attempts.get(), 1);
    }

    #[test]
    fn ssh_rename_passes_exact_endpoint_and_literal_arguments() {
        let arguments = ["2f70", "6162", "2d2063ff0a", "f", "25"].map(str::to_owned);
        let command = ssh_command("alice%40realm@[::1]:2222", &arguments).unwrap();
        let args = command.get_args().collect::<Vec<_>>();
        assert_eq!(
            args[5..],
            [
                "-l",
                "alice@realm",
                "-p",
                "2222",
                "--",
                "::1",
                "python3",
                "-I",
                "-",
                "2f70",
                "6162",
                "2d2063ff0a",
                "f",
                "25"
            ]
        );
        let command = ssh_command("key-only-alias", &arguments).unwrap();
        assert_eq!(
            command.get_args().skip(5).collect::<Vec<_>>(),
            [
                "--",
                "key-only-alias",
                "python3",
                "-I",
                "-",
                "2f70",
                "6162",
                "2d2063ff0a",
                "f",
                "25"
            ]
        );
    }

    #[test]
    fn witness_cleanup_only_removes_the_owned_token() {
        let fixture = Fixture::new();
        let parent = gio::File::for_path(&fixture.0);
        let witness = RenameWitness::create(&parent).unwrap();
        let path = fixture.0.join(&witness.name);
        assert_eq!(fs::read(&path).unwrap(), witness.token);
        assert!(witness.cleanup_error().is_none());
        assert!(!path.exists());

        let witness = RenameWitness::create(&parent).unwrap();
        let path = fixture.0.join(&witness.name);
        let mut replacement = witness.token;
        replacement[0] ^= 0xff;
        fs::write(&path, replacement).unwrap();
        assert!(witness.cleanup_error().is_some());
        assert_eq!(fs::read(&path).unwrap(), replacement);
    }

    #[test]
    fn ssh_reply_is_cancellable_with_a_full_stdin_pipe() {
        let child = Command::new("sleep")
            .arg("5")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let cancel = gio::Cancellable::new();
        let request = cancel.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            request.cancel();
        });
        let mut receipt = SshReceipt::default();
        let now = Instant::now();
        let script = vec![b'x'; 1024 * 1024];
        let result = read_ssh_reply(RenameChild(child), &script, &cancel, &mut receipt);
        thread.join().unwrap();
        assert!(result.is_err());
        assert!(now.elapsed() < Duration::from_secs(3));
        assert!(receipt.output.is_empty());
    }

    #[test]
    fn entry_preserves_names_and_classifies_sizes() {
        let info = gio::FileInfo::new();
        let name = OsStr::from_bytes(b"report %\xff");
        info.set_name(Path::new(name));
        info.set_file_type(gio::FileType::Regular);
        info.set_size(240);
        let regular = entry(info.clone()).unwrap();
        assert_eq!(regular.name, name);
        assert!(regular.kind == RemoteEntryKind::File);
        assert_eq!(regular.size, Some(240));
        assert_eq!(regular.modified, None);

        info.set_file_type(gio::FileType::SymbolicLink);
        info.set_attribute_uint64("time::modified", 95);
        let link = entry(info.clone()).unwrap();
        assert!(link.kind == RemoteEntryKind::Symlink);
        assert_eq!(link.size, None);
        assert_eq!(link.modified, Some(UNIX_EPOCH + Duration::from_secs(95)));

        for bad in ["", ".", "..", "child/subchild", "child/", "/etc"] {
            info.set_name(Path::new(bad));
            assert!(entry(info.clone()).is_err(), "accepted {bad:?}");
        }
        assert!(entry(gio::FileInfo::new()).is_err());
    }

    #[test]
    fn sftp_modified_requires_seconds_and_uses_available_precision() {
        let info = gio::FileInfo::new();
        info.set_attribute_uint32("time::modified-usec", 246);
        assert_eq!(modified(&info), None);
        info.set_attribute_uint64("time::modified", 0);
        assert_eq!(
            modified(&info),
            Some(UNIX_EPOCH + Duration::from_micros(246))
        );
        info.set_attribute_uint32("time::modified-nsec", 42);
        assert_eq!(modified(&info), Some(UNIX_EPOCH + Duration::from_nanos(42)));
        info.set_attribute_uint32("time::modified-nsec", 1_000_000_000);
        assert_eq!(
            modified(&info),
            Some(UNIX_EPOCH + Duration::from_micros(246))
        );
        info.set_attribute_uint32("time::modified-usec", 1_000_000);
        assert_eq!(modified(&info), Some(UNIX_EPOCH));
        info.set_attribute_uint64("time::modified", u64::MAX);
        assert_eq!(modified(&info), None);
    }

    #[test]
    fn transfer_progress_counts_payload_and_refines_its_total() {
        let fixture = Fixture::new();
        let upload_path = fixture.0.join("local % source");
        let remote_path = fixture.0.join("remote % destination");
        let download_path = fixture.0.join("downloaded bytes");
        let uri = gio::File::for_path(&remote_path).uri();
        let bytes = (0..=255).collect::<Vec<u8>>().repeat(753);
        fs::write(&upload_path, &bytes).unwrap();
        let amount = bytes.len() as u64;
        let cancel = gio::Cancellable::new();

        let upload = Progress::new(None);
        let source = SelectedSource::new(upload_path);
        upload_on_worker(&source, uri.as_str(), &cancel, &upload).unwrap();
        assert_eq!(upload.snapshot(), (amount, Some(amount)));
        assert_eq!(fs::read(&remote_path).unwrap(), bytes);

        let download = Progress::new(Some(15));
        let target = Target::new(download_path.clone());
        download_on_worker(uri.as_str(), &target, &cancel, &download).unwrap();
        assert_eq!(download.snapshot(), (amount, Some(amount)));
        assert_eq!(fs::read(&download_path).unwrap(), bytes);

        let collision = Progress::new(None);
        assert!(download_on_worker(uri.as_str(), &target, &cancel, &collision).is_err());
        assert_eq!(collision.snapshot(), (0, Some(amount)));
        assert_eq!(fs::read(&download_path).unwrap(), bytes);
    }

    #[test]
    fn streaming_upload_publishes_only_exact_verified_bytes() {
        struct TestInput {
            bytes: io::Cursor<&'static [u8]>,
            announced: u64,
            trusted: bool,
        }

        impl Input for TestInput {
            fn length(&self) -> u64 {
                self.announced
            }

            fn read(
                &mut self,
                output: &mut [u8],
                _cancel: &gio::Cancellable,
            ) -> Result<usize, String> {
                self.bytes.read(output).map_err(|error| error.to_string())
            }

            fn verify(&mut self, _cancel: &gio::Cancellable) -> Result<(), String> {
                self.trusted
                    .then_some(())
                    .ok_or_else(|| "source failed to verify".into())
            }
        }

        let fixture = Fixture::new();
        let target = fixture.0.join("remote target");
        let uri = gio::File::for_path(&target).uri();
        let cancel = gio::Cancellable::new();
        let upload = |announced, trusted| {
            let mut input = TestInput {
                bytes: io::Cursor::new(b"abc"),
                announced,
                trusted,
            };
            upload_input_on_worker(&mut input, &uri, &cancel, &Progress::new(None))
        };
        for (announced, trusted) in [(2, true), (4, true), (3, false)] {
            assert!(upload(announced, trusted).is_err());
            assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 0);
        }

        let mut unconsumed = TestInput {
            bytes: io::Cursor::new(b"abc"),
            announced: 3,
            trusted: true,
        };
        std::os::unix::fs::symlink("missing", &target).unwrap();
        assert!(
            upload_input_on_worker(&mut unconsumed, &uri, &cancel, &Progress::new(None)).is_err()
        );
        assert_eq!(unconsumed.bytes.position(), 0);
        assert_eq!(fs::read_link(&target).unwrap(), Path::new("missing"));
        assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 1);
        fs::remove_file(&target).unwrap();

        upload(3, true).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"abc");
        assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 1);
    }

    #[test]
    fn preview_reads_a_bounded_regular_prefix_and_honors_cancellation() {
        let fixture = Fixture::new();
        let source = fixture.0.join(OsStr::from_bytes(b"-preview-\xff\n"));
        let bytes = (0..=255).collect::<Vec<u8>>().repeat(513);
        fs::write(&source, &bytes).unwrap();
        let link = fixture.0.join("link");
        std::os::unix::fs::symlink(&source, &link).unwrap();
        let uri = |path: &Path| gio::File::for_path(path).uri();
        let cancel = gio::Cancellable::new();
        let limit = 64 * 1024 + 1;

        glib::MainContext::new().block_on(async {
            assert_eq!(
                read_preview(&uri(&source), limit, &cancel).await.unwrap(),
                bytes[..limit]
            );
            assert_eq!(
                read_preview(&uri(&source), bytes.len() + 1, &cancel)
                    .await
                    .unwrap(),
                bytes
            );
            assert!(
                read_preview(&uri(&source), 0, &cancel)
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert!(
                read_preview(&uri(&source), PREVIEW_LIMIT + 1, &cancel)
                    .await
                    .is_err()
            );
            assert!(read_preview(&uri(&link), limit, &cancel).await.is_err());
            assert!(
                read_preview(&uri(&fixture.0), limit, &cancel)
                    .await
                    .is_err()
            );
            cancel.cancel();
            assert!(read_preview(&uri(&source), limit, &cancel).await.is_err());
        });
        assert_eq!(fs::read(&source).unwrap(), bytes);
        assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 2);

        let destination = fixture.0.join("bounded");
        let target = Target::new(destination.clone()).with_limit(bytes.len() as u64 - 1);
        let progress = Progress::new(None);
        assert!(
            download_on_worker(&uri(&source), &target, &gio::Cancellable::new(), &progress)
                .unwrap_err()
                .contains("大小上限")
        );
        assert_eq!(progress.snapshot(), (0, None));
        assert!(!destination.exists());
    }

    #[test]
    fn guarded_reader_rejects_a_rebound_path_after_a_prefix() {
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        let moved = fixture.0.join("moved");
        fs::write(&source, b"original").unwrap();
        let uri = gio::File::for_path(&source).uri();
        let cancel = gio::Cancellable::new();

        let result = with_regular_reader(&uri, &cancel, |reader| {
            let mut preview = Vec::new();
            reader.transfer(Some(3), |chunk| {
                preview.extend_from_slice(chunk);
                Ok(())
            })?;
            assert_eq!(preview, b"ori");
            fs::rename(&source, &moved).unwrap();
            fs::write(&source, b"replaced").unwrap();
            Ok(preview)
        });
        assert_eq!(result, Err(READ_FILE_CHANGED.into()));
        assert_eq!(fs::read(&moved).unwrap(), b"original");
    }

    #[test]
    fn reader_with_unknown_or_advisory_zero_size_observes_the_prefix_or_eof() {
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        fs::write(&source, b"bytes").unwrap();
        let file = gio::File::for_path(source);
        let cancel = gio::Cancellable::new();
        for size in [None, Some(0)] {
            for (prefix, expected) in [
                (Some(3), &b"byt"[..]),
                (Some(8), b"bytes"),
                (None, b"bytes"),
            ] {
                let stream = file.read(Some(&cancel)).unwrap();
                let reader = RegularReader {
                    stream: ReadInput::Desktop(&stream),
                    cancel: &cancel,
                    size,
                };
                let mut output = Vec::new();
                let length = reader
                    .with_unknown_zero_size()
                    .transfer(prefix, |chunk| {
                        output.extend_from_slice(chunk);
                        Ok(())
                    })
                    .unwrap();
                stream.close(Some(&cancel)).unwrap();
                assert_eq!(length, expected.len() as u64);
                assert_eq!(output, expected);
            }
        }

        let stream = file.read(Some(&cancel)).unwrap();
        let reader = RegularReader {
            stream: ReadInput::Desktop(&stream),
            cancel: &cancel,
            size: Some(0),
        };
        assert_eq!(
            reader.transfer(None, |_| unreachable!("exact zero-byte transfer")),
            Err(READ_FILE_CHANGED.into())
        );
        stream.close(Some(&cancel)).unwrap();
    }
}
