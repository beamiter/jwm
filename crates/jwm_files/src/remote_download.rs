//! Private staging and no-replace local publication shared by remote providers.

use crate::{remote_location::RemoteLocation, remote_transfer::Progress};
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
    limit: Option<u64>,
}

impl Target {
    pub(super) fn new(path: PathBuf) -> Self {
        Self {
            path,
            parent: None,
            limit: None,
        }
    }

    pub(super) fn observed(path: PathBuf, parent: FileIdentity) -> Self {
        Self {
            parent: Some(parent),
            ..Self::new(path)
        }
    }

    pub(super) fn with_limit(mut self, limit: u64) -> Self {
        self.limit = Some(limit);
        self
    }

    pub(super) fn check_length(&self, bytes: u64) -> Result<(), String> {
        if self.limit.is_some_and(|limit| bytes > limit) {
            return Err("文件超出直接打开的大小上限，请使用下载。".into());
        }
        Ok(())
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

pub(super) async fn download(
    source: &RemoteLocation,
    target: &Target,
    cancel: &gio::Cancellable,
    progress: &Progress,
) -> Result<(), String> {
    match source {
        RemoteLocation::Sftp { .. } => {
            crate::remote_ssh::download(&source.uri(), target, cancel, progress).await
        }
        RemoteLocation::Docker(location) => {
            crate::remote_docker::download(location, target, cancel, progress).await
        }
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
    pub(super) fn publish(
        self,
        file: &File,
        cancel: &gio::Cancellable,
        progress: &Progress,
    ) -> Result<(), String> {
        let cancellation = Cancellation::default();
        let handler = cancel.connect_cancelled({
            let cancellation = cancellation.clone();
            move |_| cancellation.cancel()
        });
        progress.confirming();
        progress.publication_possible(true);
        let result = self.0.publish(file, &cancellation);
        if let Some(handler) = handler {
            cancel.disconnect_cancelled(handler);
        }
        match result.map(|receipt| receipt.evidence) {
            Ok(DurableCopyEvidence::Synced(_)) => Ok(()),
            Ok(DurableCopyEvidence::PublishedUnconfirmed(error)) => Err(format!(
                "文件已写入，无法确认持久保存状态，请检查目标文件夹：{error}"
            )),
            Ok(DurableCopyEvidence::PublicationUnconfirmed(error)) => Err(format!(
                "无法确认下载文件是否已写入，请检查目标文件夹：{error}"
            )),
            Err(error) => {
                progress.publication_possible(false);
                Err(error.to_string())
            }
        }
    }
}
