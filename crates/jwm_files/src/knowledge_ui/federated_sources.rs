//! Authorized inventory and queries over local and saved SFTP knowledge sources.

use super::{
    content_passage,
    remote_sources::search as remote_search,
    source_browser::catalog::{self, FileCategory, SourceFile},
};
use crate::remote_location::RemoteLocation;
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{Cancellation, open_indexed_preview, validate_indexed_regular};
use jwm_knowledge::store::{AssetLabel, RemoteMark, Root, SourceMark, SpaceId, Store};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    ffi::OsString,
    future::{Future, poll_fn},
    io::Read,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Component, Path, PathBuf},
    pin::Pin,
    rc::Rc,
    sync::Arc,
    task::Poll,
    time::{Duration, Instant, SystemTime},
};

const MAX_HITS: usize = 20_000;
const MAX_CONTENT_FILES: usize = 1_500;
const MAX_SCAN_TIME: Duration = Duration::from_secs(180);
const MAX_CONCURRENT_SOURCES: usize = 4;
const MAX_CACHED_ROOTS: usize = 20;
const MAX_CACHED_HITS: usize = 20_000;
const MAX_NAVIGATION: usize = 4_096;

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
    pub browse: Browse,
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
            browse: Browse::default(),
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

#[derive(Clone, Eq, PartialEq)]
pub(super) struct Directory {
    pub source: Source,
    pub relative: PathBuf,
}

impl Directory {
    pub fn key(&self) -> String {
        format!("{}#dir={}", self.source.key(), encode_path(&self.relative))
    }

    pub fn label(&self) -> String {
        if self.relative.as_os_str().is_empty() {
            self.source.label()
        } else {
            format!(
                "{} · {}",
                self.source.label(),
                jwm_file_core::display_native_name(self.relative.as_os_str())
            )
        }
    }

    pub fn from_key(key: &str, grants: &[Source]) -> Option<Self> {
        let (source, relative) = key.rsplit_once("#dir=")?;
        let source = grants.iter().find(|grant| grant.key() == source)?.clone();
        Some(Self {
            source,
            relative: decode_path(relative)?,
        })
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({"source":self.source.key(),"path":encode_path(&self.relative)})
    }

    pub fn from_json(value: &serde_json::Value, grants: &[Source]) -> Option<Self> {
        let source = value.get("source")?.as_str()?;
        let relative = value.get("path")?.as_str()?;
        Self::from_key(&format!("{source}#dir={relative}"), grants)
    }
}

fn encode_path(path: &Path) -> String {
    path.as_os_str()
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn decode_path(path: &str) -> Option<PathBuf> {
    let (pairs, remainder) = path.as_bytes().as_chunks::<2>();
    if path.len() > 8192 || !remainder.is_empty() {
        return None;
    }
    let bytes = pairs
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect::<Option<Vec<_>>>()?;
    if bytes.contains(&0) {
        return None;
    }
    let path = PathBuf::from(OsString::from_vec(bytes));
    (path.as_os_str().is_empty()
        || path
            .components()
            .all(|part| matches!(part, Component::Normal(_))))
    .then_some(path)
}

#[derive(Clone, Default, Eq, PartialEq)]
pub(super) struct Browse {
    pub project: Option<Directory>,
    pub folder: Option<Directory>,
    pub direct_only: bool,
    pub age_days: u32,
}

impl Browse {
    fn validate(&self, grants: &[Source]) -> bool {
        if ![0, 1, 7, 30].contains(&self.age_days) {
            return false;
        }
        for directory in [&self.project, &self.folder].into_iter().flatten() {
            if !grants.contains(&directory.source)
                || decode_path(&encode_path(&directory.relative)).as_ref()
                    != Some(&directory.relative)
            {
                return false;
            }
        }
        if let (Some(project), Some(folder)) = (&self.project, &self.folder)
            && (project.source != folder.source || !folder.relative.starts_with(&project.relative))
        {
            return false;
        }
        true
    }

    fn includes_source(&self, source: &Source) -> bool {
        self.project
            .as_ref()
            .or(self.folder.as_ref())
            .is_none_or(|directory| &directory.source == source)
    }

    fn matches(
        &self,
        source: &Source,
        relative: &Path,
        modified: Option<SystemTime>,
        now: SystemTime,
    ) -> bool {
        if !self.includes_source(source) {
            return false;
        }
        if self
            .project
            .as_ref()
            .is_some_and(|project| !relative.starts_with(&project.relative))
        {
            return false;
        }
        let folder = self
            .folder
            .as_ref()
            .or(self.project.as_ref())
            .map_or_else(|| Path::new(""), |directory| directory.relative.as_path());
        if !relative.starts_with(folder) || self.direct_only && relative.parent() != Some(folder) {
            return false;
        }
        self.age_days == 0
            || modified.is_some_and(|modified| {
                now.duration_since(modified).unwrap_or_default()
                    <= Duration::from_secs(u64::from(self.age_days) * 86_400)
            })
    }
}

#[derive(Clone)]
pub(super) struct DirectorySummary {
    pub directory: Directory,
    pub files: usize,
    pub direct_files: usize,
    pub project: bool,
}

#[derive(Clone)]
pub(super) enum Target {
    Local {
        root: Root,
        // Search results are shared by the cache and read-only views.
        file: Arc<SourceFile>,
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
    pub passage: Option<content_passage::Match>,
    pub modified: Option<SystemTime>,
    pub bytes: Option<u64>,
    pub kind: FileCategory,
    pub git_tracked: bool,
    pub rank: u8,
    pub mark: Mark,
    pub project_mark: Mark,
    pub stale: bool,
}

#[derive(Clone)]
pub(super) struct Coverage {
    pub source: Source,
    pub observed: usize,
    pub content_files: usize,
    pub partial: bool,
    pub git_partial: bool,
    pub errors: Vec<String>,
    pub stale: bool,
    navigation: Vec<DirectorySummary>,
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
            navigation: Vec::new(),
        }
    }
}

