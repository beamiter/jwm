//! Authorized inventory and queries over local and saved SFTP knowledge sources.

use super::{
    remote_sources::search as remote_search,
    source_browser::catalog::{self, FileCategory, SourceFile},
};
use crate::remote_location::RemoteLocation;
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{Cancellation, open_indexed_preview, validate_indexed_regular};
use jwm_knowledge::store::{AssetLabel, RemoteMark, Root, SourceMark, SpaceId, Store};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    io::Read,
    path::Path,
    rc::Rc,
    time::{Duration, Instant, SystemTime},
};

const MAX_HITS: usize = 20_000;
const MAX_CONTENT_FILES: usize = 1_500;
const MAX_CONTENT_BYTES: usize = 2 * 1024 * 1024;
const MAX_SCAN_TIME: Duration = Duration::from_secs(180);
const MAX_CACHED_ROOTS: usize = 20;
const MAX_CACHED_HITS: usize = 20_000;

pub(super) const KINDS: &[(&str, &str)] = &[
    ("all", "全部类型"),
    ("document", "文档与报告"),
    ("html", "HTML 报告"),
    ("canvas", "Canvas / TSX"),
    ("markdown", "Markdown"),
    ("text", "文本"),
    ("pdf", "PDF"),
    ("code", "代码与配置"),
    ("log", "日志"),
    ("table", "表格"),
    ("image", "图片"),
    ("video", "视频"),
    ("audio", "音频"),
];

pub(super) const MARKS: &[(&str, &str)] = &[
    ("all", "全部标记"),
    ("starred", "仅星标"),
    ("important", "重点跟进"),
    ("todo", "待复盘"),
    ("noted", "有备注"),
    ("done", "已归档"),
];

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(super) enum MarkFilter {
    #[default]
    All,
    Starred,
    Important,
    Todo,
    Noted,
    Done,
}

impl MarkFilter {
    pub fn from_id(id: &str) -> Self {
        match id {
            "starred" => Self::Starred,
            "important" => Self::Important,
            "todo" => Self::Todo,
            "noted" => Self::Noted,
            "done" => Self::Done,
            _ => Self::All,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Starred => "starred",
            Self::Important => "important",
            Self::Todo => "todo",
            Self::Noted => "noted",
            Self::Done => "done",
        }
    }

