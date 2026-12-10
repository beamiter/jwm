//! Independent keyset history over streamed verified candidates, never retained inventory.
mod local;

use super::{federated_sources as model, remote_sources};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::Cancellation;
use jwm_knowledge::store::{SpaceId, Store};
use std::{
    cmp::Ordering,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant, SystemTime},
};

pub(super) const PAGE_SIZE: usize = 24;
const PAGE_SCAN_TIME: Duration = Duration::from_secs(180);
#[derive(Clone)]
pub(super) struct Request {
    pub query: String,
    pub scope: model::Scope,
    pub kind: String,
    pub tracked: bool,
    pub oldest: bool,
    pub case_sensitive: bool,
}
impl Default for Request {
    fn default() -> Self {
        Self {
            query: String::new(),
            scope: model::Scope::All,
            kind: "all".into(),
            tracked: false,
            oldest: false,
            case_sensitive: false,
        }
    }
}
#[derive(Clone)]
pub(super) struct Candidate {
    pub hit: model::Hit,
    pub relative: PathBuf,
}
#[derive(Default)]
pub(super) struct Visit {
    pub observed: usize,
    pub partial: bool,
    pub git_partial: bool,
    pub errors: Vec<String>,
}
pub(super) struct Coverage {
    pub source: model::Source,
    pub observed: usize,
    pub partial: bool,
    pub git_partial: bool,
    pub errors: Vec<String>,
}
pub(super) struct Page {
    pub hits: Vec<model::Hit>,
    pub next: Option<Cursor>,
    pub coverage: Vec<Coverage>,
    pub partial: bool,
}
/// Invalidated navigation requires a fresh first page. Retryable read failures
/// retain their separate identity; UI code must never inspect display text.
#[derive(Debug)]
pub(super) enum PageError {
    CursorInvalidated,
    Other(String),
}
impl std::fmt::Display for PageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CursorInvalidated => {
                f.write_str("历史查询条件或来源授权已改变，请从第一页重新查询。")
            }
            Self::Other(message) => f.write_str(message),
        }
    }
}
impl std::error::Error for PageError {}
impl From<String> for PageError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}
impl From<&str> for PageError {
    fn from(message: &str) -> Self {
        Self::Other(message.into())
    }
}