#[derive(Default)]
pub(super) struct Outcome {
    pub hits: Vec<Hit>,
    pub coverage: Vec<Coverage>,
    pub truncated: bool,
    pub navigation: Vec<DirectorySummary>,
    pub authorized: Vec<Source>,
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
        while entries.len() > MAX_CACHED_ROOTS {
            entries.pop_front();
        }
        let shares = fair_shares(
            &entries
                .iter()
                .map(|entry| entry.hits.len())
                .collect::<Vec<_>>(),
            MAX_CACHED_HITS,
        );
        for (entry, share) in entries.iter_mut().zip(shares) {
            if entry.hits.len() > share {
                entry.hits.sort_by(|a, b| {
                    b.modified
                        .cmp(&a.modified)
                        .then_with(|| a.target.uri().cmp(&b.target.uri()))
                });
                entry.hits.truncate(share);
                entry.partial = true;
            }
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

#[cfg(test)]
pub(super) async fn scan_with_cache(
    space: SpaceId,
    parent: &gtk::ApplicationWindow,
    request: &Request,
    cancel: &gio::Cancellable,
    cache: &Cache,
) -> Result<Outcome, String> {
    scan_with_progress(space, parent, request, cancel, cache, |_, _| {}).await
}

/// Publish each completed location while slower locations are still being read.
/// Every snapshot checks current grants and applies the same global quota.
pub(super) async fn scan_with_progress(
    space: SpaceId,
    parent: &gtk::ApplicationWindow,
    request: &Request,
    cancel: &gio::Cancellable,
    cache: &Cache,
    mut progress: impl FnMut(Outcome, usize),
) -> Result<Outcome, String> {
    if request.query.len() > 4096 || !KINDS.iter().any(|(kind, _)| *kind == request.kind) {
        return Err("统一检索条件无效。".into());
    }
    if request.mode == Mode::Content && request.query.trim().is_empty() {
        return Err("请输入正文关键词。".into());
    }
    let mut outcome = Outcome::default();
    let source_list = sources(space).await?;
    if !request.browse.validate(&source_list) {
        return Err("所选项目或目录的来源已改变，请重新选择。".into());
    }
    cache.retain(&source_list);
    let remote_marks = gio::spawn_blocking(move || Store::from_environment()?.remote_marks(space))
        .await
        .map_err(|_| "无法读取资料标记。".to_owned())?
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|mark| ((mark.root.clone(), mark.uri.clone()), mark))
        .collect::<HashMap<_, _>>();
    let started = Instant::now();
    let context = ScanContext {
        space,
        parent,
        request,
        cancel,
        cache,
        remote_marks: &remote_marks,
    };
    let selected_sources = source_list
        .into_iter()
        .filter(|source| source.matches(&request.scope) && request.browse.includes_source(source))
        .collect::<Vec<_>>();
    if selected_sources.is_empty() && matches!(request.scope, Scope::Source(_)) {
        return Err("所选来源已从当前空间移除。".into());
    }
    let mut pending = VecDeque::from(selected_sources);
    let mut active: Vec<SourceTask<'_>> = Vec::new();
    while !pending.is_empty() || !active.is_empty() {
        if cancel.is_cancelled() {
            return Err("已取消统一检索。".into());
        }
        while active.len() < MAX_CONCURRENT_SOURCES
            && let Some(source) = pending.pop_front()
        {
            let waves = (pending.len() + active.len() + 1).div_ceil(MAX_CONCURRENT_SOURCES);
            let remaining = MAX_SCAN_TIME.saturating_sub(started.elapsed()) / waves.max(1) as u32;
            let context = &context;
            active.push(Box::pin(async move {
                let result = context.scan_source(&source, remaining).await;
                (source, result)
            }));
        }
        let (source, result) = completed(&mut active).await;
        if cancel.is_cancelled() {
            return Err("已取消统一检索。".into());
        }
        match result {
            Ok((hits, coverage)) => {
                outcome.hits.extend(hits);
                outcome.truncated |= coverage.partial || coverage.git_partial;
                outcome.coverage.push(coverage);
            }
            Err(error) => {
                let mut coverage = Coverage::new(source);
                coverage.partial = true;
                coverage.errors.push(error);
                outcome.truncated = true;
                outcome.coverage.push(coverage);
            }
        }
        let authorized = sources(space).await?;
        if cancel.is_cancelled() {
            return Err("已取消统一检索。".into());
        }
        let snapshot = visible_outcome(&outcome, &authorized, request.sort);
        let remaining = pending.len() + active.len();
        if remaining == 0 {
            return Ok(snapshot);
        }
        progress(snapshot, remaining);
    }
    Ok(visible_outcome(
        &outcome,
        &sources(space).await?,
        request.sort,
    ))
}

async fn completed<T>(active: &mut Vec<PendingTask<'_, T>>) -> T {
    let (index, result) = poll_fn(|context| {
        for (index, task) in active.iter_mut().enumerate() {
            if let Poll::Ready(result) = task.as_mut().poll(context) {
                return Poll::Ready((index, result));
            }
        }
        Poll::Pending
    })
    .await;
    drop(active.swap_remove(index));
    result
}

type SourceResult = Result<(Vec<Hit>, Coverage), String>;
type PendingTask<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;
type SourceTask<'a> = PendingTask<'a, (Source, SourceResult)>;

struct ScanContext<'a> {
    space: SpaceId,
    parent: &'a gtk::ApplicationWindow,
    request: &'a Request,
    cancel: &'a gio::Cancellable,
    cache: &'a Cache,
    remote_marks: &'a HashMap<(String, String), RemoteMark>,
}