    fn matches(self, file: &Mark, project: &Mark) -> bool {
        match self {
            Self::All => true,
            Self::Starred => file.starred || project.starred,
            Self::Noted => !file.note.is_empty() || !project.note.is_empty(),
            Self::Important => {
                file.label == AssetLabel::Important || project.label == AssetLabel::Important
            }
            Self::Todo => file.label == AssetLabel::Todo || project.label == AssetLabel::Todo,
            Self::Done => file.label == AssetLabel::Done || project.label == AssetLabel::Done,
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct Mark {
    pub starred: bool,
    pub label: AssetLabel,
    pub note: String,
}

impl From<&SourceMark> for Mark {
    fn from(value: &SourceMark) -> Self {
        Self {
            starred: value.starred,
            label: value.label,
            note: value.note.clone(),
        }
    }
}

impl From<&RemoteMark> for Mark {
    fn from(value: &RemoteMark) -> Self {
        Self {
            starred: value.starred,
            label: value.label,
            note: value.note.clone(),
        }
    }
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(super) enum Mode {
    #[default]
    Filename,
    Content,
}

#[derive(Clone, Default, Eq, PartialEq)]
pub(super) enum Scope {
    #[default]
    All,
    Local,
    Sftp,
    Source(String),
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(super) enum Sort {
    #[default]
    Recent,
    Oldest,
    Name,
    Size,
    Priority,
}

#[derive(Clone)]
pub(super) struct Request {
    pub query: String,
    pub mode: Mode,
    pub scope: Scope,
    pub kind: String,
    pub tracked: bool,
    pub case_sensitive: bool,
    pub sort: Sort,
    pub mark: MarkFilter,
}

impl Default for Request {
    fn default() -> Self {
        Self {
            query: String::new(),
            mode: Mode::Filename,
            scope: Scope::All,
            kind: "all".into(),
            tracked: false,
            case_sensitive: false,
            sort: Sort::Recent,
            mark: MarkFilter::All,
        }
    }
}

#[derive(Clone, Eq, PartialEq)]
pub(super) enum Source {
    Local(Root),
    Sftp(RemoteLocation),
}

impl Source {
    /// Keys are stable lossless URI identities, not labels shown to the user.
    pub fn key(&self) -> String {
        match self {
            Self::Local(root) => gio::File::for_path(&root.path).uri().into(),
            Self::Sftp(root) => root.uri(),
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Local(root) => format!(
                "本地 · {}",
                jwm_file_core::display_native_name(root.path.as_os_str())
            ),
            Self::Sftp(root) => format!("SSH · {}", root.label()),
        }
    }

    fn matches(&self, scope: &Scope) -> bool {
        match scope {
            Scope::All => true,
            Scope::Local => matches!(self, Self::Local(_)),
            Scope::Sftp => matches!(self, Self::Sftp(_)),
            Scope::Source(key) => &self.key() == key,
        }
    }
}

#[derive(Clone)]
pub(super) enum Target {
    Local {
        root: Root,
        file: SourceFile,
    },
    Sftp {
        root: RemoteLocation,
        target: RemoteLocation,
    },
}

impl Target {
    pub fn key(&self) -> String {
        match self {
            Self::Local { file, .. } => gio::File::for_path(&file.full).uri().into(),
            Self::Sftp { target, .. } => target.uri(),
        }
    }
}

#[derive(Clone)]
pub(super) struct Hit {
    pub source: Source,
    pub target: Target,
    pub name: String,
    pub relative: String,
    pub detail: String,
    pub line: Option<usize>,
    pub modified: Option<SystemTime>,
    pub bytes: Option<u64>,
    pub kind: FileCategory,
    pub git_tracked: bool,
    pub rank: u8,
    pub mark: Mark,
    pub project_mark: Mark,
    pub stale: bool,
}

pub(super) struct Coverage {
    pub source: Source,
    pub observed: usize,
    pub content_files: usize,
    pub partial: bool,
    pub git_partial: bool,
    pub errors: Vec<String>,
    pub stale: bool,
}

impl Coverage {
    fn new(source: Source) -> Self {
        Self {
            source,
            observed: 0,
            content_files: 0,
            partial: false,
            git_partial: false,
            errors: Vec::new(),
            stale: false,
        }
    }
}

#[derive(Default)]
pub(super) struct Outcome {
    pub hits: Vec<Hit>,
    pub coverage: Vec<Coverage>,
    pub truncated: bool,
}

#[derive(Clone, Default)]
pub(super) struct Cache {
    entries: Rc<RefCell<VecDeque<CachedInventory>>>,
}

#[derive(Clone)]
struct CachedInventory {
    root: String,
    tracked: bool,
    hits: Vec<remote_search::Hit>,
    observed: usize,
    partial: bool,
    git_partial: bool,
    saved: Instant,
}

impl Cache {
    #[cfg(test)]
    pub fn clear(&self) {
        self.entries.borrow_mut().clear();
    }

    fn retain(&self, sources: &[Source]) {
        let roots = sources
            .iter()
            .filter_map(|source| match source {
                Source::Sftp(root) => Some(root.uri()),
                _ => None,
            })
            .collect::<HashSet<_>>();
        self.entries
            .borrow_mut()
            .retain(|entry| roots.contains(&entry.root));
    }

    fn remember(&self, root: &RemoteLocation, tracked: bool, outcome: &remote_search::Outcome) {
        if !outcome.failures.is_empty() {
            return;
        }
        let uri = root.uri();
        let mut entries = self.entries.borrow_mut();
        entries.retain(|entry| entry.root != uri || entry.tracked != tracked);
        entries.push_back(CachedInventory {
            root: uri,
            tracked,
            hits: outcome.hits.clone(),
            observed: outcome.observed,
            partial: outcome.truncated,
            git_partial: outcome.git_partial,
            saved: Instant::now(),
        });
        while entries.len() > MAX_CACHED_ROOTS
            || entries.iter().map(|entry| entry.hits.len()).sum::<usize>() > MAX_CACHED_HITS
        {
            entries.pop_front();
        }
    }

    fn restore(
        &self,
        root: &RemoteLocation,
        tracked: bool,
    ) -> Option<(remote_search::Outcome, u64)> {
        let entries = self.entries.borrow();
        let entry = entries
            .iter()
            .find(|entry| entry.root == root.uri() && entry.tracked == tracked)?;
        Some((
            remote_search::Outcome {
                hits: entry.hits.clone(),
                observed: entry.observed,
                content_files: 0,
                truncated: entry.partial,
                failures: Vec::new(),
                git_partial: entry.git_partial,
            },
            entry.saved.elapsed().as_secs(),
        ))
    }
}

pub(super) async fn sources(space: SpaceId) -> Result<Vec<Source>, String> {
    gio::spawn_blocking(move || {
        let store = Store::from_environment().map_err(|error| error.to_string())?;
        let mut sources = store
            .roots(space)
            .map_err(|error| error.to_string())?
            .into_iter()
            .map(Source::Local)
            .collect::<Vec<_>>();
        for uri in store
            .remote_sources(space)
            .map_err(|error| error.to_string())?
        {
            if let Some(Ok(root @ RemoteLocation::Sftp { .. })) = RemoteLocation::parse(&uri) {
                sources.push(Source::Sftp(root));
            }
        }
        Ok(sources)
    })
    .await
    .map_err(|_| "无法读取知识库来源。".to_owned())?
}

/// Filename mode with an empty query loads the merged default inventory.
/// Every result retains the exact source grant and local file witnesses needed
/// by the regular preview path. Partial/offline sources remain in coverage.
#[cfg(test)]
pub(super) async fn scan(
    space: SpaceId,
    parent: &gtk::ApplicationWindow,
    request: &Request,
    cancel: &gio::Cancellable,
) -> Result<Outcome, String> {
    scan_with_cache(space, parent, request, cancel, &Cache::default()).await
}

pub(super) async fn scan_with_cache(
    space: SpaceId,
    parent: &gtk::ApplicationWindow,
    request: &Request,
    cancel: &gio::Cancellable,
    cache: &Cache,
) -> Result<Outcome, String> {
    if request.query.len() > 4096 || !KINDS.iter().any(|(kind, _)| *kind == request.kind) {
        return Err("统一检索条件无效。".into());
    }
    if request.mode == Mode::Content && request.query.trim().is_empty() {
        return Err("请输入正文关键词。".into());
    }
    let mut outcome = Outcome::default();
    let source_list = sources(space).await?;
    cache.retain(&source_list);
    let remote_marks = gio::spawn_blocking(move || Store::from_environment()?.remote_marks(space))
        .await
        .map_err(|_| "无法读取资料标记。".to_owned())?
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|mark| ((mark.root.clone(), mark.uri.clone()), mark))
        .collect::<HashMap<_, _>>();
    let started = Instant::now();
    let mut selected = false;
    for source in source_list
        .into_iter()
        .filter(|source| source.matches(&request.scope))
    {
        selected = true;
        if cancel.is_cancelled() {
            return Err("已取消统一检索。".into());
        }
        let Some(remaining) = MAX_SCAN_TIME.checked_sub(started.elapsed()) else {
            if let Source::Sftp(root) = &source
                && let Ok((hits, coverage)) = remote_with_cache(
                    root,
                    &source,
                    request,
                    Err("统一检索达到本次时间上限。".into()),
                    &remote_marks,
                    cache,
                )
            {
                outcome.hits.extend(hits);
                outcome.coverage.push(coverage);
                outcome.truncated = true;
                continue;
            }
            let mut coverage = Coverage::new(source);
            coverage.partial = true;
            coverage.errors.push("统一检索达到本次时间上限。".into());
            outcome.coverage.push(coverage);
            outcome.truncated = true;
            continue;
        };
        let result = match &source {
            Source::Local(root) => {
                let root = root.clone();
                let request = request.clone();
                let cancellation = LocalCancellation::new(cancel);
                let local = cancellation.local.clone();
                let result = glib::future_with_timeout(
                    remaining,
                    gio::spawn_blocking(move || scan_local(space, root, request, &local)),
                )
                .await;
                drop(cancellation);
                match result {
                    Ok(result) => result
                        .map_err(|_| "读取本地来源失败。".to_owned())
                        .and_then(|result| result),
                    Err(_) => Err("本地来源达到本次检索时间上限。".into()),
                }
            }
            Source::Sftp(root) => {
                let cancellation = RemoteCancellation::new(cancel);
                let remote = remote_search::Request {
                    // Filename mode also searches saved notes. Load the bounded
                    // inventory first so a note-only match is not discarded by
                    // the transport's path query before marks are joined.
                    query: if request.mode == Mode::Filename {
                        String::new()
                    } else {
                        request.query.trim().to_owned()
                    },
                    mode: if request.mode == Mode::Content {
                        remote_search::Mode::Content
                    } else {
                        remote_search::Mode::Filename
                    },
                    case_sensitive: request.case_sensitive,
                    kind: if request.mode == Mode::Filename {
                        "all".into()
                    } else {
                        request.kind.clone()
                    },
                    tracked_only: request.tracked,
                };
                let live = match glib::future_with_timeout(
                    remaining,
                    remote_search::scan_inventory(
                        vec![root.clone()],
                        parent,
                        &remote,
                        &cancellation.child,
                    ),
                )
                .await
                {
                    Ok(result) => result,
                    Err(_) => Err("远程来源达到本次检索时间上限。".into()),
                };
                if cancel.is_cancelled() {
                    return Err("已取消统一检索。".into());
                }
                remote_with_cache(root, &source, request, live, &remote_marks, cache)
            }
        };
        match result {
            Ok((hits, coverage)) => {
                outcome.hits.extend(hits);
                outcome.truncated |= coverage.partial || coverage.git_partial;
                outcome.coverage.push(coverage);
                if outcome.hits.len() > MAX_HITS {
                    sort_hits(&mut outcome.hits, request.sort);
                    outcome.hits.truncate(MAX_HITS);
                    outcome.truncated = true;
                }
            }
            Err(error) if cancel.is_cancelled() => return Err(error),
            Err(error) => {
                let mut coverage = Coverage::new(source);
                coverage.partial = true;
                coverage.errors.push(error);
                outcome.coverage.push(coverage);
            }
        }
    }
    if !selected && matches!(request.scope, Scope::Source(_)) {
        return Err("所选来源已从当前空间移除。".into());
    }
    // Grants can be removed while a long remote read is in flight. Drop hits
    // from removed sources before publication, even though preview also checks.
    let authorized = sources(space).await?;
    outcome.hits.retain(|hit| authorized.contains(&hit.source));
    for coverage in &mut outcome.coverage {
        if !authorized.contains(&coverage.source) {
            coverage.partial = true;
            coverage.errors.push("此来源在查询期间已移除。".into());
        }
    }
    let mut seen = HashSet::new();
    outcome.hits.retain(|hit| seen.insert(hit.target.key()));
    sort_hits(&mut outcome.hits, request.sort);
    if outcome.hits.len() > MAX_HITS {
        outcome.hits.truncate(MAX_HITS);
        outcome.truncated = true;
    }
    Ok(outcome)
}

fn remote_with_cache(
    root: &RemoteLocation,
    source: &Source,
    request: &Request,
    live: Result<remote_search::Outcome, String>,
    remote_marks: &HashMap<(String, String), RemoteMark>,
    cache: &Cache,
) -> Result<(Vec<Hit>, Coverage), String> {
    if request.mode == Mode::Filename {
        if let Ok(remote) = &live {
            cache.remember(root, request.tracked, remote);
        }
        let error = match &live {
            Ok(remote) if remote.observed == 0 && !remote.failures.is_empty() => {
                Some(remote.failures.join("；"))
            }
            Err(error) => Some(error.clone()),
            _ => None,
        };
        if let Some(error) = error
            && let Some((remote, seconds)) = cache.restore(root, request.tracked)
        {
            return Ok(remote_result(
                source,
                request,
                remote,
                remote_marks,
                Some((error, seconds)),
            ));
        }
    }
    live.map(|remote| remote_result(source, request, remote, remote_marks, None))
}

fn remote_result(
    source: &Source,
    request: &Request,
    remote: remote_search::Outcome,
    remote_marks: &HashMap<(String, String), RemoteMark>,
    stale: Option<(String, u64)>,
) -> (Vec<Hit>, Coverage) {
    let is_stale = stale.is_some();
    let mut coverage = Coverage {
        source: source.clone(),
        observed: remote.observed,
        content_files: remote.content_files,
        partial: remote.truncated || !remote.failures.is_empty() || is_stale,
        git_partial: remote.git_partial,
        errors: remote.failures,
        stale: is_stale,
    };
    if let Some((error, age)) = stale {
        coverage.errors.push(format!(
            "来源离线，显示本会话 {age} 秒前的文件列表快照。{error}"
        ));
    }
    let hits = remote
        .hits
        .into_iter()
        .filter_map(|hit| {
            let kind = FileCategory::of_path(remote_path(&hit.target))
                .or(request.tracked.then_some(FileCategory::Code))?;
            if !kind_matches(&request.kind, kind, remote_path(&hit.target)) {
                return None;
            }
            let mark = remote_marks
                .get(&(hit.root.uri(), hit.target.uri()))
                .map(Mark::from)
                .unwrap_or_default();
            let project = remote_project(&hit.root, &hit.target);
            let project_mark = project
                .as_ref()
                .and_then(|project| remote_marks.get(&(hit.root.uri(), project.uri())))
                .map(Mark::from)
                .unwrap_or_default();
            if !request.mark.matches(&mark, &project_mark) {
                return None;
            }
            let rank = if request.mode == Mode::Filename {
                filename_rank(
                    request,
                    &hit.name,
                    &hit.relative,
                    &hit.target.uri(),
                    &mark,
                    &project_mark,
                )?
            } else {
                hit.rank
            };
            Some(Hit {
                source: source.clone(),
                target: Target::Sftp {
                    root: hit.root,
                    target: hit.target,
                },
                name: hit.name,
                relative: hit.relative,
                detail: if is_stale {
                    "离线文件列表快照 · 打开时重新核对来源".into()
                } else {
                    hit.detail
                },
                line: if is_stale { None } else { hit.line },
                modified: hit.modified,
                bytes: hit.bytes,
                kind,
                git_tracked: request.tracked,
                rank,
                mark,
                project_mark,
                stale: is_stale,
            })
        })
        .collect();
    (hits, coverage)
}

struct LocalCancellation {
    caller: gio::Cancellable,
    handler: Option<gio::CancelledHandlerId>,
    local: Cancellation,
}

struct RemoteCancellation {
    caller: gio::Cancellable,
    child: gio::Cancellable,
    handler: Option<gio::CancelledHandlerId>,
}

impl RemoteCancellation {
    fn new(caller: &gio::Cancellable) -> Self {
        let child = gio::Cancellable::new();
        if caller.is_cancelled() {
            child.cancel();
        }
        let watcher = child.clone();
        let handler = caller.connect_cancelled(move |_| watcher.cancel());
        Self {
            caller: caller.clone(),
            child,
            handler,
        }
    }
}

impl Drop for RemoteCancellation {
    fn drop(&mut self) {
        self.child.cancel();
        if let Some(handler) = self.handler.take() {
            self.caller.disconnect_cancelled(handler);
        }
    }
}

impl LocalCancellation {
    fn new(caller: &gio::Cancellable) -> Self {
        let local = Cancellation::default();
        if caller.is_cancelled() {
            local.cancel();
        }
        let watcher = local.clone();
        let handler = caller.connect_cancelled(move |_| watcher.cancel());
        Self {
            caller: caller.clone(),
            handler,
            local,
        }
    }
}

impl Drop for LocalCancellation {
    fn drop(&mut self) {
        self.local.cancel();
        if let Some(handler) = self.handler.take() {
            self.caller.disconnect_cancelled(handler);
        }
    }
}

fn scan_local(
    space: SpaceId,
    root: Root,
    request: Request,
    cancel: &Cancellation,
) -> Result<(Vec<Hit>, Coverage), String> {
    let store = Store::from_environment().map_err(|error| error.to_string())?;
    scan_local_with_store(&store, space, root, request, cancel)
}

fn scan_local_with_store(
    store: &Store,
    space: SpaceId,
    root: Root,
    request: Request,
    cancel: &Cancellation,
) -> Result<(Vec<Hit>, Coverage), String> {
    if !store
        .roots(space)
        .map_err(|error| error.to_string())?
        .contains(&root)
    {
        return Err("本地来源已移除。".into());
    }
    let collected = store
        .documents(space, None)
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|document| (document.path, document.id))
        .collect::<Vec<_>>();
    let marks = store
        .source_marks(space)
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|mark| (mark.path.clone(), mark))
        .collect::<HashMap<_, _>>();
    let files = catalog::scan_roots(std::slice::from_ref(&root), &collected, cancel)
        .map_err(|_| "已取消本地来源检索。".to_owned())?;
    let source = Source::Local(root.clone());
    let mut coverage = Coverage::new(source.clone());
    coverage.observed = files.files.len();
    coverage.partial = files.truncated;
    coverage.git_partial = files.git_partial;
    let mut hits = Vec::new();
    let needle = remote_search::fold(request.query.trim(), request.case_sensitive);
    let started = Instant::now();
    for mut file in files.files {
        cancel
            .check()
            .map_err(|_| "已取消本地来源检索。".to_owned())?;
        if started.elapsed() >= MAX_SCAN_TIME {
            coverage.partial = true;
            coverage.errors.push("本地来源达到检索时间上限。".into());
            break;
        }
        if file.git_tracked != request.tracked
            || !kind_matches(&request.kind, file.category, &file.relative)
        {
            continue;
        }
        if let Some(mark) = marks.get(&file.full) {
            file.mark = mark.clone();
        }
        if let Some(mark) = catalog::project_path(&file).and_then(|project| marks.get(&project)) {
            file.project_mark = mark.clone();
        }
        let mark = Mark::from(&file.mark);
        let project_mark = Mark::from(&file.project_mark);
        if !request.mark.matches(&mark, &project_mark) {
            continue;
        }
        let name = file
            .relative
            .file_name()
            .map(jwm_file_core::display_native_name)
            .unwrap_or_default();
        let relative = jwm_file_core::display_native_name(file.relative.as_os_str());
        let (rank, line, detail) = if request.mode == Mode::Filename {
            let Some(rank) = filename_rank(
                &request,
                &name,
                &relative,
                &jwm_file_core::display_native_name(file.full.as_os_str()),
                &mark,
                &project_mark,
            ) else {
                continue;
            };
            (
                rank,
                None,
                if request.tracked {
                    "Git 跟踪 · 文件名或路径匹配".into()
                } else {
                    "文件名或路径匹配".into()
                },
            )
        } else {
            if !content_path(&file.relative) || file.bytes > MAX_CONTENT_BYTES as u64 {
                continue;
            }
            if coverage.content_files >= MAX_CONTENT_FILES {
                coverage.partial = true;
                coverage
                    .errors
                    .push("正文检索达到 1500 份文件上限。".into());
                break;
            }
            coverage.content_files += 1;
            match read_local_hit(&file, &needle, request.case_sensitive, cancel) {
                Ok(Some((line, snippet))) => (0, Some(line), format!("第 {line} 行 · {snippet}")),
                Ok(None) => continue,
                Err(error) => {
                    coverage.partial = true;
                    if coverage.errors.len() < 12 {
                        coverage.errors.push(format!("{relative} · {error}"));
                    }
                    continue;
                }
            }
        };
        hits.push(Hit {
            source: source.clone(),
            name,
            relative,
            detail,
            line,
            modified: Some(file.modified),
            bytes: Some(file.bytes),
            kind: file.category,
            git_tracked: file.git_tracked,
            rank,
            mark,
            project_mark,
            stale: false,
            target: Target::Local {
                root: root.clone(),
                file,
            },
        });
    }
    Ok((hits, coverage))
}

fn content_path(path: &Path) -> bool {
    remote_search::is_content_path(path)
        || path.extension().is_some_and(|extension| {
            ["csv", "tsv", "log", "out", "err"]
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
}

fn read_local_hit(
    file: &SourceFile,
    needle: &str,
    case_sensitive: bool,
    cancel: &Cancellation,
) -> Result<Option<(usize, String)>, String> {
    let input = open_indexed_preview(
        &file.root,
        file.root_identity,
        &file.relative,
        file.parent_identity,
        file.identity,
        cancel,
    )
    .map_err(|error| error.to_string())?;
    let mut bytes = Vec::with_capacity(file.bytes.min(MAX_CONTENT_BYTES as u64) as usize);
    input
        .clone_input()
        .map_err(|error| error.to_string())?
        .take(MAX_CONTENT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    input.verify(cancel).map_err(|error| error.to_string())?;
    validate_indexed_regular(
        &file.root,
        file.root_identity,
        &file.relative,
        file.parent_identity,
        file.identity,
        cancel,
    )
    .map_err(|error| error.to_string())?;
    if bytes.len() > MAX_CONTENT_BYTES {
        return Ok(None);
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok(None);
    };
    for (index, line) in text.lines().enumerate() {
        if remote_search::fold(line, case_sensitive).contains(needle) {
            return Ok(Some((
                index + 1,
                remote_search::snippet(line, needle, case_sensitive),
            )));
        }
    }
    Ok(None)
}

fn remote_path(location: &RemoteLocation) -> &Path {
    match location {
        RemoteLocation::Sftp { path, .. } => path,
        RemoteLocation::Docker(location) => &location.path,
    }
}

fn remote_project(root: &RemoteLocation, target: &RemoteLocation) -> Option<RemoteLocation> {
    let relative = remote_path(target).strip_prefix(remote_path(root)).ok()?;
    if relative.components().count() < 2 {
        return Some(root.clone());
    }
    root.child(relative.components().next()?.as_os_str())
}

fn filename_rank(
    request: &Request,
    name: &str,
    relative: &str,
    full: &str,
    mark: &Mark,
    project: &Mark,
) -> Option<u8> {
    let needle = remote_search::fold(request.query.trim(), request.case_sensitive);
    let path_needle = needle.trim_start_matches("dir:").replace('\\', "/");
    let haystack = remote_search::fold(
        &format!("{relative}\n{full}\n{}\n{}", mark.note, project.note),
        request.case_sensitive,
    );
    if !haystack.contains(&path_needle) {
        return None;
    }
    let name = remote_search::fold(name, request.case_sensitive);
    Some(if name == needle {
        0
    } else if name.contains(&needle) {
        1
    } else {
        2
    })
}

fn kind_matches(kind: &str, category: FileCategory, path: &Path) -> bool {
    kind == "all"
        || kind == category.id()
        || (kind == "document"
            && matches!(
                category,
                FileCategory::Html
                    | FileCategory::Markdown
                    | FileCategory::Text
                    | FileCategory::Pdf
            ))
        || (kind == "code" && remote_search::kind_matches("code", path))
}

pub(super) fn sort_hits(hits: &mut [Hit], order: Sort) {
    hits.sort_by(|left, right| {
        left.rank
            .cmp(&right.rank)
            .then_with(|| match order {
                Sort::Recent => right.modified.cmp(&left.modified),
                Sort::Oldest => left.modified.cmp(&right.modified),
                Sort::Name => left.name.to_lowercase().cmp(&right.name.to_lowercase()),
                Sort::Size => right.bytes.cmp(&left.bytes),
                Sort::Priority => (right.mark.starred || right.project_mark.starred)
                    .cmp(&(left.mark.starred || left.project_mark.starred))
                    .then_with(|| right.modified.cmp(&left.modified)),
            })
            .then_with(|| left.target.key().cmp(&right.target.key()))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_knowledge::store::{RemoteMarkTarget, SourceMarkPatch};
    use std::{fs, path::PathBuf};

    #[test]
    fn offline_inventory_is_explicitly_stale_scoped_and_never_reused_for_body_search() {
        let root = RemoteLocation::parse("sftp://alice@host.example/reports")
            .unwrap()
            .unwrap();
        let target = root.child(std::ffi::OsStr::new("evidence.md")).unwrap();
        let source = Source::Sftp(root.clone());
        let cache = Cache::default();
        let request = Request::default();
        let live = remote_search::Outcome {
            hits: vec![remote_search::Hit {
                root: root.clone(),
                target,
                name: "evidence.md".into(),
                relative: "evidence.md".into(),
                detail: "file metadata".into(),
                line: None,
                modified: None,
                rank: 0,
                bytes: Some(12),
            }],
            observed: 1,
            ..remote_search::Outcome::default()
        };
        let (fresh, status) =
            remote_with_cache(&root, &source, &request, Ok(live), &HashMap::new(), &cache).unwrap();
        assert_eq!(fresh.len(), 1);
        assert!(!status.stale);
        let (offline, status) = remote_with_cache(
            &root,
            &source,
            &request,
            Err("connection closed".into()),
            &HashMap::new(),
            &cache,
        )
        .unwrap();
        assert_eq!(offline.len(), 1);
        assert!(status.stale && status.partial);
        assert!(status.errors.iter().any(|error| error.contains("来源离线")));
        assert!(offline[0].line.is_none());
        assert!(offline[0].detail.starts_with("离线文件列表快照"));
        let body = Request {
            query: "file metadata".into(),
            mode: Mode::Content,
            ..Request::default()
        };
        assert!(
            remote_with_cache(
                &root,
                &source,
                &body,
                Err("offline".into()),
                &HashMap::new(),
                &cache
            )
            .is_err()
        );
        let tracked = Request {
            tracked: true,
            ..Request::default()
        };
        assert!(
            remote_with_cache(
                &root,
                &source,
                &tracked,
                Err("offline".into()),
                &HashMap::new(),
                &cache
            )
            .is_err()
        );
        cache.retain(&[]);
        assert!(
            cache.restore(&root, false).is_none(),
            "revoked source cache is discarded"
        );
        cache.clear();
    }

    #[test]
    fn offline_inventory_cache_bounds_the_number_of_saved_roots() {
        let cache = Cache::default();
        for index in 0..MAX_CACHED_ROOTS + 1 {
            let root = RemoteLocation::parse(&format!("sftp://alice@host.example/root-{index}"))
                .unwrap()
                .unwrap();
            cache.remember(&root, false, &remote_search::Outcome::default());
        }
        assert_eq!(cache.entries.borrow().len(), MAX_CACHED_ROOTS);
        let first = RemoteLocation::parse("sftp://alice@host.example/root-0")
            .unwrap()
            .unwrap();
        assert!(cache.restore(&first, false).is_none());
    }

    #[test]
    fn local_inventory_content_and_scope_keep_verified_targets() {
        let directory = std::env::temp_dir().join(format!(
            "jwm-federated-model-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        let root_path = directory.join("source");
        fs::create_dir_all(&root_path).unwrap();
        fs::write(
            root_path.join("report.md"),
            "# Unified\nA unique BODY Evidence\n",
        )
        .unwrap();
        fs::write(root_path.join("other.txt"), "other\n").unwrap();
        let mut store = Store::at(&directory.join("knowledge")).unwrap();
        let space = store.create_space("Sources").unwrap();
        let identity = jwm_knowledge::local_source::root_identity(&root_path).unwrap();
        store
            .allow_root(space, &root_path, &identity.key_bytes())
            .unwrap();
        let root = store.roots(space).unwrap().remove(0);
        assert!(Source::Local(root.clone()).key().starts_with("file:///"));
        assert!(Source::Local(root.clone()).matches(&Scope::Local));
        assert!(!Source::Local(store.roots(space).unwrap().remove(0)).matches(&Scope::Sftp));
        let (inventory, coverage) = scan_local_with_store(
            &store,
            space,
            root.clone(),
            Request::default(),
            &Cancellation::default(),
        )
        .unwrap();
        assert_eq!(inventory.len(), 2);
        assert!(!coverage.partial);
        let request = Request {
            query: "body evidence".into(),
            mode: Mode::Content,
            ..Request::default()
        };
        let (hits, coverage) = scan_local_with_store(
            &store,
            space,
            root.clone(),
            request.clone(),
            &Cancellation::default(),
        )
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "report.md");
        assert_eq!(hits[0].line, Some(2));
        assert_eq!(coverage.content_files, 2);
        let exact = Request {
            case_sensitive: true,
            ..request
        };
        assert!(
            scan_local_with_store(&store, space, root.clone(), exact, &Cancellation::default())
                .unwrap()
                .0
                .is_empty()
        );
        store.revoke_root(space, &root.path).unwrap();
        assert!(
            scan_local_with_store(
                &store,
                space,
                root,
                Request::default(),
                &Cancellation::default()
            )
            .is_err()
        );
        assert!(kind_matches(
            "document",
            FileCategory::Markdown,
            Path::new("report.md")
        ));
        assert!(kind_matches(
            "canvas",
            FileCategory::Canvas,
            Path::new("report.tsx")
        ));
        assert!(!kind_matches(
            "video",
            FileCategory::Audio,
            Path::new("test.wav")
        ));
        assert!(content_path(Path::new("metrics.csv")));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    #[ignore = "requires isolated XDG profile, native GTK, and private loopback SFTP"]
    fn native_federated_query_merges_local_and_sftp_results() {
        gtk::init().unwrap();
        let remote_uri = std::env::var("JWM_KNOWLEDGE_SFTP_FIXTURE").expect("private SFTP fixture");
        let Some(Ok(remote @ RemoteLocation::Sftp { .. })) = RemoteLocation::parse(&remote_uri)
        else {
            panic!("SFTP fixture")
        };
        assert!(
            matches!(&remote, RemoteLocation::Sftp { server, path } if server.contains("@127.0.0.1:") && path.starts_with("/tmp"))
        );
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
        assert!(data.starts_with(std::env::temp_dir()));
        let local = data.join("federated-local");
        fs::create_dir_all(&local).unwrap();
        fs::write(
            local.join("local-report.md"),
            "# Local report\nVerified remote text.\n",
        )
        .unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Mixed sources").unwrap();
        let identity = jwm_knowledge::local_source::root_identity(&local).unwrap();
        store
            .allow_root(space, &local, &identity.key_bytes())
            .unwrap();
        store.add_remote_source(space, &remote.uri()).unwrap();
        let local_root = store.roots(space).unwrap().remove(0);
        store
            .set_source_mark(
                space,
                &local_root,
                &local.join("local-report.md"),
                SourceMarkPatch {
                    starred: Some(true),
                    note: Some("Shared review marker".into()),
                    ..SourceMarkPatch::default()
                },
            )
            .unwrap();
        store
            .set_remote_mark(
                space,
                &RemoteMarkTarget {
                    root: remote.uri(),
                    uri: remote
                        .child(std::ffi::OsStr::new("report.md"))
                        .unwrap()
                        .uri(),
                },
                SourceMarkPatch {
                    starred: Some(true),
                    note: Some("Shared review marker".into()),
                    ..SourceMarkPatch::default()
                },
            )
            .unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.FederatedSourcesAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let window = gtk::ApplicationWindow::builder().application(&app).build();
        glib::MainContext::default().block_on(async {
            let cancel = gio::Cancellable::new();
            let inventory = scan(space, &window, &Request::default(), &cancel)
                .await
                .unwrap();
            assert!(
                inventory
                    .hits
                    .iter()
                    .any(|hit| matches!(hit.target, Target::Local { .. }))
            );
            assert!(
                inventory
                    .hits
                    .iter()
                    .any(|hit| matches!(hit.target, Target::Sftp { .. }))
            );
            assert_eq!(inventory.coverage.len(), 2);
            let body = scan(
                space,
                &window,
                &Request {
                    query: "Verified remote text.".into(),
                    mode: Mode::Content,
                    ..Request::default()
                },
                &cancel,
            )
            .await
            .unwrap();
            assert!(body.hits.iter().any(|hit| hit.name == "local-report.md"));
            assert!(body.hits.iter().any(|hit| hit.name == "report.md"));
            assert!(body.hits.iter().all(|hit| hit.line.is_some()));
            let marked = scan(
                space,
                &window,
                &Request {
                    query: "Shared review marker".into(),
                    mark: MarkFilter::Starred,
                    ..Request::default()
                },
                &cancel,
            )
            .await
            .unwrap();
            assert_eq!(marked.hits.len(), 2);
            assert!(
                marked
                    .hits
                    .iter()
                    .all(|hit| hit.mark.starred && hit.mark.note == "Shared review marker")
            );
            let local_only = scan(
                space,
                &window,
                &Request {
                    scope: Scope::Local,
                    ..Request::default()
                },
                &cancel,
            )
            .await
            .unwrap();
            assert!(
                local_only
                    .hits
                    .iter()
                    .all(|hit| matches!(hit.target, Target::Local { .. }))
            );
            let remote_only = scan(
                space,
                &window,
                &Request {
                    scope: Scope::Sftp,
                    query: "report".into(),
                    ..Request::default()
                },
                &cancel,
            )
            .await
            .unwrap();
            assert!(
                remote_only
                    .hits
                    .iter()
                    .all(|hit| matches!(hit.target, Target::Sftp { .. }))
            );
            let missing = remote
                .child(std::ffi::OsStr::new("unavailable-source"))
                .unwrap();
            store.add_remote_source(space, &missing.uri()).unwrap();
            let partial = scan(
                space,
                &window,
                &Request {
                    query: "report".into(),
                    ..Request::default()
                },
                &cancel,
            )
            .await
            .unwrap();
            assert!(
                partial
                    .hits
                    .iter()
                    .any(|hit| matches!(hit.target, Target::Local { .. }))
            );
            assert!(
                partial
                    .hits
                    .iter()
                    .any(|hit| matches!(hit.target, Target::Sftp { .. }))
            );
            assert!(
                partial
                    .coverage
                    .iter()
                    .any(|coverage| coverage.source == Source::Sftp(missing.clone())
                        && coverage.partial
                        && !coverage.errors.is_empty())
            );
            assert!(
                !cancel.is_cancelled(),
                "an unavailable source does not cancel other sources"
            );
            cancel.cancel();
            assert!(
                scan(space, &window, &Request::default(), &cancel)
                    .await
                    .is_err()
            );
        });
        window.close();
    }
}