#[derive(Clone)]
pub(super) struct Cursor {
    space: SpaceId,
    binding: Rc<Vec<u8>>,
    key: Key,
}
#[derive(Clone, Eq, PartialEq, Ord, PartialOrd)]
struct Key {
    time: Option<i128>,
    source: String,
    relative: Vec<u8>,
}
impl Key {
    fn of(candidate: &Candidate) -> Self {
        Self {
            time: candidate
                .hit
                .modified
                .map(|t| match t.duration_since(SystemTime::UNIX_EPOCH) {
                    Ok(d) => d.as_nanos() as i128,
                    Err(e) => -(e.duration().as_nanos() as i128),
                }),
            source: candidate.hit.source.key(),
            relative: candidate.relative.as_os_str().as_bytes().to_vec(),
        }
    }
    fn compare(&self, other: &Self, oldest: bool) -> Ordering {
        (if oldest {
            self.time.cmp(&other.time)
        } else {
            other.time.cmp(&self.time)
        })
        .then_with(|| self.source.cmp(&other.source))
        .then_with(|| self.relative.cmp(&other.relative))
    }
}
#[derive(Clone)]
struct Ranked {
    key: Key,
    candidate: Candidate,
}
struct Ranker {
    request: Request,
    needle: String,
    after: Option<Key>,
    best: Vec<Ranked>,
}
impl Ranker {
    fn new(request: &Request, after: Option<Key>) -> Self {
        Self {
            request: request.clone(),
            needle: normalize_query(&request.query, request.case_sensitive),
            after,
            best: Vec::new(),
        }
    }
    fn push(&mut self, candidate: Candidate) {
        if !self.matches(&candidate) {
            return;
        }
        let key = Key::of(&candidate);
        if self
            .after
            .as_ref()
            .is_some_and(|after| key.compare(after, self.request.oldest) != Ordering::Greater)
        {
            return;
        }
        if self.best.iter().any(|row| row.key == key) {
            return;
        }
        let pos = self
            .best
            .partition_point(|row| row.key.compare(&key, self.request.oldest) == Ordering::Less);
        if pos > PAGE_SIZE {
            return;
        }
        self.best.insert(pos, Ranked { key, candidate });
        self.best.truncate(PAGE_SIZE + 1);
    }
    fn matches(&self, candidate: &Candidate) -> bool {
        let hit = &candidate.hit;
        if self.request.tracked {
            if !hit.git_tracked {
                return false;
            }
        } else if self.needle.is_empty() && hit.git_tracked {
            return false;
        }
        if !model::kind_matches(&self.request.kind, hit.kind, &candidate.relative) {
            return false;
        }
        if self.needle.is_empty() {
            return true;
        }
        let relative = candidate.relative.to_string_lossy();
        let full = match &hit.target {
            model::Target::Local { file, .. } => file.full.to_string_lossy().into_owned(),
            model::Target::Sftp { target, .. } => match target {
                crate::remote_location::RemoteLocation::Sftp { path, .. } => {
                    path.to_string_lossy().into_owned()
                }
                _ => String::new(),
            },
        };
        [relative.as_ref(), full.as_str(), hit.name.as_str()]
            .iter()
            .any(|value| normalize_path(value, self.request.case_sensitive).contains(&self.needle))
    }
}
fn normalize_path(value: &str, case: bool) -> String {
    let value = value.replace('\\', "/");
    if case { value } else { value.to_lowercase() }
}
fn normalize_query(value: &str, case: bool) -> String {
    let value = normalize_path(value.trim(), case);
    value
        .strip_prefix("dir:")
        .unwrap_or(&value)
        .trim()
        .to_string()
}
fn selected(source: &model::Source, scope: &model::Scope) -> bool {
    match scope {
        model::Scope::All => true,
        model::Scope::Local => matches!(source, model::Source::Local(_)),
        model::Scope::Sftp => matches!(source, model::Source::Sftp(_)),
        model::Scope::Source(key) => &source.key() == key,
    }
}
fn binding(request: &Request, sources: &[model::Source]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut add = |bytes: &[u8]| {
        out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        out.extend_from_slice(bytes)
    };
    add(normalize_query(&request.query, request.case_sensitive).as_bytes());
    add(request.kind.as_bytes());
    add(&[
        request.tracked as u8,
        request.oldest as u8,
        request.case_sensitive as u8,
    ]);
    let scope = match &request.scope {
        model::Scope::All => "all",
        model::Scope::Local => "local",
        model::Scope::Sftp => "sftp",
        model::Scope::Source(key) => key,
    };
    add(scope.as_bytes());
    let mut roots = sources
        .iter()
        .map(|source| {
            let mut root = source.key().into_bytes();
            if let model::Source::Local(local) = source {
                root.extend_from_slice(&local.identity)
            }
            root
        })
        .collect::<Vec<_>>();
    roots.sort();
    for root in roots {
        add(&root)
    }
    out
}

fn cursor_binding(
    space: SpaceId,
    request: &Request,
    sources: &[model::Source],
    after: Option<&Cursor>,
) -> Result<Vec<u8>, PageError> {
    let expected = binding(request, sources);
    if after.is_some_and(|cursor| cursor.space != space || cursor.binding.as_ref() != &expected) {
        return Err(PageError::CursorInvalidated);
    }
    Ok(expected)
}

