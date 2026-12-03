//! SFTP access through the desktop's GIO backend.

use crate::{
    remote_download::{self, Target},
    remote_location::{RemoteEntry, RemoteEntryKind},
    remote_transfer::Progress,
    remote_upload::{SelectedSource, Source},
};
use futures_channel::oneshot;
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    io::{Read, Write},
    path::Component,
    time::Duration,
};

const ATTRIBUTES: &str = "standard::name,standard::type,standard::size";
const BATCH_SIZE: i32 = 128;
const PREVIEW_LIMIT: usize = jwm_file_core::IMAGE_PREVIEW_BYTE_LIMIT + 1;
const PREVIEW_TIMEOUT: Duration = Duration::from_secs(30);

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
    Ok(RemoteEntry { name, kind, size })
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

pub(super) async fn list(
    uri: &str,
    parent: &gtk::ApplicationWindow,
    cancel: &gio::Cancellable,
) -> Result<Vec<RemoteEntry>, String> {
    let file = gio::File::for_uri(uri);
    let enumerator = match enumerate(&file, cancel).await {
        Err(error) if error.matches(gio::IOErrorEnum::NotMounted) => {
            mount(&file, parent, cancel).await.map_err(error_message)?;
            enumerate(&file, cancel).await.map_err(error_message)?
        }
        result => result.map_err(error_message)?,
    };
    let result = read_entries(&enumerator, cancel).await;
    // Release the enumerator on both success and cancellation, independently
    // of the listing request's cancellation token.
    enumerator.close_async(glib::Priority::DEFAULT, gio::Cancellable::NONE, |_| {});
    result.map_err(error_message)
}

fn read_preview_on_worker(
    uri: &str,
    byte_limit: usize,
    cancel: &gio::Cancellable,
) -> Result<Vec<u8>, String> {
    check_cancel(cancel)?;
    let source = gio::File::for_uri(uri);
    let info = source
        .query_info(
            "standard::type",
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            Some(cancel),
        )
        .map_err(error_message)?;
    if info.file_type() != gio::FileType::Regular {
        return Err("只能预览普通文件。".into());
    }

    let stream = source.read(Some(cancel)).map_err(error_message)?;
    let result = (|| {
        let mut bytes = Vec::new();
        let mut buffer = [0; 64 * 1024];
        while bytes.len() < byte_limit {
            let count = (byte_limit - bytes.len()).min(buffer.len());
            let read = stream
                .read(&mut buffer[..count], Some(cancel))
                .map_err(error_message)?;
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..read]);
        }
        Ok::<_, String>(bytes)
    })();
    let closed = stream.close(Some(cancel));
    let bytes = result?;
    closed.map_err(error_message)?;
    check_cancel(cancel)?;
    Ok(bytes)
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
    let cancellable = gio::Cancellable::new();
    let request = PreviewRequest {
        caller: cancel,
        handler: cancel.connect_cancelled({
            let cancellable = cancellable.clone();
            move |_| cancellable.cancel()
        }),
        cancellable,
    };
    let uri = uri.to_owned();
    glib::future_with_timeout(
        PREVIEW_TIMEOUT,
        worker(&request.cancellable, move |cancel| {
            read_preview_on_worker(&uri, byte_limit, cancel)
        }),
    )
    .await
    .map_err(|_| "读取 SFTP 预览超时。".to_owned())?
}