impl ScanContext<'_> {
    async fn scan_source(&self, source: &Source, remaining: Duration) -> SourceResult {
        let Self {
            space,
            parent,
            request,
            cancel,
            cache,
            remote_marks,
        } = *self;
        if remaining.is_zero() {
            if let Source::Sftp(root) = source {
                return remote_with_cache(
                    root,
                    source,
                    request,
                    Err("统一检索达到本次时间上限。".into()),
                    remote_marks,
                    cache,
                );
            }
            return Err("统一检索达到本次时间上限。".into());
        }
        let source_started = Instant::now();
        match source {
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
                    query: String::new(),
                    mode: remote_search::Mode::Filename,
                    case_sensitive: request.case_sensitive,
                    kind: "all".into(),
                    tracked_only: request.tracked,
                };
                let live = match glib::future_with_timeout(
                    remaining,
                    remote_search::scan_inventory_all(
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
                if request.mode == Mode::Content {
                    match live {
                        Ok(remote) => {
                            let remaining = remaining.saturating_sub(source_started.elapsed());
                            match glib::future_with_timeout(
                                remaining,
                                remote_content_result(
                                    source,
                                    request,
                                    remote,
                                    remote_marks,
                                    &cancellation.child,
                                ),
                            )
                            .await
                            {
                                Ok(result) => result,
                                Err(_) => Err("来源达到本次正文检索时间上限。".into()),
                            }
                        }
                        Err(error) => Err(error),
                    }
                } else {
                    remote_with_cache(root, source, request, live, remote_marks, cache)
                }
            }
        }
    }
}

fn visible_outcome(outcome: &Outcome, authorized: &[Source], order: Sort) -> Outcome {
    let mut visible = Outcome {
        coverage: outcome.coverage.clone(),
        truncated: outcome.truncated,
        authorized: authorized.to_vec(),
        ..Outcome::default()
    };
    visible.coverage.sort_by_key(|coverage| {
        authorized
            .iter()
            .position(|source| source == &coverage.source)
    });
    // Grants can disappear while another location is being read. Every interim
    // publication uses the current grant set as well as the preview's checks.
    for coverage in &mut visible.coverage {
        if !authorized.contains(&coverage.source) {
            coverage.partial = true;
            coverage.errors.push("此来源在查询期间已移除。".into());
        }
    }
    visible.navigation = visible
        .coverage
        .iter()
        .filter(|coverage| authorized.contains(&coverage.source))
        .flat_map(|coverage| coverage.navigation.clone())
        .collect();
    let eligible = outcome
        .hits
        .iter()
        .filter(|hit| authorized.contains(&hit.source));
    retain_fair_inventory(&mut visible, eligible, MAX_HITS);
    sort_hits(&mut visible.hits, order);
    visible
}

/// Water-fill a shared budget. Small sources return unused space to larger ones.
fn fair_shares(counts: &[usize], budget: usize) -> Vec<usize> {
    let mut shares = vec![0; counts.len()];
    let mut remaining = budget;
    let mut active = (0..counts.len())
        .filter(|&i| counts[i] > 0)
        .collect::<Vec<_>>();
    while remaining > 0 && !active.is_empty() {
        let base = remaining / active.len();
        let extra = remaining % active.len();
        for (position, &i) in active.iter().enumerate() {
            let add = (base + usize::from(position < extra)).min(counts[i] - shares[i]);
            shares[i] += add;
            remaining -= add;
        }
        active.retain(|&i| shares[i] < counts[i]);
    }
    shares
}

