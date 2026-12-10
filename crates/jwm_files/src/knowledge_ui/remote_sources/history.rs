//! Independent fresh historical metadata walk: no inventory or retained-hit cache.
use super::{tracked, verify_route, verify_saved_root, within};
use crate::{
    knowledge_ui::{
        federated_sources as model,
        history_search::{self, Candidate, Visit},
        source_browser::catalog::FileCategory,
    },
    remote_location::{RemoteEntryKind, RemoteLocation},
    remote_ssh,
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_knowledge::store::SpaceId;
use std::{
    collections::VecDeque,
    path::Path,
    time::{Duration, Instant},
};
const MAX_DEPTH: usize = 8;
const MAX_DIRECTORIES: usize = 4096;
const MAX_TIME: Duration = Duration::from_secs(180);
const GENERATED: &[&str] = &[
    "node_modules",
    "target",
    "__pycache__",
    "venv",
    "build",
    "dist",
];
fn path(location: &RemoteLocation) -> &Path {
    match location {
        RemoteLocation::Sftp { path, .. } => path,
        RemoteLocation::Docker(location) => &location.path,
    }
}
fn hidden(relative: &Path) -> bool {
    relative.components().any(|component| {
        component.as_os_str().as_encoded_bytes().starts_with(b".")
            || GENERATED.iter().any(|skip| component.as_os_str() == *skip)
    })
}

pub(in crate::knowledge_ui) async fn visit(
    space: SpaceId,
    root: &RemoteLocation,
    parent: &gtk::ApplicationWindow,
    _request: &history_search::Request,
    cancel: &gio::Cancellable,
    emit: &mut dyn FnMut(Candidate),
) -> Result<Visit, String> {
    verify_saved_root(space, root).await?;
    remote_ssh::ensure_history_mount(&root.uri(), parent, cancel).await?;
    verify_saved_root(space, root).await?;
    verify_route(root, cancel).await?;
    let mut outcome = Visit {
        observed: 0,
        partial: false,
        git_partial: false,
        errors: Vec::new(),
    };
    let started = Instant::now();
    let mut directories = 0;
    let mut pending = VecDeque::from([(root.clone(), 0usize)]);
    let mut classifier = tracked::Classifier::new(root, cancel).await;
    while let Some((directory, depth)) = pending.pop_front() {
        if cancel.is_cancelled() {
            return Err("已取消远程历史查询。".into());
        }
        if directories >= MAX_DIRECTORIES || started.elapsed() >= MAX_TIME {
            outcome.partial = true;
            break;
        }
        directories += 1;
        verify_saved_root(space, root).await?;
        if let Err(error) = verify_route(&directory, cancel).await {
            outcome.partial = true;
            if outcome.errors.len() < 16 {
                outcome.errors.push(error);
            }
            continue;
        }
        classifier.inspect(&directory, cancel).await;
        outcome.git_partial |= classifier.partial;
        let mut expired = false;
        let result = glib::future_with_timeout(
            Duration::from_secs(30),
            remote_ssh::visit_directory(&directory.uri(), parent, cancel, &mut |entry| {
                if cancel.is_cancelled() || started.elapsed() >= MAX_TIME {
                    expired = true;
                    return false;
                }
                outcome.observed = outcome.observed.saturating_add(1);
                if entry.name == ".git" {
                    return true;
                }
                let Some(target) = directory
                    .child(&entry.name)
                    .filter(|target| within(root, target))
                else {
                    return true;
                };
                if entry.kind == RemoteEntryKind::Directory {
                    if depth < MAX_DEPTH {
                        if directories + pending.len() < MAX_DIRECTORIES {
                            pending.push_back((target, depth + 1));
                        } else {
                            outcome.partial = true;
                        }
                    }
                    return true;
                }
                if entry.kind != RemoteEntryKind::File {
                    return true;
                }
                let git_tracked = classifier.contains(&target);
                let Ok(relative) = path(&target).strip_prefix(path(root)) else {
                    return true;
                };
                if !git_tracked && hidden(relative) {
                    return true;
                }
                let Some(kind) = FileCategory::of_path(path(&target))
                    .or(git_tracked.then_some(FileCategory::Code))
                else {
                    return true;
                };
                let relative = relative.to_path_buf();
                emit(Candidate {
                    hit: model::Hit {
                        source: model::Source::Sftp(root.clone()),
                        target: model::Target::Sftp {
                            root: root.clone(),
                            target,
                        },
                        name: jwm_file_core::display_native_name(&entry.name),
                        relative: jwm_file_core::display_native_name(relative.as_os_str()),
                        detail: if git_tracked {
                            "Git 跟踪文件".into()
                        } else {
                            "远程来源文件".into()
                        },
                        line: None,
                        modified: entry.modified,
                        bytes: entry.size,
                        kind,
                        git_tracked,
                        rank: 0,
                        mark: model::Mark::default(),
                        project_mark: model::Mark::default(),
                        stale: false,
                    },
                    relative,
                });
                true
            }),
        )
        .await;
        match result {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => outcome.partial = true,
            Ok(Err(error)) => {
                outcome.partial = true;
                if outcome.errors.len() < 16 {
                    outcome.errors.push(error);
                }
            }
            Err(_) => {
                outcome.partial = true;
                if outcome.errors.len() < 16 {
                    outcome.errors.push("远程历史目录读取超时。".into());
                }
            }
        }
        if cancel.is_cancelled() {
            return Err("已取消远程历史查询。".into());
        }
        verify_saved_root(space, root).await?;
        if let Err(error) = verify_route(&directory, cancel).await {
            return Err(error);
        }
        if expired {
            break;
        }
    }
    outcome.git_partial |= classifier.partial;
    verify_saved_root(space, root).await?;
    verify_route(root, cancel).await?;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires isolated GTK and private large SFTP directory"]
    fn native_history_provider_streams_actual_sftp_beyond_twenty_thousand() {
        gtk::init().unwrap();
        let root = super::super::parse_root(&std::env::var("JWM_KNOWLEDGE_SFTP_FIXTURE").unwrap())
            .unwrap()
            .child(std::ffi::OsStr::new("history"))
            .unwrap();
        let mut store = jwm_knowledge::store::Store::from_environment().unwrap();
        let space = store
            .create_space("Historical remote stream acceptance")
            .unwrap();
        store.add_remote_source(space, &root.uri()).unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.HistoryStreamAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let window = gtk::ApplicationWindow::builder().application(&app).build();
        let cancel = gio::Cancellable::new();
        let mut count = 0usize;
        let mut late = false;
        let result = glib::MainContext::default()
            .block_on(visit(
                space,
                &root,
                &window,
                &history_search::Request::default(),
                &cancel,
                &mut |candidate| {
                    count += 1;
                    late |= candidate.hit.name == "file-120049.md";
                    assert!(!candidate.hit.stale);
                    assert!(matches!(candidate.hit.target, model::Target::Sftp { .. }));
                },
            ))
            .unwrap();
        assert_eq!(count, 120050);
        assert!(late);
        assert!(result.observed >= 120050);
        assert!(!result.partial, "{:?}", result.errors);
        assert!(!result.git_partial);
        store.remove_remote_source(space, &root.uri()).unwrap();
        let result = glib::MainContext::default().block_on(visit(
            space,
            &root,
            &window,
            &history_search::Request::default(),
            &cancel,
            &mut |_| panic!("revoked source must not emit metadata"),
        ));
        assert!(result.is_err());
        window.close();
    }
}
