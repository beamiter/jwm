//! Bounded Git index classification over authenticated SFTP metadata reads.

use super::verify_route;
use crate::{
    knowledge_ui::source_browser::tracked::parse_index, remote_location::RemoteLocation, remote_ssh,
};
use gtk4::{gio, prelude::*};
use jwm_file_core::Cancellation;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

const MAX_INDEX_BYTES: usize = 32 * 1024 * 1024;
const MAX_METADATA_BYTES: usize = 64 * 1024 * 1024;
const MAX_PATHS: usize = 160_000;
const MAX_REPOSITORIES: usize = 256;

#[derive(Clone, Default)]
pub(super) struct Classifier {
    repositories: BTreeMap<PathBuf, Option<BTreeSet<PathBuf>>>,
    checked: BTreeSet<PathBuf>,
    bytes: usize,
    paths: usize,
    pub(super) partial: bool,
}

impl Classifier {
    pub(super) async fn new(root: &RemoteLocation, cancel: &gio::Cancellable) -> Self {
        let mut classifier = Self::default();
        let mut ancestor = Some(root.clone());
        while let Some(directory) = ancestor {
            if classifier.inspect(&directory, cancel).await {
                break;
            }
            if cancel.is_cancelled() {
                break;
            }
            ancestor = directory.parent();
        }
        classifier
    }

    pub(super) async fn inspect(
        &mut self,
        directory: &RemoteLocation,
        cancel: &gio::Cancellable,
    ) -> bool {
        let path = path(directory);
        if !self.checked.insert(path.to_path_buf()) {
            return self.repositories.contains_key(path);
        }
        let Some(marker) = directory.child(std::ffi::OsStr::new(".git")) else {
            return false;
        };
        let uri = marker.uri();
        let operation = cancel.clone();
        let info = gio::spawn_blocking(move || {
            gio::File::for_uri(&uri)
                .query_info(
                    "standard::type,standard::is-symlink",
                    gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                    Some(&operation),
                )
                .map(|info| (info.file_type(), info.is_symlink()))
        })
        .await;
        let info = match info {
            Ok(result) => result,
            Err(_) => {
                self.partial = true;
                return false;
            }
        };
        let info = match info {
            Ok(info) => info,
            Err(error) if error.matches(gio::IOErrorEnum::NotFound) => return false,
            Err(_) => {
                self.partial = true;
                return false;
            }
        };
        if self.repositories.len() >= MAX_REPOSITORIES
            || self.bytes >= MAX_METADATA_BYTES
            || self.paths >= MAX_PATHS
        {
            self.partial = true;
            self.repositories.insert(path.to_path_buf(), None);
            return true;
        }
        let result = if info.0 == gio::FileType::Directory && !info.1 {
            self.read(&marker, cancel).await
        } else if info.0 == gio::FileType::Regular && !info.1 {
            self.read_gitfile(directory, &marker, cancel).await
        } else {
            Err("远程 Git 元数据需要普通目录或已验证工作树地址".to_owned())
        };
        let index = match result {
            Ok(bytes) => {
                self.bytes += bytes.len();
                let parsed = gio::spawn_blocking(move || {
                    [20, 32]
                        .into_iter()
                        .find_map(|hash| parse_index(&bytes, hash, &Cancellation::default()))
                })
                .await
                .ok()
                .flatten();
                if let Some(paths) = parsed {
                    self.paths += paths.len();
                    if self.paths <= MAX_PATHS {
                        Some(paths)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            Err(_) => None,
        };
        self.partial |= index.is_none();
        self.repositories.insert(path.to_path_buf(), index);
        true
    }

    async fn read_gitfile(
        &self,
        directory: &RemoteLocation,
        marker: &RemoteLocation,
        cancel: &gio::Cancellable,
    ) -> Result<Vec<u8>, String> {
        verify_route(directory, cancel).await?;
        let bytes = remote_ssh::read_document(&marker.uri(), 4096, cancel).await?;
        let value = std::str::from_utf8(&bytes).map_err(|_| "远程 Git 工作树地址编码无效")?;
        let raw = value
            .trim_end_matches(['\n', '\r'])
            .strip_prefix("gitdir: ")
            .ok_or("远程 Git 工作树地址无效")?;
        if raw.is_empty() || raw.contains(['\0', '\n', '\r']) {
            return Err("远程 Git 工作树地址无效".into());
        }
        let target = directory.resolve_path(raw).map_err(str::to_owned)?;
        verify_route(&target, cancel).await?;
        let reciprocal = target
            .child(std::ffi::OsStr::new("gitdir"))
            .ok_or("远程工作树反向地址无效")?;
        let reciprocal = remote_ssh::read_document(&reciprocal.uri(), 4096, cancel).await?;
        let reciprocal = std::str::from_utf8(&reciprocal)
            .map_err(|_| "远程工作树反向地址编码无效")?
            .trim_end_matches(['\r', '\n']);
        if target.resolve_path(reciprocal).ok().as_ref() != Some(marker) {
            return Err("远程 Git 工作树缺少有效反向地址".into());
        }
        let result = self.read(&target, cancel).await?;
        if remote_ssh::read_document(&marker.uri(), 4096, cancel).await? != bytes {
            return Err("远程 Git 工作树地址已改变".into());
        }
        Ok(result)
    }

    async fn read(
        &self,
        git: &RemoteLocation,
        cancel: &gio::Cancellable,
    ) -> Result<Vec<u8>, String> {
        verify_route(git, cancel).await?;
        let target = git
            .child(std::ffi::OsStr::new("index"))
            .ok_or("Git 索引路径无效")?;
        let bytes = remote_ssh::read_document(
            &target.uri(),
            MAX_INDEX_BYTES.min(MAX_METADATA_BYTES - self.bytes),
            cancel,
        )
        .await?;
        verify_route(git, cancel).await?;
        Ok(bytes)
    }

    pub(super) fn contains(&self, target: &RemoteLocation) -> bool {
        for ancestor in path(target).parent().into_iter().flat_map(Path::ancestors) {
            if let Some(index) = self.repositories.get(ancestor) {
                return index.as_ref().is_some_and(|index| {
                    path(target)
                        .strip_prefix(ancestor)
                        .is_ok_and(|relative| index.contains(relative))
                });
            }
        }
        false
    }
}

pub(super) fn path(location: &RemoteLocation) -> &Path {
    match location {
        RemoteLocation::Sftp { path, .. } => path,
        RemoteLocation::Docker(docker) => &docker.path,
    }
}
