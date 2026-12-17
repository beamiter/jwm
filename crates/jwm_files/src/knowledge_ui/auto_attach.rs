//! Automatically attach the active Files directory when entering Knowledge mode.

use super::{
    Catalog, error_text, read_catalog, source_browser::catalog::is_generated_dir, unified_sources,
};
use crate::remote_location::RemoteLocation;
use jwm_knowledge::{
    local_source,
    store::{CollectionId, IndexRefreshJob, ReadingState, Root, SpaceId, Store, StoreError},
};
use std::{
    os::unix::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
};

pub(super) const DEFAULT_SPACE_NAME: &str = "默认空间";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum SyncedLocation {
    Local(PathBuf),
    Sftp(String),
    Docker,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum CurrentTarget {
    Local(PathBuf),
    Sftp {
        server: String,
        path: PathBuf,
        uri: String,
    },
    Docker,
}

impl CurrentTarget {
    pub(super) fn from_tab(path: &Path, remote: Option<&RemoteLocation>) -> Self {
        match remote {
            Some(location @ RemoteLocation::Sftp { server, path }) => Self::Sftp {
                server: server.clone(),
                path: path.clone(),
                uri: location.uri(),
            },
            Some(RemoteLocation::Docker(_)) => Self::Docker,
            None => Self::Local(path.to_path_buf()),
        }
    }

    pub(super) fn synced_location(&self) -> SyncedLocation {
        match self {
            Self::Local(path) => SyncedLocation::Local(path.clone()),
            Self::Sftp { uri, .. } => SyncedLocation::Sftp(uri.clone()),
            Self::Docker => SyncedLocation::Docker,
        }
    }
}

pub(super) struct AutoAttachOutcome {
    pub(super) space: SpaceId,
    pub(super) collection: Option<CollectionId>,
    pub(super) root: Option<PathBuf>,
    pub(super) folder: Option<PathBuf>,
    pub(super) location: unified_sources::Location,
    pub(super) ssh_folder: Option<PathBuf>,
    pub(super) catalog: Catalog,
    pub(super) jobs: Vec<IndexRefreshJob>,
    pub(super) created_space: bool,
    pub(super) attached_new: bool,
    pub(super) notice: Option<String>,
    pub(super) synced: SyncedLocation,
}

impl AutoAttachOutcome {
    pub(super) fn status_message(&self) -> Option<String> {
        if let Some(notice) = &self.notice {
            return Some(notice.clone());
        }
        if !self.attached_new {
            return None;
        }
        let remote = matches!(self.location, unified_sources::Location::Sftp(_));
        Some(match (self.created_space, remote) {
            (true, false) => "已创建默认知识空间并将当前目录加入知识库。".to_owned(),
            (false, false) => "已将当前目录加入知识库。".to_owned(),
            (true, true) => "已创建默认知识空间并将当前远程目录加入知识库。".to_owned(),
            (false, true) => "已将当前远程目录加入知识库。".to_owned(),
        })
    }
}

struct SelectedSpace {
    spaces: Vec<(SpaceId, String)>,
    target: SpaceId,
    created: bool,
}

pub(super) fn attach_and_read_local(
    store: &mut Store,
    state_space: Option<SpaceId>,
    state_collection: Option<CollectionId>,
    inbox: bool,
    path: &Path,
) -> Result<AutoAttachOutcome, String> {
    let SelectedSpace {
        spaces,
        target: target_space,
        created: created_space,
    } = select_or_create_space_for_local(store, state_space, path)?;
    let mut attached_new = false;
    let mut focus_root = None;
    let mut focus_folder = None;
    let mut notice = None;

    match local_source::root_identity(path) {
        Ok(identity) => {
            let existing_roots = store.roots(target_space).map_err(error_text)?;
            if let Some(existing) = existing_roots.iter().find(|root| root.path == path) {
                if existing.identity == identity.key_bytes() {
                    if existing_roots.len() > 1 {
                        focus_root = Some(path.to_path_buf());
                    }
                } else {
                    match store.allow_root(target_space, path, &identity.key_bytes()) {
                        Ok(()) => {
                            queue_refresh(store, target_space, path);
                            attached_new = true;
                            focus_root = Some(path.to_path_buf());
                        }
                        Err(error) => notice = Some(local_attach_notice(&error)),
                    }
                }
            } else if let Some(ancestor) = deepest_reusable_local_ancestor(&existing_roots, path) {
                if existing_roots.len() > 1 {
                    focus_root = Some(ancestor.path.clone());
                }
                focus_folder = Some(path.to_path_buf());
            } else {
                match store.allow_root(target_space, path, &identity.key_bytes()) {
                    Ok(()) => {
                        queue_refresh(store, target_space, path);
                        attached_new = true;
                        focus_root = Some(path.to_path_buf());
                    }
                    Err(error) => notice = Some(local_attach_notice(&error)),
                }
            }
        }
        Err(_) => {
            notice = Some("当前目录不可读或包含符号链接，未能自动加入知识库。".to_owned());
        }
    }

    let (collection, root, mut catalog) = read_catalog(
        store,
        spaces,
        Some(target_space),
        state_collection,
        focus_root,
    )?;
    if inbox {
        catalog
            .documents
            .retain(|doc| doc.state == ReadingState::Inbox);
    }
    let jobs = store
        .pending_index_refreshes(target_space)
        .map_err(error_text)?;

    Ok(AutoAttachOutcome {
        space: target_space,
        collection,
        root,
        folder: focus_folder,
        location: unified_sources::Location::Local,
        ssh_folder: None,
        catalog,
        jobs,
        created_space,
        attached_new,
        notice,
        synced: SyncedLocation::Local(path.to_path_buf()),
    })
}

pub(super) fn attach_and_read_sftp(
    store: &mut Store,
    state_space: Option<SpaceId>,
    state_collection: Option<CollectionId>,
    inbox: bool,
    server: &str,
    path: &Path,
    uri: &str,
) -> Result<AutoAttachOutcome, String> {
    let SelectedSpace {
        spaces,
        target: target_space,
        created: created_space,
    } = select_or_create_space_for_sftp(store, state_space, server, path, uri)?;
    let existing = store.remote_sources(target_space).map_err(error_text)?;
    let mut attached_new = false;
    let mut location = unified_sources::Location::Local;
    let mut ssh_folder = None;
    let mut notice = None;

    if existing.iter().any(|saved| saved == uri) {
        location = unified_sources::Location::Sftp(uri.to_owned());
    } else if let Some((root_uri, relative)) = deepest_sftp_ancestor(&existing, server, path) {
        location = unified_sources::Location::Sftp(root_uri);
        ssh_folder = relative;
    } else {
        match store.add_remote_source(target_space, uri) {
            Ok(()) => {
                attached_new = true;
                location = unified_sources::Location::Sftp(uri.to_owned());
            }
            Err(error) => notice = Some(remote_attach_notice(&error)),
        }
    }

    let (collection, root, mut catalog) =
        read_catalog(store, spaces, Some(target_space), state_collection, None)?;
    if inbox {
        catalog
            .documents
            .retain(|doc| doc.state == ReadingState::Inbox);
    }
    let jobs = store
        .pending_index_refreshes(target_space)
        .map_err(error_text)?;

    Ok(AutoAttachOutcome {
        space: target_space,
        collection,
        root,
        folder: None,
        location,
        ssh_folder,
        catalog,
        jobs,
        created_space,
        attached_new,
        notice,
        synced: SyncedLocation::Sftp(uri.to_owned()),
    })
}

fn select_or_create_space_for_local(
    store: &Store,
    state_space: Option<SpaceId>,
    path: &Path,
) -> Result<SelectedSpace, String> {
    let mut spaces = store.spaces().map_err(error_text)?;
    if spaces.is_empty() {
        let target = store.create_space(DEFAULT_SPACE_NAME).map_err(error_text)?;
        spaces = store.spaces().map_err(error_text)?;
        return Ok(SelectedSpace {
            spaces,
            target,
            created: true,
        });
    }
    if let Some(target) = state_space.filter(|id| spaces.iter().any(|(known, _)| known == id)) {
        return Ok(SelectedSpace {
            spaces,
            target,
            created: false,
        });
    }
    let mut ancestor_match: Option<(usize, SpaceId)> = None;
    for (id, _) in &spaces {
        let id = *id;
        let roots = store.roots(id).map_err(error_text)?;
        if roots.iter().any(|root| root.path == path) {
            return Ok(SelectedSpace {
                spaces,
                target: id,
                created: false,
            });
        }
        if let Some(ancestor) = deepest_reusable_local_ancestor(&roots, path) {
            let depth = ancestor.path.components().count();
            if ancestor_match.is_none_or(|(best, _)| depth > best) {
                ancestor_match = Some((depth, id));
            }
        }
    }
    let target = ancestor_match.map_or(spaces[0].0, |(_, id)| id);
    Ok(SelectedSpace {
        spaces,
        target,
        created: false,
    })
}

fn select_or_create_space_for_sftp(
    store: &Store,
    state_space: Option<SpaceId>,
    server: &str,
    path: &Path,
    uri: &str,
) -> Result<SelectedSpace, String> {
    let mut spaces = store.spaces().map_err(error_text)?;
    if spaces.is_empty() {
        let target = store.create_space(DEFAULT_SPACE_NAME).map_err(error_text)?;
        spaces = store.spaces().map_err(error_text)?;
        return Ok(SelectedSpace {
            spaces,
            target,
            created: true,
        });
    }
    if let Some(target) = state_space.filter(|id| spaces.iter().any(|(known, _)| known == id)) {
        return Ok(SelectedSpace {
            spaces,
            target,
            created: false,
        });
    }
    let mut ancestor_match: Option<(usize, SpaceId)> = None;
    for (id, _) in &spaces {
        let id = *id;
        let sources = store.remote_sources(id).map_err(error_text)?;
        if sources.iter().any(|saved| saved == uri) {
            return Ok(SelectedSpace {
                spaces,
                target: id,
                created: false,
            });
        }
        if let Some((root_uri, _)) = deepest_sftp_ancestor(&sources, server, path)
            && let Some(Ok(RemoteLocation::Sftp {
                path: root_path, ..
            })) = RemoteLocation::parse(&root_uri)
        {
            let depth = root_path.components().count();
            if ancestor_match.is_none_or(|(best, _)| depth > best) {
                ancestor_match = Some((depth, id));
            }
        }
    }
    let target = ancestor_match.map_or(spaces[0].0, |(_, id)| id);
    Ok(SelectedSpace {
        spaces,
        target,
        created: false,
    })
}

fn deepest_reusable_local_ancestor<'a>(roots: &'a [Root], path: &Path) -> Option<&'a Root> {
    roots
        .iter()
        .filter(|root| can_reuse_local_ancestor(root, path))
        .max_by_key(|root| root.path.components().count())
}