/// Retention uses newest verified candidates per location, independently of the
/// requested presentation sort. Oldest therefore means oldest *retained* item.
fn retain_fair_inventory<'a>(
    outcome: &mut Outcome,
    eligible: impl IntoIterator<Item = &'a Hit>,
    budget: usize,
) {
    let mut groups = vec![Vec::<&Hit>::new(); outcome.coverage.len()];
    for hit in eligible {
        if let Some(index) = outcome
            .coverage
            .iter()
            .position(|coverage| coverage.source == hit.source)
        {
            groups[index].push(hit);
        }
    }
    // Deduplicate in source order before sharing the budget. Copy only the
    // retained hits so a partial snapshot never doubles the full scan pool.
    let mut seen = HashSet::new();
    for hits in &mut groups {
        hits.retain(|hit| seen.insert(hit.target.key()));
    }
    let shares = fair_shares(&groups.iter().map(Vec::len).collect::<Vec<_>>(), budget);
    for ((coverage, mut hits), share) in outcome.coverage.iter_mut().zip(groups).zip(shares) {
        if hits.len() > share {
            hits.sort_by(|a, b| {
                b.modified
                    .cmp(&a.modified)
                    .then_with(|| a.target.key().cmp(&b.target.key()))
            });
            let total = hits.len();
            hits.truncate(share);
            outcome.truncated = true;
            coverage.partial = true;
            coverage.errors.push(format!("共享 {budget} 项保留上限：此来源保留最新 {share}/{total} 个已验证候选；最早/名称排序仅覆盖保留候选，历史并非完整。"));
        }
        outcome.hits.extend(hits.into_iter().cloned());
    }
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
    let navigation = remote_navigation(source, request, &remote.hits);
    let mut coverage = Coverage {
        source: source.clone(),
        observed: remote.observed,
        content_files: remote.content_files,
        partial: remote.truncated || !remote.failures.is_empty() || is_stale,
        git_partial: remote.git_partial,
        errors: remote.failures,
        stale: is_stale,
        navigation,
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
            let relative = remote_path(&hit.target)
                .strip_prefix(remote_path(&hit.root))
                .ok()?;
            if !git_matches(request, hit.git_tracked)
                || !request
                    .browse
                    .matches(source, relative, hit.modified, SystemTime::now())
            {
                return None;
            }
            let kind = FileCategory::of_path(remote_path(&hit.target))
                .or(hit.git_tracked.then_some(FileCategory::Code))?;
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
                passage: if is_stale { None } else { hit.passage },
                modified: hit.modified,
                bytes: hit.bytes,
                kind,
                git_tracked: hit.git_tracked,
                rank,
                mark,
                project_mark,
                stale: is_stale,
            })
        })
        .collect();
    (hits, coverage)
}

fn git_matches(request: &Request, tracked: bool) -> bool {
    request.tracked == tracked
        || (!request.tracked && request.mode == Mode::Filename && !request.query.trim().is_empty())
}

fn directory_summaries(
    source: &Source,
    files: impl IntoIterator<Item = PathBuf>,
) -> Vec<DirectorySummary> {
    let mut counts = BTreeMap::<PathBuf, (usize, usize)>::new();
    for file in files {
        let Some(parent) = file.parent() else {
            continue;
        };
        for directory in parent.ancestors() {
            if counts.len() >= MAX_NAVIGATION && !counts.contains_key(directory) {
                continue;
            }
            let count = counts.entry(directory.to_path_buf()).or_default();
            count.0 += 1;
            if directory == parent {
                count.1 += 1;
            }
        }
    }
    counts
        .into_iter()
        .map(|(relative, (files, direct_files))| DirectorySummary {
            project: relative.components().count() == 1,
            directory: Directory {
                source: source.clone(),
                relative,
            },
            files,
            direct_files,
        })
        .collect()
}

fn remote_navigation(
    source: &Source,
    request: &Request,
    files: &[remote_search::Hit],
) -> Vec<DirectorySummary> {
    directory_summaries(
        source,
        files
            .iter()
            .filter(|hit| git_matches(request, hit.git_tracked))
            .filter_map(|hit| {
                remote_path(&hit.target)
                    .strip_prefix(remote_path(&hit.root))
                    .ok()
                    .map(Path::to_path_buf)
            }),
    )
}

