//! Verified mixed-source Markdown review summaries, saved as a new local file.
use super::{Pane, model};
use crate::{
    knowledge_ui::remote_sources::marks,
    remote_location::{RemoteEntryKind, RemoteLocation},
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{Cancellation, validate_indexed_regular};
use jwm_knowledge::store::{SpaceId, Store};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashSet},
    fmt::Write as _,
    io::Write as _,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, SystemTime},
};

#[derive(Clone)]
struct Item {
    target: model::Target,
    title: String,
    source: String,
    kind: String,
    bytes: Option<u64>,
    modified: Option<SystemTime>,
    stale: bool,
    mark: model::Mark,
    project_mark: model::Mark,
}

/// All results of the current filtered query, including subsequent result pages.
pub(super) fn current(pane: &Rc<Pane>) {
    let items = pane.hits.borrow().iter().map(Item::from_hit).collect();
    present(pane, items);
}

/// Explicit batch targets may span pages and survive a query change.
pub(super) fn picked(pane: &Rc<Pane>, targets: Vec<model::Target>) {
    let hits = pane.hits.borrow();
    let items = targets
        .into_iter()
        .map(|target| {
            let mut item = hits
                .iter()
                .find(|hit| same_snapshot(&hit.target, &target))
                .map(Item::from_hit)
                .unwrap_or_else(|| Item::from_target(target.clone()));
            // The selected observation remains authoritative even after a rescan.
            item.target = target;
            item
        })
        .collect();
    drop(hits);
    present(pane, items);
}

fn same_snapshot(left: &model::Target, right: &model::Target) -> bool {
    match (left, right) {
        (model::Target::Local { root: a, file: x }, model::Target::Local { root: b, file: y }) => {
            a == b
                && x.root == y.root
                && x.root_identity == y.root_identity
                && x.full == y.full
                && x.relative == y.relative
                && x.parent_identity == y.parent_identity
                && x.identity == y.identity
        }
        (
            model::Target::Sftp { root: a, target: x },
            model::Target::Sftp { root: b, target: y },
        ) => a == b && x == y,
        _ => false,
    }
}

impl Item {
    fn from_hit(hit: &model::Hit) -> Self {
        Self {
            target: hit.target.clone(),
            title: hit.name.clone(),
            source: hit.source.label(),
            kind: hit.kind.label().into(),
            bytes: hit.bytes,
            modified: hit.modified,
            stale: hit.stale,
            mark: model::Mark::default(),
            project_mark: model::Mark::default(),
        }
    }
    fn from_target(target: model::Target) -> Self {
        let (title, source, kind, bytes, modified) = match &target {
            model::Target::Local { root, file } => (
                jwm_file_core::display_native_name(file.full.file_name().unwrap_or_default()),
                model::Source::Local(root.clone()).label(),
                file.category.label().into(),
                Some(file.bytes),
                Some(file.modified),
            ),
            model::Target::Sftp { root, target } => (
                target.label(),
                model::Source::Sftp(root.clone()).label(),
                "远程资料".into(),
                None,
                None,
            ),
        };
        Self {
            target,
            title,
            source,
            kind,
            bytes,
            modified,
            stale: false,
            mark: model::Mark::default(),
            project_mark: model::Mark::default(),
        }
    }
}