fn can_reuse_local_ancestor(root: &Root, path: &Path) -> bool {
    if path == root.path {
        return false;
    }
    let Ok(relative) = path.strip_prefix(&root.path) else {
        return false;
    };
    let depth = relative.components().count();
    if depth == 0 || depth >= jwm_content_index::RESEARCH_WALK_OPTIONS.depth {
        return false;
    }
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return false;
        };
        if name.as_bytes().starts_with(b".") || is_generated_dir(name) {
            return false;
        }
    }
    local_source::root_identity(&root.path)
        .is_ok_and(|identity| identity.key_bytes().as_slice() == root.identity)
}

fn deepest_sftp_ancestor(
    sources: &[String],
    server: &str,
    path: &Path,
) -> Option<(String, Option<PathBuf>)> {
    sources
        .iter()
        .filter_map(|saved| {
            let RemoteLocation::Sftp {
                server: root_server,
                path: root_path,
            } = RemoteLocation::parse(saved)?.ok()?
            else {
                return None;
            };
            if root_server != server {
                return None;
            }
            let relative = path.strip_prefix(&root_path).ok()?;
            let relative = (!relative.as_os_str().is_empty()).then(|| relative.to_path_buf());
            Some((root_path.components().count(), saved.clone(), relative))
        })
        .max_by_key(|(depth, _, _)| *depth)
        .map(|(_, uri, relative)| (uri, relative))
}