pub(super) async fn search(
    space: SpaceId,
    parent: &gtk::ApplicationWindow,
    request: &Request,
    after: Option<&Cursor>,
    cancel: &gio::Cancellable,
) -> Result<Page, PageError> {
    if request.query.len() > 4096 || !model::KINDS.iter().any(|(kind, _)| *kind == request.kind) {
        return Err("历史查询条件无效。".into());
    }
    let sources = model::sources(space).await?;
    let expected = cursor_binding(space, request, &sources, after)?;
    let sources = sources
        .into_iter()
        .filter(|source| selected(source, &request.scope))
        .collect::<Vec<_>>();
    if sources.is_empty() && matches!(request.scope, model::Scope::Source(_)) {
        return Err(PageError::CursorInvalidated);
    }
    let mut ranker = Ranker::new(request, after.map(|cursor| cursor.key.clone()));
    let mut coverage = Vec::new();
    let started = Instant::now();
    for (position, source) in sources.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err("已取消历史查询。".into());
        }
        let remaining = PAGE_SCAN_TIME.saturating_sub(started.elapsed())
            / (sources.len() - position).max(1) as u32;
        let child = gio::Cancellable::new();
        let watcher = child.clone();
        let handler = cancel.connect_cancelled(move |_| watcher.cancel());
        let result = match source {
            model::Source::Local(root) => {
                let root = root.clone();
                let request = request.clone();
                let after = after.map(|cursor| cursor.key.clone());
                let cancellation = Cancellation::default();
                let watcher = cancellation.clone();
                let local_handler = child.connect_cancelled(move |_| watcher.cancel());
                let result = glib::future_with_timeout(
                    remaining,
                    gio::spawn_blocking(move || {
                        let store = Store::from_environment().map_err(|e| e.to_string())?;
                        let mut ranker = Ranker::new(&request, after);
                        let visit = local::visit(
                            &store,
                            space,
                            root,
                            &request,
                            &cancellation,
                            &mut |candidate| ranker.push(candidate),
                        )?;
                        Ok::<_, String>((ranker.best, visit))
                    }),
                )
                .await;
                child.cancel();
                if let Some(handler) = local_handler {
                    child.disconnect_cancelled(handler);
                }
                match result {
                    Ok(Ok(result)) => result,
                    Ok(Err(_)) => Err("本地历史查询线程失败。".into()),
                    Err(_) => Err("本地历史查询达到时间上限。".into()),
                }
            }
            model::Source::Sftp(root) => {
                let mut local_ranker = Ranker::new(request, after.map(|cursor| cursor.key.clone()));
                let result = glib::future_with_timeout(
                    remaining,
                    remote_sources::history::visit(
                        space,
                        root,
                        parent,
                        request,
                        &child,
                        &mut |candidate| local_ranker.push(candidate),
                    ),
                )
                .await;
                match result {
                    Ok(result) => result.map(|visit| (local_ranker.best, visit)),
                    Err(_) => Err("远程历史查询达到时间上限。".into()),
                }
            }
        };
        child.cancel();
        if let Some(handler) = handler {
            cancel.disconnect_cancelled(handler);
        }
        match result {
            Ok((rows, visit)) => {
                for row in rows {
                    ranker.push(row.candidate)
                }
                coverage.push(Coverage {
                    source: source.clone(),
                    observed: visit.observed,
                    partial: visit.partial,
                    git_partial: visit.git_partial,
                    errors: visit.errors,
                })
            }
            Err(error) => coverage.push(Coverage {
                source: source.clone(),
                observed: 0,
                partial: true,
                git_partial: false,
                errors: vec![error],
            }),
        }
    }
    if cancel.is_cancelled() {
        return Err("已取消历史查询。".into());
    }
    let authorized = model::sources(space).await?;
    if binding(request, &authorized) != expected {
        return Err(PageError::CursorInvalidated);
    }
    let partial = coverage
        .iter()
        .any(|c| c.partial || c.git_partial || !c.errors.is_empty());
    let next = if !partial && ranker.best.len() > PAGE_SIZE {
        Some(Cursor {
            space,
            binding: after
                .map(|cursor| cursor.binding.clone())
                .unwrap_or_else(|| Rc::new(expected)),
            key: ranker.best[PAGE_SIZE - 1].key.clone(),
        })
    } else {
        None
    };
    ranker.best.truncate(PAGE_SIZE);
    Ok(Page {
        hits: ranker
            .best
            .into_iter()
            .map(|row| row.candidate.hit)
            .collect(),
        next,
        coverage,
        partial,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        knowledge_ui::source_browser::catalog::FileCategory, remote_location::RemoteLocation,
    };
    use std::os::unix::ffi::OsStringExt;
    fn candidate(source: &str, name: &str, seconds: u64) -> Candidate {
        let root = RemoteLocation::parse(&format!("sftp://alice@host.example/{source}"))
            .unwrap()
            .unwrap();
        let target = root.child(std::ffi::OsStr::new(name)).unwrap();
        Candidate {
            relative: PathBuf::from(name),
            hit: model::Hit {
                source: model::Source::Sftp(root.clone()),
                target: model::Target::Sftp { root, target },
                name: name.into(),
                relative: name.into(),
                detail: String::new(),
                line: None,
                modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)),
                bytes: Some(1),
                kind: FileCategory::Markdown,
                git_tracked: false,
                rank: 0,
                mark: model::Mark::default(),
                project_mark: model::Mark::default(),
                stale: false,
            },
        }
    }
    #[test]
    fn oldest_page_finds_ancient_file_beyond_recent_inventory_and_keeps_only_25() {
        let request = Request {
            oldest: true,
            ..Request::default()
        };
        let mut ranker = Ranker::new(&request, None);
        for i in (0..20_025).rev() {
            ranker.push(candidate("root", &format!("{i:05}.md"), i));
            assert!(ranker.best.len() <= 25);
        }
        assert_eq!(ranker.best[0].candidate.hit.name, "00000.md");
        assert_eq!(ranker.best[23].candidate.hit.name, "00023.md");
        let after = ranker.best[23].key.clone();
        let mut second = Ranker::new(&request, Some(after));
        for i in (0..20_025).rev() {
            second.push(candidate("root", &format!("{i:05}.md"), i));
        }
        assert_eq!(second.best[0].candidate.hit.name, "00024.md");
    }
    #[test]
    fn equal_times_use_source_and_lossless_relative_exclusive_ties() {
        let request = Request::default();
        let mut ranker = Ranker::new(&request, None);
        for source in ["b", "a"] {
            for name in ["z.md", "a.md"] {
                ranker.push(candidate(source, name, 10));
            }
        }
        let expected = ranker
            .best
            .iter()
            .map(|row| row.key.clone())
            .collect::<Vec<_>>();
        assert!(
            expected
                .windows(2)
                .all(|pair| pair[0].compare(&pair[1], false) == Ordering::Less)
        );
        let mut next = Ranker::new(&request, Some(expected[1].clone()));
        for source in ["a", "b"] {
            for name in ["a.md", "z.md"] {
                next.push(candidate(source, name, 10));
            }
        }
        assert_eq!(next.best.len(), 2);
        assert!(next.best[0].key == expected[2]);
        let mut raw = candidate("a", "raw.md", 10);
        raw.relative = PathBuf::from(std::ffi::OsString::from_vec(b"raw-\xff.md".to_vec()));
        assert_eq!(Key::of(&raw).relative, b"raw-\xff.md");
    }
    #[test]
    fn normalized_path_filters_and_tracked_mode_do_not_search_snippets() {
        let request = Request {
            query: "dir: FOLDER\\Report".into(),
            ..Request::default()
        };
        let mut c = candidate("root", "report.md", 3);
        c.relative = "folder/REPORT.md".into();
        c.hit.git_tracked = true;
        let mut ranker = Ranker::new(&request, None);
        ranker.push(c.clone());
        assert_eq!(ranker.best.len(), 1);
        let mut default = Ranker::new(&Request::default(), None);
        default.push(c.clone());
        assert!(default.best.is_empty());
        let mut tracked = Ranker::new(
            &Request {
                tracked: true,
                ..Request::default()
            },
            None,
        );
        tracked.push(c);
        assert_eq!(tracked.best.len(), 1);
    }
    #[test]
    fn stale_cursor_errors_are_typed_and_read_failures_remain_retryable() {
        let directory = std::env::temp_dir().join(format!(
            "jwm-cursor-errors-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        let store = Store::at(&directory).unwrap();
        let first_space = store.create_space("first").unwrap();
        let second_space = store.create_space("second").unwrap();
        let request = Request::default();
        let source = candidate("root", "a.md", 1).hit.source;
        let cursor = Cursor {
            space: first_space,
            binding: Rc::new(binding(&request, std::slice::from_ref(&source))),
            key: Key::of(&candidate("root", "a.md", 1)),
        };
        assert!(
            cursor_binding(
                first_space,
                &request,
                std::slice::from_ref(&source),
                Some(&cursor)
            )
            .is_ok()
        );
        assert!(matches!(
            cursor_binding(first_space, &request, &[], Some(&cursor)),
            Err(PageError::CursorInvalidated)
        ));
        assert!(matches!(
            cursor_binding(
                first_space,
                &Request {
                    oldest: true,
                    ..request.clone()
                },
                std::slice::from_ref(&source),
                Some(&cursor)
            ),
            Err(PageError::CursorInvalidated)
        ));
        assert!(matches!(
            cursor_binding(second_space, &request, &[source], Some(&cursor)),
            Err(PageError::CursorInvalidated)
        ));
        assert!(matches!(
            PageError::from("connection offline".to_string()),
            PageError::Other(_)
        ));
        drop(store);
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn cursor_binding_detects_replaced_local_identity_removed_root_and_request_changes() {
        let request = Request::default();
        let root = model::Source::Local(jwm_knowledge::store::Root {
            path: "/reports".into(),
            identity: vec![1; 29],
        });
        let old = binding(&request, std::slice::from_ref(&root));
        assert_ne!(old, binding(&request, &[]));
        let replacement = model::Source::Local(jwm_knowledge::store::Root {
            path: "/reports".into(),
            identity: vec![2; 29],
        });
        assert_ne!(old, binding(&request, &[replacement]));
        assert_ne!(
            old,
            binding(
                &Request {
                    oldest: true,
                    ..request
                },
                &[root]
            )
        );
    }
}
