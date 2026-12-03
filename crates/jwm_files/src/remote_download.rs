//! Private staging and no-replace local publication shared by remote providers.

use gtk4::{gio, prelude::*};
use jwm_file_core::{
    Cancellation, CopyDestination, DurableCopyEvidence, FileIdentity, StagedRegularFile,
};
use std::{
    fs::File,
    path::{Path, PathBuf},
};

#[derive(Clone)]
pub(super) struct Target {
    path: PathBuf,
    parent: Option<FileIdentity>,
}

impl Target {
    pub(super) fn new(path: PathBuf) -> Self {
        Self { path, parent: None }
    }

    pub(super) fn observed(path: PathBuf, parent: FileIdentity) -> Self {
        Self {
            path,
            parent: Some(parent),
        }
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

pub(super) struct Stage(StagedRegularFile);

pub(super) fn staged_file(target: &Target) -> Result<(Stage, File), String> {
    let path = target.path();
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err("下载目标必须是本地文件路径".into());
    };
    let destination = CopyDestination {
        displayed_parent: parent,
        name,
    };
    let (stage, writer) = match target.parent {
        Some(expected) => StagedRegularFile::create_observed(destination, expected),
        None => StagedRegularFile::create(destination),
    }
    .map_err(|error| error.to_string())?;
    Ok((Stage(stage), writer))
}

impl Stage {
    pub(super) fn publish(self, file: &File, cancel: &gio::Cancellable) -> Result<(), String> {
        let cancellation = Cancellation::default();
        let handler = cancel.connect_cancelled({
            let cancellation = cancellation.clone();
            move |_| cancellation.cancel()
        });
        let result = self.0.publish(file, &cancellation);
        if let Some(handler) = handler {
            cancel.disconnect_cancelled(handler);
        }
        match result.map_err(|error| error.to_string())?.evidence {
            DurableCopyEvidence::Synced(_) => Ok(()),
            DurableCopyEvidence::PublishedUnconfirmed(error) => Err(format!(
                "文件已写入，无法确认持久保存状态，请检查目标文件夹：{error}"
            )),
            DurableCopyEvidence::PublicationUnconfirmed(error) => Err(format!(
                "无法确认下载文件是否已写入，请检查目标文件夹：{error}"
            )),
        }
    }
}