fn present(pane: &Rc<Pane>, mut items: Vec<Item>) {
    let mut seen = HashSet::new();
    items.retain(|item| seen.insert(item.target.key()));
    if items.is_empty() {
        pane.summary.set_text("没有可导出的资料。");
        return;
    }
    let (Some(parent), Some(space)) = (pane.parent.upgrade(), pane.space()) else {
        return;
    };
    let dialog = gtk::FileChooserNative::builder()
        .title("导出知识库复盘摘要（新文件）")
        .action(gtk::FileChooserAction::Save)
        .transient_for(&parent)
        .modal(true)
        .accept_label("导出")
        .cancel_label("取消")
        .build();
    dialog.set_current_name("knowledge-review.md");
    let items = RefCell::new(Some(items));
    let weak = Rc::downgrade(pane);
    dialog.connect_response(move |dialog, response| {
        let file = dialog.file();
        dialog.destroy();
        if response != gtk::ResponseType::Accept {
            return;
        }
        let (Some(path), Some(items), Some(pane)) = (
            file.and_then(|file| file.path()),
            items.take(),
            weak.upgrade(),
        ) else {
            return;
        };
        pane.summary.set_text("正在核对来源并生成复盘摘要…");
        let weak = Rc::downgrade(&pane);
        glib::spawn_future_local(async move {
            let result = export(space, items, path).await;
            if let Some(pane) = weak.upgrade().filter(|pane| pane.space() == Some(space)) {
                pane.summary.set_text(&match result {
                    Ok(count) => format!("已导出 {count} 项资料的 Markdown 复盘摘要。"),
                    Err(error) => format!("导出失败：{error}"),
                });
            }
        });
    });
    dialog.show();
}

async fn export(space: SpaceId, items: Vec<Item>, destination: PathBuf) -> Result<usize, String> {
    // Check grants before contacting any remote endpoint, then again immediately
    // before publication. Offline/stale metadata never implies a live file.
    let sources = model::sources(space).await?;
    check_grants(&sources, &items)?;
    let cancel = gio::Cancellable::new();
    let verification = glib::future_with_timeout(Duration::from_secs(60), async {
        for item in &items {
            if let model::Target::Sftp { root, target } = &item.target {
                marks::verify(
                    &marks::Target {
                        root: root.clone(),
                        location: target.clone(),
                        kind: RemoteEntryKind::File,
                    },
                    &cancel,
                )
                .await?;
            }
        }
        Ok::<(), String>(())
    })
    .await;
    if verification.is_err() {
        cancel.cancel();
        return Err("远程资料核对超时；未创建摘要文件。".into());
    }
    verification.map_err(|_| "资料核对超时。".to_string())??;
    gio::spawn_blocking(move || {
        let store = Store::from_environment().map_err(|e| e.to_string())?;
        let mut items = items;
        refresh_metadata(&store, space, &mut items)?;
        let report = summary(&items);
        // Exact grants are checked after rendering too, before the create-new commit.
        refresh_grants(&store, space, &items)?;
        create_new(&destination, report.as_bytes()).map_err(|e| e.to_string())?;
        Ok(items.len())
    })
    .await
    .map_err(|_| "无法生成复盘摘要。".to_string())?
}