async fn remote_content_result(
    source: &Source,
    request: &Request,
    mut inventory: remote_search::Outcome,
    remote_marks: &HashMap<(String, String), RemoteMark>,
    cancel: &gio::Cancellable,
) -> Result<(Vec<Hit>, Coverage), String> {
    let navigation = remote_navigation(source, request, &inventory.hits);
    let mut matched = Vec::new();
    let query = content_passage::Query::new(request.query.trim(), request.case_sensitive);
    let start = Instant::now();
    for mut hit in inventory.hits.drain(..) {
        if cancel.is_cancelled() {
            return Err("已取消正文检索。".into());
        }
        let path = remote_path(&hit.target);
        let Some(relative) = path.strip_prefix(remote_path(&hit.root)).ok() else {
            continue;
        };
        let Some(kind) =
            FileCategory::of_path(path).or(hit.git_tracked.then_some(FileCategory::Code))
        else {
            continue;
        };
        if !git_matches(request, hit.git_tracked)
            || !kind_matches(&request.kind, kind, path)
            || !request
                .browse
                .matches(source, relative, hit.modified, SystemTime::now())
            || !content_path(path)
            || hit
                .bytes
                .is_some_and(|bytes| bytes > content_passage::MAX_BYTES as u64)
        {
            continue;
        }
        let mark = remote_marks
            .get(&(hit.root.uri(), hit.target.uri()))
            .map(Mark::from)
            .unwrap_or_default();
        let project_mark = remote_project(&hit.root, &hit.target)
            .and_then(|project| remote_marks.get(&(hit.root.uri(), project.uri())))
            .map(Mark::from)
            .unwrap_or_default();
        if !request.mark.matches(&mark, &project_mark) {
            continue;
        }
        if inventory.content_files >= MAX_CONTENT_FILES || start.elapsed() >= MAX_SCAN_TIME {
            inventory.truncated = true;
            break;
        }
        inventory.content_files += 1;
        match remote_search::content_hits(&hit.target, &query, cancel).await {
            Ok(Some(passage)) => {
                hit.rank = passage.rank;
                hit.passage = Some(passage);
                matched.push(hit);
            }
            Ok(None) => {}
            Err(error) => {
                if inventory.failures.len() < 12 {
                    inventory
                        .failures
                        .push(format!("{} · {error}", hit.target.uri()));
                }
            }
        }
    }
    inventory.hits = matched;
    let (hits, mut coverage) = remote_result(source, request, inventory, remote_marks, None);
    coverage.navigation = navigation;
    Ok((hits, coverage))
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
    let files =
        catalog::scan_roots_with_depth(std::slice::from_ref(&root), &collected, Some(8), cancel)
            .map_err(|_| "已取消本地来源检索。".to_owned())?;
    let source = Source::Local(root.clone());
    let mut coverage = Coverage::new(source.clone());
    coverage.observed = files.files.len();
    coverage.partial = files.truncated;
    coverage.git_partial = files.git_partial;
    coverage.navigation = directory_summaries(
        &source,
        files
            .files
            .iter()
            .filter(|file| git_matches(&request, file.git_tracked))
            .map(|file| file.relative.clone()),
    );
    let mut hits = Vec::new();
    let content_query = content_passage::Query::new(request.query.trim(), request.case_sensitive);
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
        if !git_matches(&request, file.git_tracked)
            || !kind_matches(&request.kind, file.category, &file.relative)
            || !request.browse.matches(
                &source,
                &file.relative,
                Some(file.modified),
                SystemTime::now(),
            )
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
        let (rank, passage) = if request.mode == Mode::Filename {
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
            (rank, None)
        } else {
            if !content_path(&file.relative) || file.bytes > content_passage::MAX_BYTES as u64 {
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
            match read_local_hit(&file, &content_query, cancel) {
                Ok(Some(passage)) => (passage.rank, Some(passage)),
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
            passage,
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
                file: Arc::new(file),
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
    query: &content_passage::Query,
    cancel: &Cancellation,
) -> Result<Option<content_passage::Match>, String> {
    let input = open_indexed_preview(
        &file.root,
        file.root_identity,
        &file.relative,
        file.parent_identity,
        file.identity,
        cancel,
    )
    .map_err(|error| error.to_string())?;
    let mut bytes = Vec::with_capacity(file.bytes.min(content_passage::MAX_BYTES as u64) as usize);
    input
        .clone_input()
        .map_err(|error| error.to_string())?
        .take(content_passage::MAX_BYTES as u64 + 1)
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
    if bytes.len() > content_passage::MAX_BYTES {
        return Ok(None);
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok(None);
    };
    let result = query.find(&text);
    cancel.check().map_err(|_| "已取消正文检索。".to_owned())?;
    Ok(result)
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

pub(in crate::knowledge_ui) fn kind_matches(
    kind: &str,
    category: FileCategory,
    path: &Path,
) -> bool {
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
    fn completion_polls_fast_sources_and_drops_unfinished_work() {
        struct Dropped(Rc<std::cell::Cell<bool>>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }
        let dropped = Rc::new(std::cell::Cell::new(false));
        let witness = dropped.clone();
        glib::MainContext::new().block_on(async {
            let mut active: Vec<Pin<Box<dyn Future<Output = usize>>>> = vec![
                Box::pin(async move {
                    let _hold = Dropped(witness);
                    std::future::pending::<usize>().await
                }),
                Box::pin(std::future::ready(7)),
            ];
            assert_eq!(completed(&mut active).await, 7);
            assert!(!dropped.get());
            drop(active);
            assert!(
                dropped.get(),
                "dropping a cancelled scan releases pending source work"
            );
        });
    }

    #[test]
    #[ignore = "requires private delayed loopback SFTP and an isolated GTK/XDG profile"]
    fn native_progress_publishes_local_before_delayed_sftp_and_rechecks_revocation() {
        gtk::init().unwrap();
        let remote = RemoteLocation::parse(&std::env::var("JWM_NATIVE_PROGRESS_SFTP").unwrap())
            .unwrap()
            .unwrap();
        assert!(matches!(&remote, RemoteLocation::Sftp { server, path }
            if server.contains("@127.0.0.1:") && path.starts_with("/tmp")));
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
        assert!(data.starts_with(std::env::temp_dir()));
        let local = data.join("fast-source");
        fs::create_dir_all(&local).unwrap();
        fs::write(local.join("fast.md"), "# Available immediately\n").unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Progressive federation").unwrap();
        let identity = jwm_knowledge::local_source::root_identity(&local).unwrap();
        store
            .allow_root(space, &local, &identity.key_bytes())
            .unwrap();
        store.add_remote_source(space, &remote.uri()).unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.ProgressiveFederation")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let parent = gtk::ApplicationWindow::builder().application(&app).build();
        glib::MainContext::default().block_on(async {
            let started = Instant::now();
            let cancel = gio::Cancellable::new();
            let mut first = None;
            let result = scan_with_progress(
                space,
                &parent,
                &Request::default(),
                &cancel,
                &Cache::default(),
                |snapshot, pending| {
                    if first.is_none() {
                        assert!(pending > 0);
                        assert!(snapshot.hits.iter().any(|hit| hit.name == "fast.md"));
                        assert!(
                            snapshot
                                .hits
                                .iter()
                                .all(|hit| matches!(hit.source, Source::Local(_)))
                        );
                        first = Some(started.elapsed());
                        store.revoke_root(space, &local).unwrap();
                    }
                },
            )
            .await
            .unwrap();
            assert!(first.unwrap() < started.elapsed());
            assert!(
                result
                    .hits
                    .iter()
                    .any(|hit| matches!(hit.source, Source::Sftp(_)))
            );
            assert!(
                result
                    .hits
                    .iter()
                    .all(|hit| !matches!(hit.source, Source::Local(_)))
            );
            println!(
                "federated first_local_ms={:.3} final_ms={:.3}",
                first.unwrap().as_secs_f64() * 1000.,
                started.elapsed().as_secs_f64() * 1000.
            );

            store
                .allow_root(space, &local, &identity.key_bytes())
                .unwrap();
            let cancel = gio::Cancellable::new();
            let mut publications = 0;
            let result = scan_with_progress(
                space,
                &parent,
                &Request::default(),
                &cancel,
                &Cache::default(),
                |snapshot, pending| {
                    assert!(pending > 0 && snapshot.hits.iter().any(|hit| hit.name == "fast.md"));
                    publications += 1;
                    cancel.cancel();
                },
            )
            .await;
            assert_eq!(publications, 1);
            assert!(
                result.is_err(),
                "cancel never returns a complete snapshot after partial publication"
            );
        });
        parent.close();
    }

    #[test]
    fn fair_budget_redistributes_small_sources_and_preserves_large_ones() {
        assert_eq!(fair_shares(&[2, 100_000], 20_000), [2, 19_998]);
        assert_eq!(fair_shares(&[100_000, 2], 20_000), [19_998, 2]);
        assert_eq!(
            fair_shares(&[100_000, 100_000, 1], 20_000),
            [10_000, 9_999, 1]
        );
        assert_eq!(fair_shares(&[0, 4, 0], 20_000), [0, 4, 0]);
        assert_eq!(fair_shares(&[4, 4, 4], 2), [1, 1, 0]);
        assert!(fair_shares(&[], 20_000).is_empty());
    }

    #[test]
    fn directory_identity_roundtrips_raw_names_and_rejects_revoked_grants() {
        let root = Root {
            path: "/reports".into(),
            identity: vec![7; 32],
        };
        let source = Source::Local(root.clone());
        let directory = Directory {
            source: source.clone(),
            relative: PathBuf::from(OsString::from_vec(b"run-\xff/reports".to_vec())),
        };
        assert!(
            Directory::from_key(&directory.key(), std::slice::from_ref(&source))
                == Some(directory.clone())
        );
        assert!(
            Directory::from_json(&directory.to_json(), std::slice::from_ref(&source))
                == Some(directory.clone())
        );
        assert!(Directory::from_key(&directory.key(), &[]).is_none());
        let stale = Browse {
            folder: Some(directory.clone()),
            ..Browse::default()
        };
        assert!(!stale.validate(&[Source::Local(Root {
            identity: vec![8; 32],
            ..root
        })]));
        let malformed = serde_json::json!({"source":source.key(),"path":"2e2e2f736563726574"});
        assert!(Directory::from_json(&malformed, &[source]).is_none());
    }

    #[test]
    fn browse_scope_precedes_body_budget_and_time_kind_filters() {
        let directory = std::env::temp_dir().join(format!(
            "jwm-scoped-model-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        let path = directory.join("source");
        fs::create_dir_all(path.join("A")).unwrap();
        fs::create_dir_all(path.join("Z/reports/deeper")).unwrap();
        for index in 0..MAX_CONTENT_FILES + 1 {
            fs::write(path.join(format!("A/outside-{index}.md")), "common needle").unwrap();
        }
        fs::write(path.join("Z/reports/current.md"), "common needle").unwrap();
        fs::write(path.join("Z/reports/old.md"), "common needle").unwrap();
        fs::write(path.join("Z/reports/deeper/nested.md"), "common needle").unwrap();
        fs::File::options()
            .write(true)
            .open(path.join("Z/reports/old.md"))
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(40 * 86_400))
            .unwrap();
        let mut store = Store::at(&directory.join("knowledge")).unwrap();
        let space = store.create_space("Scoped inventory").unwrap();
        let identity = jwm_knowledge::local_source::root_identity(&path).unwrap();
        store
            .allow_root(space, &path, &identity.key_bytes())
            .unwrap();
        let root = store.roots(space).unwrap().remove(0);
        let source = Source::Local(root.clone());
        let request = Request {
            query: "common needle".into(),
            mode: Mode::Content,
            kind: "markdown".into(),
            browse: Browse {
                project: Some(Directory {
                    source: source.clone(),
                    relative: "Z".into(),
                }),
                folder: Some(Directory {
                    source,
                    relative: "Z/reports".into(),
                }),
                direct_only: true,
                age_days: 7,
            },
            ..Request::default()
        };
        let (hits, coverage) =
            scan_local_with_store(&store, space, root, request, &Cancellation::default()).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "current.md");
        assert_eq!(
            coverage.content_files, 1,
            "out-of-scope/old files never consume body budget"
        );
        assert!(
            coverage
                .navigation
                .iter()
                .any(|entry| entry.project && entry.directory.relative == Path::new("A"))
        );
        let folder = coverage
            .navigation
            .iter()
            .find(|entry| entry.directory.relative == Path::new("Z/reports"))
            .unwrap();
        assert_eq!(folder.files, 3);
        assert_eq!(folder.direct_files, 2);
        fs::remove_dir_all(directory).unwrap();
    }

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
                passage: None,
                modified: None,
                rank: 0,
                bytes: Some(12),
                git_tracked: false,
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
        assert!(offline[0].passage.is_none());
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
    fn shared_retention_keeps_latest_per_location_before_oldest_sort() {
        let mut outcome = Outcome::default();
        for (label, count) in [("large", 8), ("small", 1)] {
            let root = RemoteLocation::parse(&format!("sftp://alice@host.example/{label}"))
                .unwrap()
                .unwrap();
            let source = Source::Sftp(root.clone());
            let inventory = remote_search::Outcome {
                hits: (0..count)
                    .map(|i| remote_search::Hit {
                        root: root.clone(),
                        target: root
                            .child(std::ffi::OsStr::new(&format!("{i}.md")))
                            .unwrap(),
                        name: format!("{i}.md"),
                        relative: format!("{i}.md"),
                        detail: String::new(),
                        passage: None,
                        modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(i as u64)),
                        rank: 0,
                        bytes: Some(1),
                        git_tracked: false,
                    })
                    .collect(),
                observed: count,
                ..remote_search::Outcome::default()
            };
            let (hits, coverage) = remote_result(
                &source,
                &Request::default(),
                inventory,
                &HashMap::new(),
                None,
            );
            outcome.hits.extend(hits);
            outcome.coverage.push(coverage);
        }
        let scanned = std::mem::take(&mut outcome.hits);
        retain_fair_inventory(&mut outcome, &scanned, 4);
        sort_hits(&mut outcome.hits, Sort::Oldest);
        assert_eq!(outcome.hits.len(), 4);
        assert_eq!(
            outcome.hits[0].name, "0.md",
            "small source survives, then requested order applies"
        );
        let large = outcome
            .hits
            .iter()
            .filter(|h| h.source == outcome.coverage[0].source)
            .map(|h| h.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(large, ["5.md", "6.md", "7.md"]);
        assert!(outcome.truncated && outcome.coverage[0].partial);
        assert!(
            outcome.coverage[0]
                .errors
                .iter()
                .any(|e| e.contains("历史并非完整"))
        );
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
        assert_eq!(hits[0].passage.as_ref().map(|hit| hit.line), Some(2));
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
        for (name, body) in [
            (
                "complete.md",
                "# Journal\nThe journal recovers committed transactions after a crash.\n",
            ),
            ("partial.md", "Transactions are recorded in the journal.\n"),
            ("narrow.md", "The journal is archived.\n"),
        ] {
            fs::write(root_path.join(name), body).unwrap();
        }
        let (mut questions, _) = scan_local_with_store(
            &store,
            space,
            root.clone(),
            Request {
                query: "How does a journal recover committed transactions after a crash?".into(),
                mode: Mode::Content,
                ..Request::default()
            },
            &Cancellation::default(),
        )
        .unwrap();
        sort_hits(&mut questions, Sort::Recent);
        assert_eq!(
            questions
                .iter()
                .map(|hit| hit.name.as_str())
                .collect::<Vec<_>>(),
            ["complete.md", "partial.md", "narrow.md"]
        );
        assert_eq!(questions[0].passage.as_ref().unwrap().line, 2);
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
            assert!(body.hits.iter().all(|hit| hit.passage.is_some()));
            let RemoteLocation::Sftp { path, .. } = &remote else { unreachable!() };
            let evidence = "# Journal overview\r\nThe journal can recover committed transactions after a crash.\r\n";
            fs::write(local.join("question.md"), evidence).unwrap();
            fs::write(path.join("question.md"), evidence).unwrap();
            fs::write(local.join("partial-question.md"), "The journal is archived.\n").unwrap();
            let question = "How does a journal recover committed transactions after a crash?";
            let questions = scan(
                space, &window,
                &Request { query: question.into(), mode: Mode::Content, ..Request::default() },
                &cancel,
            ).await.unwrap();
            assert_eq!(questions.hits.len(), 3);
            assert!(questions.hits[..2].iter().all(|hit| hit.name == "question.md"));
            assert!(questions.hits[..2].iter().any(|hit| matches!(hit.target, Target::Local { .. })));
            assert!(questions.hits[..2].iter().any(|hit| matches!(hit.target, Target::Sftp { .. })));
            assert!(questions.hits[2].rank > questions.hits[0].rank);
            for hit in &questions.hits[..2] {
                let passage = hit.passage.as_ref().unwrap();
                assert_eq!(passage.line, 2);
                assert!(matches!(passage.preview(evidence.as_bytes()), content_passage::Preview::Verified(_)));
                assert!(matches!(passage.preview(b"changed source"), content_passage::Preview::Changed));
            }
            let standalone = remote_search::scan(
                vec![remote.clone()], &window,
                &remote_search::Request { query: question.into(), mode: remote_search::Mode::Content,
                    case_sensitive: false, kind: "all".into(), tracked_only: false },
                &cancel,
            ).await.unwrap();
            assert_eq!(standalone.hits.len(), 1);
            assert_eq!(standalone.hits[0].name, "question.md");
            assert_eq!(standalone.hits[0].passage.as_ref().unwrap().line, 2);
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

    #[test]
    #[ignore = "requires private SFTP fixture with scoped directories and Git index"]
    fn native_federated_browse_scopes_raw_source_identity_before_queries() {
        gtk::init().unwrap();
        let remote = RemoteLocation::parse(&std::env::var("JWM_KNOWLEDGE_SFTP_FIXTURE").unwrap())
            .unwrap()
            .unwrap();
        assert!(
            matches!(&remote,RemoteLocation::Sftp {server,path} if server.contains("@127.0.0.1:")&&path.starts_with("/tmp"))
        );
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
        assert!(data.starts_with(std::env::temp_dir()));
        let local = data.join("local-scoped");
        fs::create_dir_all(local.join("scoped/reports/deeper")).unwrap();
        for name in ["current.md", "old.md", "tracked.md"] {
            fs::write(local.join("scoped/reports").join(name), "scope needle").unwrap();
        }
        fs::write(
            local.join("scoped/reports/deeper/nested.md"),
            "scope needle",
        )
        .unwrap();
        fs::File::options()
            .write(true)
            .open(local.join("scoped/reports/old.md"))
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(40 * 86_400))
            .unwrap();
        for args in [vec!["init", "-q"], vec!["add", "scoped/reports/tracked.md"]] {
            let result = std::process::Command::new("git")
                .arg("-C")
                .arg(&local)
                .args(args)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Scoped mixed sources").unwrap();
        let identity = jwm_knowledge::local_source::root_identity(&local).unwrap();
        store
            .allow_root(space, &local, &identity.key_bytes())
            .unwrap();
        store.add_remote_source(space, &remote.uri()).unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.ScopedFederationAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let window = gtk::ApplicationWindow::builder().application(&app).build();
        glib::MainContext::default().block_on(async {
            let cancel=gio::Cancellable::new();
            let request=Request {query:"tracked.md".into(),..Request::default()};
            let tracked=scan(space,&window,&request,&cancel).await.unwrap();
            assert_eq!(tracked.hits.len(),2,"filename query supplements assets with local and SSH tracked files");
            assert!(tracked.hits.iter().all(|hit|hit.git_tracked));
            let inventory=scan(space,&window,&Request::default(),&cancel).await.unwrap();
            assert!(inventory.hits.iter().all(|hit|!hit.git_tracked));
            assert!(inventory.navigation.iter().filter(|entry|entry.project&&entry.directory.relative==Path::new("scoped")).count()==2);
            let source=Source::Sftp(remote.clone());
            let project=Directory {source:source.clone(),relative:"scoped".into()};
            let folder=Directory {source,relative:"scoped/reports".into()};
            let scoped=Request {query:"scope needle".into(),mode:Mode::Content,browse:Browse {
                project:Some(project),folder:Some(folder.clone()),direct_only:true,age_days:7,
            },..Request::default()};
            let result=scan(space,&window,&scoped,&cancel).await.unwrap();
            assert_eq!(result.coverage.len(),1,"one source identity avoids connecting to unrelated roots");
            assert_eq!(result.hits.len(),1);
            assert_eq!(result.hits[0].name,"current.md");
            assert!(matches!(result.hits[0].target,Target::Sftp {..}));
            assert_eq!(result.coverage[0].content_files,1,"age/direct/Git filters apply before body reads");
            let direct=scan(space,&window,&Request {tracked:true,browse:Browse {folder:Some(folder),direct_only:true,..Browse::default()},..Request::default()},&cancel).await.unwrap();
            assert_eq!(direct.hits.len(),1);assert_eq!(direct.hits[0].name,"tracked.md");
        });
        window.close();
    }
}
