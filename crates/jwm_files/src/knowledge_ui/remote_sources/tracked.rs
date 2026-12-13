//! Bounded Git index classification over authenticated SFTP metadata reads.

use super::verify_route;
use crate::{
    knowledge_ui::source_browser::tracked::parse_index,
    remote_location::{RemoteEntryKind, RemoteLocation},
    remote_ssh,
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
const MAX_ANCESTORS: usize = 128;

#[derive(Clone, Default)]
pub(super) struct Classifier {
    repositories: BTreeMap<PathBuf, Option<BTreeSet<PathBuf>>>,
    checked: BTreeSet<PathBuf>,
    bytes: usize,
    paths: usize,
    pub(super) partial: bool,
    scope: Option<RemoteLocation>,
}

impl Classifier {
    pub(super) async fn new(root: &RemoteLocation, cancel: &gio::Cancellable) -> Self {
        let mut classifier = Self::default();
        if crate::profile_route::alias(root).is_some() {
            classifier.scope = Some(root.clone());
            let root_uri = root.uri();
            for (count, ancestor) in path(root).ancestors().enumerate() {
                if cancel.is_cancelled() {
                    break;
                }
                if count >= MAX_ANCESTORS {
                    classifier.partial = true;
                    break;
                }
                classifier.checked.insert(ancestor.to_path_buf());
                match crate::profile_route::git_index_for_ancestor(&root_uri, ancestor, cancel)
                    .await
                {
                    Ok(None) => continue,
                    result => {
                        // The index is relative to this repository ancestor,
                        // never relative to the narrower approved source root.
                        classifier
                            .record(
                                ancestor.to_path_buf(),
                                result.and_then(|value| {
                                    value.ok_or_else(|| "missing Git index".into())
                                }),
                            )
                            .await;
                        break;
                    }
                }
            }
            return classifier;
        }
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
        if self
            .scope
            .as_ref()
            .is_some_and(|scope| !super::within(scope, directory))
        {
            return false;
        }
        let path = path(directory);
        if !self.checked.insert(path.to_path_buf()) {
            return self.repositories.contains_key(path);
        }
        let Some(marker) = directory.child(std::ffi::OsStr::new(".git")) else {
            return false;
        };
        let kind = match remote_ssh::nofollow_kind(&marker.uri(), cancel).await {
            Ok(Some(kind)) => kind,
            Ok(None) => return false,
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
        let result = if kind == RemoteEntryKind::Directory {
            self.read(&marker, cancel).await
        } else if kind == RemoteEntryKind::File {
            self.read_gitfile(directory, &marker, cancel).await
        } else {
            Err("远程 Git 元数据需要普通目录或已验证工作树地址".to_owned())
        };
        self.record(path.to_path_buf(), result).await;
        true
    }

    async fn record(&mut self, repository: PathBuf, result: Result<Vec<u8>, String>) {
        let index = match result {
            Ok(bytes)
                if bytes.len()
                    <= MAX_INDEX_BYTES.min(MAX_METADATA_BYTES.saturating_sub(self.bytes)) =>
            {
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
                    (self.paths <= MAX_PATHS).then_some(paths)
                } else {
                    None
                }
            }
            _ => None,
        };
        self.partial |= index.is_none();
        self.repositories.insert(repository, index);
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
        if self
            .scope
            .as_ref()
            .is_some_and(|scope| !super::within(scope, target))
        {
            return false;
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use gtk4::glib;
    use std::{fs, process::Command};
    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn git(root: &Path, args: &[&str]) {
        let result = Command::new("/usr/bin/git")
            .arg("-C")
            .arg(root)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    fn location(path: &Path) -> RemoteLocation {
        RemoteLocation::parse(&format!("sftp://test.example{}", path.display()))
            .unwrap()
            .unwrap()
    }
    #[test]
    fn ancestor_index_uses_repository_relative_names_within_profile_scope() {
        let root = std::env::temp_dir().join(format!(
            "jwm-profile-tracked-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        fs::create_dir_all(root.join("outputs/nested")).unwrap();
        let _fixture = Fixture(root.clone());
        fs::write(root.join("outputs/tracked.md"), "tracked").unwrap();
        fs::write(root.join("outputs/generated.md"), "untracked").unwrap();
        fs::write(root.join("outside.md"), "outside").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "--", "outputs/tracked.md", "outside.md"]);
        let bytes = fs::read(root.join(".git/index")).unwrap();
        let mut classifier = Classifier {
            scope: Some(location(&root.join("outputs"))),
            ..Classifier::default()
        };
        glib::MainContext::new().block_on(classifier.record(root.clone(), Ok(bytes)));
        assert!(!classifier.partial);
        assert!(classifier.contains(&location(&root.join("outputs/tracked.md"))));
        assert!(!classifier.contains(&location(&root.join("outputs/generated.md"))));
        assert!(!classifier.contains(&location(&root.join("outside.md"))));
        let foreign = RemoteLocation::parse(&format!(
            "sftp://other.example{}",
            root.join("outputs/tracked.md").display()
        ))
        .unwrap()
        .unwrap();
        assert!(!classifier.contains(&foreign));
        classifier.repositories.insert(root.join("outputs"), None);
        classifier.partial = true;
        assert!(
            !classifier.contains(&location(&root.join("outputs/tracked.md"))),
            "unknown closer repository must override ancestor index"
        );
    }
    #[test]
    fn malformed_ancestor_index_is_partial_without_parent_fallback() {
        let root = PathBuf::from("/repo");
        let mut classifier = Classifier {
            scope: Some(location(&root.join("outputs"))),
            ..Classifier::default()
        };
        glib::MainContext::new()
            .block_on(classifier.record(root.clone(), Ok(b"bad index".to_vec())));
        assert!(classifier.partial);
        assert_eq!(classifier.repositories.get(&root), Some(&None));
        assert!(!classifier.contains(&location(&root.join("outputs/tracked.md"))));
    }
}
