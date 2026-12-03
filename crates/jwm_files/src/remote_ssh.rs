//! SFTP listings through the desktop's GIO backend.

use crate::{
    remote_download,
    remote_location::{RemoteEntry, RemoteEntryKind},
};
use futures_channel::oneshot;
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    io::Write,
    path::{Component, Path},
};

const ATTRIBUTES: &str = "standard::name,standard::type,standard::size";
const BATCH_SIZE: i32 = 128;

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

fn download_on_worker(
    uri: &str,
    destination: &Path,
    cancel: &gio::Cancellable,
) -> Result<(), String> {
    let source = gio::File::for_uri(uri);
    let info = source
        .query_info(
            "standard::type",
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            Some(cancel),
        )
        .map_err(error_message)?;
    if info.file_type() != gio::FileType::Regular {
        return Err("只能下载普通文件。".into());
    }
    let (stage, mut file) = remote_download::staged_file(destination)?;
    let stream = source.read(Some(cancel)).map_err(error_message)?;
    let transfer = (|| {
        let mut buffer = [0; 64 * 1024];
        loop {
            let count = stream
                .read(&mut buffer, Some(cancel))
                .map_err(error_message)?;
            if count == 0 {
                return Ok::<(), String>(());
            }
            file.write_all(&buffer[..count])
                .map_err(|error| error.to_string())?;
        }
    })();
    let closed = stream.close(Some(cancel));
    transfer?;
    closed.map_err(error_message)?;
    stage.publish(&file, cancel)
}

pub(super) async fn download(
    uri: &str,
    destination: &Path,
    cancel: &gio::Cancellable,
) -> Result<(), String> {
    let (send, receive) = oneshot::channel();
    let (uri, destination, cancel) = (uri.to_owned(), destination.to_owned(), cancel.clone());
    std::thread::Builder::new()
        .name("jwm-files-sftp".into())
        .spawn(move || {
            let _ = send.send(download_on_worker(&uri, &destination, &cancel));
        })
        .map_err(|error| error.to_string())?;
    receive.await.map_err(|error| error.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::Path};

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
}
