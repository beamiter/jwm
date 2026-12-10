//! Fresh local metadata provider; never ranks a retained browse inventory.
use super::{Candidate, Request, Visit};
use crate::knowledge_ui::{federated_sources as model, source_browser::catalog};
use jwm_file_core::Cancellation;
use jwm_knowledge::store::{Root, SpaceId, Store};
use std::collections::HashMap;

pub(in crate::knowledge_ui) fn visit(
    store: &Store,
    space: SpaceId,
    root: Root,
    _request: &Request,
    cancel: &Cancellation,
    emit: &mut dyn FnMut(Candidate),
) -> Result<Visit, String> {
    let authorized = || {
        store
            .roots(space)
            .map_err(|e| e.to_string())
            .and_then(|roots| {
                if roots.contains(&root) {
                    Ok(())
                } else {
                    Err("本地来源授权已更改。".to_owned())
                }
            })
    };
    authorized()?;
    let collected = store
        .documents(space, None)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|d| (d.path, d.id))
        .collect::<Vec<_>>();
    let marks = store
        .source_marks(space)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|m| (m.path.clone(), m))
        .collect::<HashMap<_, _>>();
    let outcome: catalog::HistoryOutcome = catalog::visit_history(
        std::slice::from_ref(&root),
        &collected,
        cancel,
        |mut file| {
            if let Some(mark) = marks.get(&file.full) {
                file.mark = mark.clone();
            }
            if let Some(mark) = catalog::project_path(&file).and_then(|p| marks.get(&p)) {
                file.project_mark = mark.clone();
            }
            let relative = file.relative.clone();
            let name = file
                .relative
                .file_name()
                .map(jwm_file_core::display_native_name)
                .unwrap_or_default();
            let hit = model::Hit {
                source: model::Source::Local(root.clone()),
                target: model::Target::Local {
                    root: root.clone(),
                    file: file.clone(),
                },
                name,
                relative: jwm_file_core::display_native_name(relative.as_os_str()),
                detail: "历史文件名与路径".into(),
                line: None,
                modified: Some(file.modified),
                bytes: Some(file.bytes),
                kind: file.category,
                git_tracked: file.git_tracked,
                rank: 0,
                mark: model::Mark::from(&file.mark),
                project_mark: model::Mark::from(&file.project_mark),
                stale: false,
            };
            emit(Candidate { hit, relative });
        },
    )
    .map_err(|_| "已取消本地历史检索。".to_owned())?;
    authorized()?;
    if !outcome.invalid_roots.is_empty() {
        return Err("本地来源目录身份已更改，已丢弃此来源的历史结果。".into());
    }
    let mut errors = Vec::new();
    if outcome.timed_out {
        errors.push("本地历史检索达到 90 秒遍历上限。".into());
    }
    if outcome.truncated && !outcome.timed_out {
        errors.push("本地历史遍历达到名称或目录上限，或部分目录/文件无法验证。".into());
    }
    Ok(Visit {
        observed: outcome.visited,
        partial: outcome.truncated,
        git_partial: outcome.git_partial,
        errors,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::symlink,
        path::{Path, PathBuf},
        process::Command,
        time::{Duration, SystemTime},
    };
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "jwm-history-local-{}",
                jwm_knowledge::markdown::new_id().unwrap()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn authorized(&self) -> (Store, SpaceId, Root) {
            let mut store = Store::at(&self.0.join("knowledge")).unwrap();
            let source = self.0.join("source");
            fs::create_dir_all(&source).unwrap();
            let space = store.create_space("Local history fixture").unwrap();
            let identity = jwm_knowledge::local_source::root_identity(&source).unwrap();
            store
                .allow_root(space, &source, &identity.key_bytes())
                .unwrap();
            let root = store.roots(space).unwrap().remove(0);
            (store, space, root)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn git(root: &Path, args: &[&str]) {
        let out = Command::new("/usr/bin/git")
            .arg("-C")
            .arg(root)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn local_history_streams_more_than_twenty_thousand_and_ranks_oldest() {
        let fixture = Fixture::new();
        let (store, space, root) = fixture.authorized();
        for i in 0..20_025 {
            fs::write(root.path.join(format!("report-{i:05}.md")), b"").unwrap();
        }
        let oldest = root.path.join("oldest-special.md");
        fs::write(&oldest, "oldest").unwrap();
        fs::File::open(&oldest)
            .unwrap()
            .set_times(
                fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(10)),
            )
            .unwrap();
        let request = Request {
            oldest: true,
            ..Request::default()
        };
        let mut ranker = super::super::Ranker::new(&request, None);
        let cancel = Cancellation::default();
        let mut count = 0;
        let mut witness = false;
        let outcome = visit(
            &store,
            space,
            root.clone(),
            &request,
            &cancel,
            &mut |candidate| {
                count += 1;
                if let model::Target::Local { file, .. } = &candidate.hit.target {
                    if file.full == oldest {
                        jwm_file_core::validate_indexed_regular(
                            &file.root,
                            file.root_identity,
                            &file.relative,
                            file.parent_identity,
                            file.identity,
                            &cancel,
                        )
                        .unwrap();
                        witness = true;
                    }
                }
                ranker.push(candidate);
            },
        )
        .unwrap();
        assert_eq!(count, 20_026);
        assert_eq!(outcome.observed, count);
        assert!(!outcome.partial);
        assert!(!outcome.git_partial);
        assert!(witness);
        assert_eq!(
            ranker.best[0].candidate.relative,
            PathBuf::from("oldest-special.md")
        );
        assert!(ranker.best.len() <= super::super::PAGE_SIZE + 1);
    }

    #[test]
    fn local_history_preserves_git_generated_hidden_depth_and_symlink_scope() {
        let fixture = Fixture::new();
        let (store, space, root) = fixture.authorized();
        fs::create_dir_all(root.path.join("node_modules")).unwrap();
        fs::create_dir_all(root.path.join(".retained")).unwrap();
        fs::write(root.path.join("ordinary.md"), "asset").unwrap();
        fs::write(root.path.join("node_modules/drop.md"), "generated").unwrap();
        fs::write(root.path.join("node_modules/tracked.opaque"), "tracked").unwrap();
        fs::write(root.path.join(".retained/hidden.opaque"), "tracked hidden").unwrap();
        let limit: PathBuf = std::iter::repeat_n("nested", 8).collect();
        fs::create_dir_all(root.path.join(&limit).join("deeper")).unwrap();
        fs::write(root.path.join(&limit).join("at-limit.md"), "included").unwrap();
        fs::write(root.path.join(&limit).join("deeper/outside.md"), "excluded").unwrap();
        fs::write(fixture.0.join("outside.md"), "outside").unwrap();
        symlink(fixture.0.join("outside.md"), root.path.join("escape.md")).unwrap();
        fs::write(root.path.join("deleted.md"), "gone").unwrap();
        git(&root.path, &["init", "-q"]);
        git(
            &root.path,
            &[
                "add",
                "-f",
                "--",
                "node_modules/tracked.opaque",
                ".retained/hidden.opaque",
                "deleted.md",
            ],
        );
        fs::remove_file(root.path.join("deleted.md")).unwrap();
        let request = Request {
            tracked: true,
            ..Request::default()
        };
        let mut ranker = super::super::Ranker::new(&request, None);
        let mut names = Vec::new();
        let outcome = visit(
            &store,
            space,
            root,
            &request,
            &Cancellation::default(),
            &mut |candidate| {
                names.push(candidate.relative.clone());
                ranker.push(candidate);
            },
        )
        .unwrap();
        assert!(
            !outcome.partial,
            "depth eight is the intended history horizon"
        );
        assert!(!outcome.git_partial);
        assert_eq!(names.len(), 4);
        assert!(!names.contains(&PathBuf::from("node_modules/drop.md")));
        assert!(!names.contains(&PathBuf::from("escape.md")));
        assert!(names.contains(&PathBuf::from(".retained/hidden.opaque")));
        assert_eq!(ranker.best.len(), 2);
        assert!(ranker.best.iter().all(|c| c.candidate.hit.git_tracked));
    }

    #[test]
    fn local_history_discards_revoked_or_replaced_roots_and_obeys_cancellation() {
        let fixture = Fixture::new();
        let (store, space, root) = fixture.authorized();
        fs::write(root.path.join("first.md"), "one").unwrap();
        let result = visit(
            &store,
            space,
            root.clone(),
            &Request::default(),
            &Cancellation::default(),
            &mut |_| {
                store.revoke_root(space, &root.path).unwrap();
            },
        );
        assert!(result.is_err());
        let cancel = Cancellation::default();
        cancel.cancel();
        assert!(
            catalog::visit_history(std::slice::from_ref(&root), &[], &cancel, |_| panic!(
                "canceled visitor called"
            ))
            .is_err()
        );
        fs::write(root.path.join("second.md"), "two").unwrap();
        let during = Cancellation::default();
        let mut visits = 0;
        assert!(
            catalog::visit_history(std::slice::from_ref(&root), &[], &during, |_| {
                visits += 1;
                during.cancel();
            })
            .is_err()
        );
        assert_eq!(visits, 1, "cancellation halts emission immediately");
        let moved = fixture.0.join("moved");
        let mut emitted = false;
        let outcome = catalog::visit_history(
            std::slice::from_ref(&root),
            &[],
            &Cancellation::default(),
            |_| {
                if !emitted {
                    emitted = true;
                    fs::rename(&root.path, &moved).unwrap();
                    fs::create_dir(&root.path).unwrap();
                }
            },
        )
        .unwrap();
        assert!(emitted);
        assert_eq!(outcome.invalid_roots, vec![root.path]);
        assert!(outcome.truncated);
    }
}