fn check_grants(sources: &[model::Source], items: &[Item]) -> Result<(), String> {
    for item in items {
        let source = match &item.target {
            model::Target::Local { root, .. } => model::Source::Local(root.clone()),
            model::Target::Sftp { root, .. } => model::Source::Sftp(root.clone()),
        };
        if !sources.contains(&source) {
            return Err("资料来源授权已改变，请重新扫描。".into());
        }
    }
    Ok(())
}
fn refresh_grants(store: &Store, space: SpaceId, items: &[Item]) -> Result<(), String> {
    let mut sources = store
        .roots(space)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(model::Source::Local)
        .collect::<Vec<_>>();
    sources.extend(
        store
            .remote_sources(space)
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter_map(|uri| RemoteLocation::parse(&uri).and_then(Result::ok))
            .map(model::Source::Sftp),
    );
    check_grants(&sources, items)
}
fn refresh_metadata(store: &Store, space: SpaceId, items: &mut [Item]) -> Result<(), String> {
    refresh_grants(store, space, items)?;
    let local = store.source_marks(space).map_err(|e| e.to_string())?;
    let remote = store.remote_marks(space).map_err(|e| e.to_string())?;
    for item in items {
        match &item.target {
            model::Target::Local { file, .. } => {
                validate_indexed_regular(
                    &file.root,
                    file.root_identity,
                    &file.relative,
                    file.parent_identity,
                    file.identity,
                    &Cancellation::default(),
                )
                .map_err(|e| e.to_string())?;
                if let Some(mark) = local.iter().find(|m| m.path == file.full) {
                    item.mark = model::Mark::from(mark)
                }
                if let Some(mark) = local.iter().find(|m| m.path == file.project_mark.path) {
                    item.project_mark = model::Mark::from(mark)
                }
            }
            model::Target::Sftp { root, target } => {
                let root_uri = root.uri();
                let uri = target.uri();
                if let Some(mark) = remote.iter().find(|m| m.root == root_uri && m.uri == uri) {
                    item.mark = model::Mark::from(mark)
                }
                let project = match (root, target) {
                    (
                        RemoteLocation::Sftp { path: base, .. },
                        RemoteLocation::Sftp { path, .. },
                    ) => path.strip_prefix(base).ok().and_then(|rel| {
                        if rel.components().count() > 1 {
                            rel.components()
                                .next()
                                .and_then(|part| root.child(part.as_os_str()))
                        } else {
                            Some(root.clone())
                        }
                    }),
                    _ => None,
                };
                if let Some(project) = project.and_then(|project| {
                    remote
                        .iter()
                        .find(|m| m.root == root_uri && m.uri == project.uri())
                }) {
                    item.project_mark = model::Mark::from(project)
                }
            }
        }
    }
    Ok(())
}
fn text(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .flat_map(|c| {
            if "\\`*_{}[]<>#!|".contains(c) {
                vec!['\\', c]
            } else {
                vec![c]
            }
        })
        .collect()
}
fn summary(items: &[Item]) -> String {
    let mut groups = BTreeMap::<&str, Vec<&Item>>::new();
    for item in items {
        groups.entry(&item.source).or_default().push(item);
    }
    let mut out = format!(
        "# 知识库复盘摘要\n\n文件元数据取自查询列表，导出前重新核对当前授权及文件身份/类型。\n\n{} 个位置 · {} 项资料 · {} 个星标\n\n",
        groups.len(),
        items.len(),
        items.iter().filter(|i| i.mark.starred).count()
    );
    for (source, items) in groups {
        let _ = writeln!(out, "## {}\n", text(source));
        for item in items {
            let uri = item.target.key().replace('(', "%28").replace(')', "%29");
            let _ = write!(
                out,
                "- [{}](<{}>) · {} · {}",
                text(&item.title),
                uri,
                text(&item.kind),
                item.mark.label.label()
            );
            if item.mark.starred {
                out.push_str(" · ★ 星标")
            }
            if let Some(bytes) = item.bytes {
                let _ = write!(out, " · {bytes} B");
            }
            if let Some(time) = item
                .modified
                .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            {
                let _ = write!(out, " · 修改时间 Unix {}", time.as_secs());
            }
            if item.stale {
                out.push_str(" · 文件元数据来自会话快照，导出时已重新核对来源与文件类型")
            }
            out.push('\n');
            for line in item.mark.note.lines() {
                let _ = writeln!(out, "  > {}", text(line));
            }
            if item.project_mark.starred
                || item.project_mark.label != jwm_knowledge::store::AssetLabel::None
                || !item.project_mark.note.is_empty()
            {
                let _ = writeln!(
                    out,
                    "  > 项目：{}{}",
                    item.project_mark.label.label(),
                    if item.project_mark.starred {
                        " · ★ 星标"
                    } else {
                        ""
                    }
                );
                for line in item.project_mark.note.lines() {
                    let _ = writeln!(out, "  > {}", text(line));
                }
            }
        }
        out.push('\n');
    }
    out
}
/// Write fully to a private sibling first, then publish with an atomic hard link.
/// Existing destinations (including symlinks) are never replaced.
fn create_new(destination: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = destination
        .parent()
        .ok_or_else(|| std::io::Error::other("请选择本地目标目录"))?;
    let temporary = parent.join(format!(
        ".jwm-review-{}.tmp",
        jwm_knowledge::markdown::new_id().map_err(std::io::Error::other)?
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::hard_link(&temporary, destination)
    })();
    let _ = std::fs::remove_file(&temporary);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mixed_summary_includes_current_marks_notes_metadata_and_escaped_links() {
        let root = RemoteLocation::parse("sftp://alice@example.test/reports")
            .unwrap()
            .unwrap();
        let target = root.child(std::ffi::OsStr::new("a] (b).md")).unwrap();
        let mut item = Item::from_target(model::Target::Sftp { root, target });
        item.title = "A [report]".into();
        item.kind = "Markdown".into();
        item.bytes = Some(42);
        item.mark.starred = true;
        item.mark.label = jwm_knowledge::store::AssetLabel::Todo;
        item.mark.note = "first\n<script>".into();
        item.project_mark.note = "Project note".into();
        let dir = std::env::temp_dir().join(format!(
            "jwm-review-mixed-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("local.md"), "# Local\n").unwrap();
        let identity = jwm_knowledge::local_source::root_identity(&dir).unwrap();
        let local_root = jwm_knowledge::store::Root {
            path: dir.clone(),
            identity: identity.key_bytes().to_vec(),
        };
        let mut files = crate::knowledge_ui::source_browser::catalog::scan_roots(
            std::slice::from_ref(&local_root),
            &[],
            &Cancellation::default(),
        )
        .unwrap();
        let local = Item::from_target(model::Target::Local {
            root: local_root,
            file: files.files.remove(0).into(),
        });
        let mut changed = local.target.clone();
        if let model::Target::Local { file, .. } = &mut changed {
            std::sync::Arc::make_mut(file).identity.inode += 1;
        }
        assert!(!same_snapshot(&local.target, &changed));
        assert!(same_snapshot(&local.target, &local.target));
        let local_source = match &local.target {
            model::Target::Local { root, .. } => model::Source::Local(root.clone()),
            _ => unreachable!(),
        };
        assert!(check_grants(&[], std::slice::from_ref(&local)).is_err());
        assert!(check_grants(&[local_source], std::slice::from_ref(&local)).is_ok());
        let md = summary(&[item, local]);
        std::fs::remove_dir_all(dir).unwrap();
        assert!(md.contains("2 个位置 · 2 项资料"));
        assert!(md.contains("file://"));
        assert!(md.contains(r"A \[report\]"));
        assert!(md.contains("待复盘"));
        assert!(md.contains("42 B"));
        assert!(md.contains("★ 星标"));
        assert!(md.contains("Project note"));
        assert!(md.contains("sftp://alice@example.test/reports/"));
        assert!(!md.contains("<script>"));
    }
    #[test]
    fn export_reads_current_store_marks_and_rejects_revoked_remote_grant() {
        let dir = std::env::temp_dir().join(format!(
            "jwm-review-grants-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        let mut store = Store::at(&dir).unwrap();
        let space = store.create_space("Review").unwrap();
        let root = RemoteLocation::parse("sftp://alice@example.test/reports")
            .unwrap()
            .unwrap();
        let target = root.child(std::ffi::OsStr::new("review.md")).unwrap();
        store.add_remote_source(space, &root.uri()).unwrap();
        store
            .set_remote_marks(
                space,
                &[jwm_knowledge::store::RemoteMarkTarget {
                    root: root.uri(),
                    uri: target.uri(),
                }],
                jwm_knowledge::store::SourceMarkPatch {
                    starred: Some(true),
                    label: Some(jwm_knowledge::store::AssetLabel::Important),
                    note: Some("Fresh note".into()),
                },
            )
            .unwrap();
        let uri = root.uri();
        let mut items = vec![Item::from_target(model::Target::Sftp { root, target })];
        refresh_metadata(&store, space, &mut items).unwrap();
        assert!(items[0].mark.starred);
        assert_eq!(items[0].mark.note, "Fresh note");
        store.remove_remote_source(space, &uri).unwrap();
        assert!(refresh_grants(&store, space, &items).is_err());
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn export_is_create_new_and_never_replaces_existing_content() {
        let dir = std::env::temp_dir().join(format!(
            "jwm-review-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("review.md");
        create_new(&path, b"first").unwrap();
        assert!(create_new(&path, b"second").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let link = dir.join("existing-link.md");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(create_new(&link, b"replacement").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