fn queue_refresh(store: &Store, space: SpaceId, path: &Path) {
    if let Ok(roots) = store.roots(space)
        && let Some(root) = roots.into_iter().find(|root| root.path == path)
    {
        let _ = store.request_index_refresh(space, &root);
    }
}

fn local_attach_notice(error: &StoreError) -> String {
    let text = error.to_string();
    if text.contains("up to 20") {
        "当前知识空间来源数量已达上限（20 个），未能自动加入当前目录。".to_owned()
    } else {
        format!("未能自动加入当前目录：{text}")
    }
}

fn remote_attach_notice(error: &StoreError) -> String {
    let text = error.to_string();
    if text.contains("up to 20") {
        "当前知识空间来源数量已达上限（20 个），未能自动加入当前远程目录。".to_owned()
    } else {
        format!("未能自动加入当前远程目录：{text}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "jwm-auto-attach-{label}-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn empty_store_creates_default_space_attaches_local_dir_and_queues_index() {
        let base = temp_dir("empty");
        let dir = base.join("project");
        fs::create_dir_all(&dir).unwrap();
        let mut store = Store::at(&base.join("knowledge")).unwrap();

        let outcome = attach_and_read_local(&mut store, None, None, false, &dir).unwrap();
        assert!(outcome.created_space);
        assert!(outcome.attached_new);
        assert_eq!(outcome.root.as_deref(), Some(dir.as_path()));
        assert_eq!(outcome.folder, None);
        assert_eq!(outcome.catalog.spaces.len(), 1);
        assert_eq!(outcome.catalog.spaces[0].1, DEFAULT_SPACE_NAME);
        assert_eq!(outcome.catalog.roots.len(), 1);
        assert_eq!(outcome.catalog.roots[0].path, dir);
        assert_eq!(outcome.jobs.len(), 1);
        assert_eq!(outcome.synced, SyncedLocation::Local(dir.clone()));
        assert!(outcome.status_message().unwrap().contains("默认知识空间"));

        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn existing_single_root_is_not_readded_or_reindexed() {
        let base = temp_dir("existing-single");
        let dir = base.join("docs");
        fs::create_dir_all(&dir).unwrap();
        let mut store = Store::at(&base.join("knowledge")).unwrap();
        let space = store.create_space("Research").unwrap();
        let id = local_source::root_identity(&dir).unwrap();
        store.allow_root(space, &dir, &id.key_bytes()).unwrap();

        let outcome = attach_and_read_local(&mut store, None, None, false, &dir).unwrap();
        assert!(!outcome.created_space);
        assert!(!outcome.attached_new);
        assert_eq!(outcome.space, space);
        assert_eq!(outcome.root, None);
        assert_eq!(outcome.folder, None);
        assert!(outcome.jobs.is_empty());
        assert!(outcome.status_message().is_none());

        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn recreated_directory_replaces_stale_root_and_queues_its_own_index() {
        let base = temp_dir("recreated");
        let dir = base.join("outputs");
        fs::create_dir(&dir).unwrap();
        let mut store = Store::at(&base.join("knowledge")).unwrap();
        let space = store.create_space("outputs").unwrap();
        let original = local_source::root_identity(&dir).unwrap();
        store
            .allow_root(space, &dir, &original.key_bytes())
            .unwrap();

        fs::rename(&dir, base.join("previous")).unwrap();
        fs::create_dir(&dir).unwrap();
        let current = local_source::root_identity(&dir).unwrap();
        assert_ne!(original, current);
        let outcome = attach_and_read_local(&mut store, None, None, false, &dir).unwrap();
        assert_eq!(outcome.space, space);
        assert_eq!(outcome.root.as_deref(), Some(dir.as_path()));
        assert_eq!(outcome.catalog.roots.len(), 1);
        assert_eq!(outcome.catalog.roots[0].identity, current.key_bytes());
        assert!(outcome.catalog.unavailable_roots.is_empty());
        assert_eq!(outcome.jobs.len(), 1);
        assert_eq!(outcome.jobs[0].root().identity, current.key_bytes());

        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn selects_space_that_already_owns_current_directory() {
        let base = temp_dir("multi-space");
        let a = base.join("alpha");
        let b = base.join("beta");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let mut store = Store::at(&base.join("knowledge")).unwrap();
        let first = store.create_space("A First").unwrap();
        let second = store.create_space("B Second").unwrap();
        let id_a = local_source::root_identity(&a).unwrap();
        let id_b = local_source::root_identity(&b).unwrap();
        store.allow_root(first, &a, &id_a.key_bytes()).unwrap();
        store.allow_root(second, &b, &id_b.key_bytes()).unwrap();

        let outcome = attach_and_read_local(&mut store, None, None, false, &b).unwrap();
        assert_eq!(outcome.space, second);
        assert!(!outcome.attached_new);
        assert_eq!(store.roots(first).unwrap().len(), 1);
        assert_eq!(store.roots(second).unwrap().len(), 1);

        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn existing_space_with_another_root_attaches_and_focuses_new_dir() {
        let base = temp_dir("new-dir");
        let old_dir = base.join("old");
        let new_dir = base.join("new");
        fs::create_dir_all(&old_dir).unwrap();
        fs::create_dir_all(&new_dir).unwrap();
        let mut store = Store::at(&base.join("knowledge")).unwrap();
        let space = store.create_space("Workspace").unwrap();
        let id = local_source::root_identity(&old_dir).unwrap();
        store.allow_root(space, &old_dir, &id.key_bytes()).unwrap();

        let outcome = attach_and_read_local(&mut store, None, None, false, &new_dir).unwrap();
        assert!(!outcome.created_space);
        assert!(outcome.attached_new);
        assert_eq!(outcome.space, space);
        assert_eq!(outcome.root.as_deref(), Some(new_dir.as_path()));
        assert_eq!(outcome.catalog.roots.len(), 2);
        assert_eq!(outcome.jobs.len(), 1);

        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn subdirectory_of_existing_root_reuses_root_and_focuses_folder() {
        let base = temp_dir("subdir");
        let root = base.join("workspace");
        let sub = root.join("papers/2026");
        let generated = root.join("build/reports");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&generated).unwrap();
        let mut store = Store::at(&base.join("knowledge")).unwrap();
        let space = store.create_space("Workspace").unwrap();
        let id = local_source::root_identity(&root).unwrap();
        store.allow_root(space, &root, &id.key_bytes()).unwrap();

        let outcome = attach_and_read_local(&mut store, None, None, false, &sub).unwrap();
        assert!(!outcome.attached_new);
        assert_eq!(outcome.folder.as_deref(), Some(sub.as_path()));
        assert_eq!(store.roots(space).unwrap().len(), 1);

        // Generated directories skipped by root walks are attached directly instead.
        let generated_outcome =
            attach_and_read_local(&mut store, Some(space), None, false, &generated).unwrap();
        assert!(generated_outcome.attached_new);
        assert_eq!(generated_outcome.root.as_deref(), Some(generated.as_path()));
        assert_eq!(generated_outcome.folder, None);
        assert_eq!(store.roots(space).unwrap().len(), 2);

        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn root_limit_and_symlinks_degrade_gracefully_with_notice() {
        let base = temp_dir("limits");
        let mut store = Store::at(&base.join("knowledge")).unwrap();
        let space = store.create_space("Full").unwrap();
        for index in 0..20 {
            let dir = base.join(format!("dir-{index:02}"));
            fs::create_dir_all(&dir).unwrap();
            let id = local_source::root_identity(&dir).unwrap();
            store.allow_root(space, &dir, &id.key_bytes()).unwrap();
        }
        let extra = base.join("dir-21");
        fs::create_dir_all(&extra).unwrap();
        let outcome = attach_and_read_local(&mut store, Some(space), None, false, &extra).unwrap();
        assert!(!outcome.attached_new);
        assert!(outcome.notice.as_deref().unwrap().contains("20"));

        let link = base.join("symlink-dir");
        std::os::unix::fs::symlink(&extra, &link).unwrap();
        let link_outcome =
            attach_and_read_local(&mut store, Some(space), None, false, &link).unwrap();
        assert!(!link_outcome.attached_new);
        assert!(link_outcome.notice.as_deref().unwrap().contains("符号链接"));

        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn sftp_location_attaches_and_reuses_ancestor_root() {
        let base = temp_dir("sftp");
        let mut store = Store::at(&base.join("knowledge")).unwrap();
        let uri = "sftp://alice@example.test/data/runs";
        let outcome = attach_and_read_sftp(
            &mut store,
            None,
            None,
            false,
            "alice@example.test",
            Path::new("/data/runs"),
            uri,
        )
        .unwrap();
        assert!(outcome.created_space);
        assert!(outcome.attached_new);
        assert_eq!(
            outcome.location,
            unified_sources::Location::Sftp(uri.to_owned())
        );
        assert_eq!(outcome.ssh_folder, None);

        let sub_uri = "sftp://alice@example.test/data/runs/exp1/plots";
        let sub_outcome = attach_and_read_sftp(
            &mut store,
            None,
            None,
            false,
            "alice@example.test",
            Path::new("/data/runs/exp1/plots"),
            sub_uri,
        )
        .unwrap();
        assert!(!sub_outcome.attached_new);
        assert_eq!(sub_outcome.space, outcome.space);
        assert_eq!(
            sub_outcome.location,
            unified_sources::Location::Sftp(uri.to_owned())
        );
        assert_eq!(
            sub_outcome.ssh_folder.as_deref(),
            Some(Path::new("exp1/plots"))
        );
        assert_eq!(store.remote_sources(outcome.space).unwrap().len(), 1);

        fs::remove_dir_all(base).unwrap();
    }
}
