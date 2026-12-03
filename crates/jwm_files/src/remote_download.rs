//! Private staging and no-replace local publication shared by remote providers.

use gtk4::{gio, glib, prelude::*};
use jwm_file_core::{Cancellation, CopyDestination, CopySource, DirectoryHandle, FileIdentity};
use std::{
    ffi::OsString,
    fs::{self, File},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

pub(super) struct Stage {
    path: PathBuf,
    destination: DirectoryHandle,
    parent: PathBuf,
    name: OsString,
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub(super) fn staged_file(destination: &Path) -> Result<(Stage, File), String> {
    let (Some(parent), Some(name)) = (destination.parent(), destination.file_name()) else {
        return Err("下载目标必须是本地文件路径".into());
    };
    if !destination.is_absolute() {
        return Err("下载目标必须是本地文件路径".into());
    }
    let directory = DirectoryHandle::open(parent).map_err(|error| error.to_string())?;
    let (fd, path) = glib::file_open_tmp(Some("jwm-files-download-XXXXXX"))
        .map_err(|error| error.to_string())?;
    let stage = Stage {
        path,
        destination: directory,
        parent: parent.to_owned(),
        name: name.to_owned(),
    };
    Ok((stage, File::from(fd)))
}

impl Stage {
    pub(super) fn publish(self, file: &File, cancel: &gio::Cancellable) -> Result<(), String> {
        let metadata = file.metadata().map_err(|error| error.to_string())?;
        let (Some(source_parent), Some(source_name)) = (self.path.parent(), self.path.file_name())
        else {
            return Err("无法定位下载暂存文件".into());
        };
        let source_directory =
            DirectoryHandle::open(source_parent).map_err(|error| error.to_string())?;
        let source = CopySource {
            parent: &source_directory,
            displayed_parent: source_parent,
            name: source_name,
            expected_file: FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            },
        };
        let cancellation = Cancellation::default();
        let handler = cancel.connect_cancelled({
            let cancellation = cancellation.clone();
            move |_| cancellation.cancel()
        });
        let result = self.destination.copy_regular_no_replace(
            source,
            CopyDestination {
                displayed_parent: &self.parent,
                name: &self.name,
            },
            &cancellation,
        );
        if let Some(handler) = handler {
            cancel.disconnect_cancelled(handler);
        }
        result.map(|_| ()).map_err(|error| error.to_string())
    }
}