fn download_on_worker(
    uri: &str,
    destination: &Target,
    cancel: &gio::Cancellable,
    progress: &Progress,
) -> Result<(), String> {
    let source = gio::File::for_uri(uri);
    let info = source
        .query_info(
            "standard::type,standard::size",
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            Some(cancel),
        )
        .map_err(error_message)?;
    if info.file_type() != gio::FileType::Regular {
        return Err("只能下载普通文件。".into());
    }
    if info.has_attribute("standard::size")
        && let Ok(size) = u64::try_from(info.size())
    {
        progress.set_total(size);
    }
    let (stage, mut file) = remote_download::staged_file(destination)?;
    let stream = source.read(Some(cancel)).map_err(error_message)?;
    let transfer = (|| {
        let mut buffer = [0; 64 * 1024];
        let mut transferred = 0u64;
        loop {
            let count = stream
                .read(&mut buffer, Some(cancel))
                .map_err(error_message)?;
            if count == 0 {
                return Ok::<u64, String>(transferred);
            }
            file.write_all(&buffer[..count])
                .map_err(|error| error.to_string())?;
            transferred += count as u64;
            progress.advance(count as u64);
        }
    })();
    let closed = stream.close(Some(cancel));
    let transferred = transfer?;
    closed.map_err(error_message)?;
    progress.set_total(transferred);
    stage.publish(&file, cancel)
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
    source: &mut Source,
    stream: &gio::FileOutputStream,
    cancel: &gio::Cancellable,
    progress: &Progress,
) -> Result<(), String> {
    let mut buffer = [0; 64 * 1024];
    let mut remaining = source.length();
    while remaining != 0 {
        check_cancel(cancel)?;
        let limit = remaining.min(buffer.len() as u64) as usize;
        let count = match source.input.read(&mut buffer[..limit]) {
            Ok(0) => return Err("上传期间本地文件已变化。".into()),
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.to_string()),
        };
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
    source.verify()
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
    match stage.delete(gio::Cancellable::NONE) {
        Err(cleanup) if !cleanup.matches(gio::IOErrorEnum::NotFound) => {
            format!("{error} 无法清理远程暂存文件 {}。{cleanup}", stage.uri())
        }
        _ => error,
    }
}

fn upload_on_worker(
    source: &SelectedSource,
    destination_uri: &str,
    cancel: &gio::Cancellable,
    progress: &Progress,
) -> Result<(), String> {
    check_cancel(cancel)?;
    let mut source = Source::open(source)?;
    progress.set_total(source.length());
    let destination = gio::File::for_uri(destination_uri);
    let parent = destination.parent().ok_or("上传目标必须是远程文件。")?;
    let stage = parent.child(format!(".jwm-upload-{}", glib::uuid_string_random()));
    check_cancel(cancel)?;
    // Once the server confirms exclusive creation, we can clean up on failure.
    // Keep the operation uncancellable until the creation outcome is known.
    let stream = stage
        .create(gio::FileCreateFlags::PRIVATE, gio::Cancellable::NONE)
        .map_err(|error| format!("无法创建远程暂存文件 {}。{error}", stage.uri()))?;
    let transfer = write_upload(&mut source, &stream, cancel, progress);
    let closed = stream.close(gio::Cancellable::NONE);
    let ready = transfer
        .and_then(|()| closed.map_err(|error| error.to_string()))
        .and_then(|()| check_cancel(cancel));
    if let Err(error) = ready {
        return Err(discard_upload(&stage, error));
    }

    // Only the backend's native no-overwrite move may publish the completed
    // file. After that request is in flight we wait for the server's verdict.
    match stage.move_(
        &destination,
        gio::FileCopyFlags::NO_FALLBACK_FOR_MOVE | gio::FileCopyFlags::NOFOLLOW_SYMLINKS,
        gio::Cancellable::NONE,
        None,
    ) {
        Ok(()) => Ok(()),
        Err(error) if rejected_mutation(&error) => Err(discard_upload(&stage, error.to_string())),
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

pub(super) async fn make_directory(uri: &str, cancel: &gio::Cancellable) -> Result<(), String> {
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

        info.set_file_type(gio::FileType::SymbolicLink);
        let link = entry(info.clone()).unwrap();
        assert!(link.kind == RemoteEntryKind::Symlink);
        assert_eq!(link.size, None);

        for bad in ["", ".", "..", "child/subchild", "child/", "/etc"] {
            info.set_name(Path::new(bad));
            assert!(entry(info.clone()).is_err(), "accepted {bad:?}");
        }
        assert!(entry(gio::FileInfo::new()).is_err());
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
    }
}
