//! Bounded source discovery for the Knowledge landing page.

use super::super::{code_workspace, image_workspace, media_workspace, pdf, text_workspace};
use super::tracked::Classifier;
use jwm_content_index::RESEARCH_WALK_OPTIONS;
use jwm_file_core::{
    Cancellation, FileIdentity, FileKind, IndexEntry, display_contains, display_native_name,
    fold_display_query, open_indexed_preview, visit_local_index_for_browse,
};
use jwm_knowledge::{
    local_source,
    store::{Root, SourceMark},
};
use std::{
    collections::{HashMap, HashSet},
    hash::{BuildHasher, RandomState},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

mod history;
pub(in crate::knowledge_ui) use history::{HistoryOutcome, visit_history};

const MAX_FILES: usize = 120_000;
const GENERATED_DIRS: &[&str] = &["node_modules", "target", "__pycache__", "dist", "build"];

pub(in crate::knowledge_ui) fn is_generated_dir(name: &std::ffi::OsStr) -> bool {
    GENERATED_DIRS.iter().any(|directory| name == *directory)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(in crate::knowledge_ui) enum FileCategory {
    #[default]
    All,
    Html,
    Canvas,
    Markdown,
    Text,
    Pdf,
    Code,
    Log,
    Image,
    Video,
    Audio,
    Table,
}

impl FileCategory {
    pub(in crate::knowledge_ui) const ALL: [Self; 12] = [
        Self::All,
        Self::Html,
        Self::Canvas,
        Self::Markdown,
        Self::Text,
        Self::Pdf,
        Self::Code,
        Self::Log,
        Self::Image,
        Self::Video,
        Self::Audio,
        Self::Table,
    ];

    pub(in crate::knowledge_ui) fn id(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Html => "html",
            Self::Canvas => "canvas",
            Self::Markdown => "markdown",
            Self::Text => "text",
            Self::Pdf => "pdf",
            Self::Code => "code",
            Self::Log => "log",
            Self::Image => "image",
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Table => "table",
        }
    }

    pub(in crate::knowledge_ui) fn label(self) -> &'static str {
        match self {
            Self::All => "全部类型",
            Self::Html => "HTML 报告",
            Self::Canvas => "Canvas / TSX",
            Self::Markdown => "Markdown",
            Self::Text => "文本",
            Self::Pdf => "PDF",
            Self::Code => "代码与配置",
            Self::Log => "日志",
            Self::Image => "图片",
            Self::Video => "视频",
            Self::Audio => "音频",
            Self::Table => "表格",
        }
    }

    pub(in crate::knowledge_ui) fn matches(self, file: &SourceFile) -> bool {
        self == Self::All || self == file.category
    }

    pub(in crate::knowledge_ui) fn of_path(path: &Path) -> Option<Self> {
        let extension = |names: &[&str]| {
            path.extension()
                .is_some_and(|ext| names.iter().any(|name| ext.eq_ignore_ascii_case(name)))
        };
        if extension(&["html", "htm"]) {
            Some(Self::Html)
        } else if extension(&["tsx", "jsx"]) {
            Some(Self::Canvas)
        } else if extension(&["csv", "tsv"]) {
            Some(Self::Table)
        } else if pdf::supports(path) {
            Some(Self::Pdf)
        } else if image_workspace::supports_image(path) {
            Some(Self::Image)
        } else if media_workspace::supports_media(path) {
            Some(
                if extension(&["mp3", "flac", "ogg", "opus", "m4a", "wav", "aac"]) {
                    Self::Audio
                } else {
                    Self::Video
                },
            )
        } else if code_workspace::supports_code(path) {
            Some(Self::Code)
        } else if text_workspace::supports_log(path) {
            Some(Self::Log)
        } else if extension(&["md", "markdown"]) {
            Some(Self::Markdown)
        } else if text_workspace::supports_text(path) {
            Some(Self::Text)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(in crate::knowledge_ui) enum SortOrder {
    #[default]
    RecentlyAdded,
    RecentlyModified,
    Name,
    Size,
    CollectedFirst,
}

impl SortOrder {
    pub(in crate::knowledge_ui) const ALL: [Self; 5] = [
        Self::RecentlyAdded,
        Self::RecentlyModified,
        Self::Name,
        Self::Size,
        Self::CollectedFirst,
    ];

    pub(in crate::knowledge_ui) fn id(self) -> &'static str {
        match self {
            Self::RecentlyAdded => "recently-added",
            Self::RecentlyModified => "recently-modified",
            Self::Name => "name",
            Self::Size => "size",
            Self::CollectedFirst => "priority",
        }
    }

    pub(in crate::knowledge_ui) fn label(self) -> &'static str {
        match self {
            Self::RecentlyAdded => "最近加入",
            Self::RecentlyModified => "最近修改",
            Self::Name => "文件名",
            Self::Size => "文件大小",
            Self::CollectedFirst => "收藏与最新优先",
        }
    }
}

#[derive(Clone)]
pub(in crate::knowledge_ui) struct SourceFile {
    pub(in crate::knowledge_ui) root: PathBuf,
    pub(in crate::knowledge_ui) root_identity: FileIdentity,
    pub(in crate::knowledge_ui) relative: PathBuf,
    pub(in crate::knowledge_ui) full: PathBuf,
    pub(in crate::knowledge_ui) identity: FileIdentity,
    pub(in crate::knowledge_ui) parent_identity: FileIdentity,
    pub(in crate::knowledge_ui) category: FileCategory,
    pub(in crate::knowledge_ui) git_tracked: bool,
    pub(in crate::knowledge_ui) collected_id: Option<String>,
    /// Filesystem creation time, falling back to modification time when unavailable.
    pub(in crate::knowledge_ui) added: SystemTime,
    pub(in crate::knowledge_ui) modified: SystemTime,
    pub(in crate::knowledge_ui) bytes: u64,
    pub(in crate::knowledge_ui) mark: Arc<SourceMark>,
    pub(in crate::knowledge_ui) project_mark: Arc<SourceMark>,
    // Lowercase UTF-8 paths can be searched directly without a second copy.
    folded: Option<Box<str>>,
    // Offset in the folded display key, whose byte length can differ from
    // the native path. Sort comparisons never need to re-scan the parent.
    name_start: usize,
}

impl SourceFile {
    fn search_key(&self) -> &str {
        self.folded
            .as_deref()
            .unwrap_or_else(|| self.full.to_str().expect("unfolded UTF-8 path"))
    }

    fn name_key(&self) -> &[u8] {
        let key = self
            .folded
            .as_deref()
            .map_or_else(|| self.full.as_os_str().as_encoded_bytes(), str::as_bytes);
        &key[self.name_start..]
    }
}

pub(in crate::knowledge_ui) struct ScanOutcome {
    pub(in crate::knowledge_ui) files: Vec<SourceFile>,
    pub(in crate::knowledge_ui) truncated: bool,
    pub(in crate::knowledge_ui) git_partial: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::knowledge_ui) struct BrowseScope {
    pub(in crate::knowledge_ui) project: Option<PathBuf>,
    pub(in crate::knowledge_ui) folder: Option<PathBuf>,
    pub(in crate::knowledge_ui) direct_only: bool,
    pub(in crate::knowledge_ui) age_days: u32,
}

impl BrowseScope {
    pub(in crate::knowledge_ui) fn matches(&self, file: &SourceFile, now: SystemTime) -> bool {
        if self
            .project
            .as_ref()
            .is_some_and(|project| !file.full.starts_with(project))
        {
            return false;
        }
        // Inventory rows already belong to their root; only narrow further
        // for an explicit folder or a direct-child query.
        if self
            .folder
            .as_ref()
            .is_some_and(|folder| !file.full.starts_with(folder))
            || (self.direct_only
                && file.full.parent() != Some(self.folder.as_deref().unwrap_or(&file.root)))
        {
            return false;
        }
        self.age_days == 0
            || now.duration_since(file.modified).unwrap_or_default()
                <= Duration::from_secs(u64::from(self.age_days) * 86_400)
    }
}

struct FilenameTerm {
    display: String,
    path_alias: Option<String>,
    note: String,
}

impl FilenameTerm {
    fn new(text: &str) -> Self {
        // Pasted display escapes refer to native bytes. Keep accepting
        // ordinary backslash-separated paths without turning \x80 into /x80.
        let note = text.replace('\\', "/");
        let escape = text.contains(r"\\")
            || text.as_bytes().windows(4).any(|bytes| {
                bytes.starts_with(b"\\x")
                    && bytes[2].is_ascii_hexdigit()
                    && bytes[3].is_ascii_hexdigit()
            });
        let path_alias = (note != text && !escape).then(|| fold_display_query(&note));
        Self {
            display: fold_display_query(text),
            path_alias,
            note,
        }
    }

    fn matches(&self, path: &str) -> bool {
        display_contains(path, &self.display)
            || self
                .path_alias
                .as_ref()
                .is_some_and(|alias| display_contains(path, alias))
    }
}

pub(in crate::knowledge_ui) struct FilenameQuery {
    terms: Vec<FilenameTerm>,
    directories: Vec<FilenameTerm>,
}

impl FilenameQuery {
    pub(in crate::knowledge_ui) fn new(query: &str) -> Self {
        let mut terms = Vec::new();
        let mut directories = Vec::new();
        for word in query.split_whitespace() {
            let word = word.to_lowercase();
            if let Some(directory) = word
                .strip_prefix("dir:")
                .or_else(|| word.strip_prefix("folder:"))
            {
                if !directory.is_empty() {
                    directories.push(FilenameTerm::new(directory.trim_matches('/')));
                }
            } else if word != "-" {
                terms.push(FilenameTerm::new(&word));
            }
        }
        Self { terms, directories }
    }

    pub(in crate::knowledge_ui) fn matches(&self, file: &SourceFile) -> bool {
        if self.terms.is_empty() && self.directories.is_empty() {
            return true;
        }
        let path = file.search_key();
        let directory = &path[..file.name_start.saturating_sub(1)];
        if !self.directories.iter().all(|term| term.matches(directory)) {
            return false;
        }
        let mut notes = None;
        self.terms.iter().all(|term| {
            term.matches(path)
                || ((!file.mark.note.is_empty() || !file.project_mark.note.is_empty())
                    && notes
                        .get_or_insert_with(|| {
                            format!("{} {}", file.mark.note, file.project_mark.note).to_lowercase()
                        })
                        .contains(&term.note))
        })
    }
}

pub(in crate::knowledge_ui) fn project_path(file: &SourceFile) -> Option<&Path> {
    // Borrow the project prefix instead of allocating it on each filter or sort.
    let depth = file.relative.components().count();
    if depth < 2 {
        return None;
    }
    file.full.ancestors().nth(depth - 1)
}

pub(in crate::knowledge_ui) fn sort_files(files: &mut [SourceFile], order: SortOrder) {
    // Full path breaks ties in this de-duplicated inventory. Sort in place.
    files.sort_unstable_by(|left, right| compare_files(left, right, order));
}

pub(super) fn compare_files(
    left: &SourceFile,
    right: &SourceFile,
    order: SortOrder,
) -> std::cmp::Ordering {
    let date_order = match order {
        SortOrder::RecentlyAdded => right.added.cmp(&left.added),
        SortOrder::RecentlyModified => right.modified.cmp(&left.modified),
        SortOrder::Name => std::cmp::Ordering::Equal,
        SortOrder::Size => right.bytes.cmp(&left.bytes),
        SortOrder::CollectedFirst => (right.mark.starred || right.project_mark.starred)
            .cmp(&(left.mark.starred || left.project_mark.starred))
            .then_with(|| {
                right
                    .collected_id
                    .is_some()
                    .cmp(&left.collected_id.is_some())
            })
            .then_with(|| right.modified.cmp(&left.modified)),
    };
    date_order
        .then_with(|| left.name_key().cmp(right.name_key()))
        .then_with(|| left.full.cmp(&right.full))
}

pub(in crate::knowledge_ui) fn scan_roots(
    roots: &[Root],
    collected: &[(PathBuf, String)],
    cancel: &Cancellation,
) -> Result<ScanOutcome, ()> {
    scan_roots_with_depth(roots, collected, None, cancel)
}

// Hold only row indices during discovery. The path in each row remains
// the equality check, including for hash collisions and overlapping roots.
// Row indices are discarded before sorting the inventory.
#[derive(Default)]
struct Inventory {
    files: Vec<SourceFile>,
    paths: hashbrown::HashTable<usize>,
    hasher: RandomState,
}

impl Inventory {
    fn contains(&self, path: &Path) -> bool {
        self.paths
            .find(self.hasher.hash_one(path), |&i| self.files[i].full == path)
            .is_some()
    }

    fn insert(&mut self, file: SourceFile) {
        let hash = self.hasher.hash_one(&file.full);
        if let hashbrown::hash_table::Entry::Vacant(slot) = self.paths.entry(
            hash,
            |&i| self.files[i].full == file.full,
            |&i| self.hasher.hash_one(&self.files[i].full),
        ) {
            slot.insert(self.files.len());
            self.files.push(file);
        }
    }

    fn rollback(&mut self, start: usize) {
        self.paths.retain(|i| *i < start);
        self.files.truncate(start);
    }
}

pub(in crate::knowledge_ui) fn scan_roots_with_depth(
    roots: &[Root],
    collected: &[(PathBuf, String)],
    depth: Option<usize>,
    cancel: &Cancellation,
) -> Result<ScanOutcome, ()> {
    cancel.check().map_err(|_| ())?;
    let collected: HashMap<_, _> = collected.iter().map(|(path, id)| (path, id)).collect();
    let mut inventory = Inventory::default();
    let mut truncated = false;
    let mut git_partial = false;
    for root in roots {
        cancel.check().map_err(|_| ())?;
        let Ok(identity) = local_source::root_identity(&root.path) else {
            truncated = true;
            continue;
        };
        if identity.key_bytes().as_slice() != root.identity {
            truncated = true;
            continue;
        }
        let root_identity = FileIdentity {
            device: identity.device,
            inode: identity.inode,
        };
        let start = inventory.files.len();
        let mut git = Classifier::new(&root.path, cancel);
        let result = visit_local_index_for_browse(
            &root.path,
            root_identity,
            jwm_file_core::WalkOptions {
                depth: depth.unwrap_or(RESEARCH_WALK_OPTIONS.depth),
                ..RESEARCH_WALK_OPTIONS
            },
            cancel,
            |entry, created| {
                if entry.kind == FileKind::Directory {
                    git.inspect(&root.path.join(entry.relative), cancel);
                    return;
                }
                if entry.kind != FileKind::Regular {
                    return;
                }
                let full = root.path.join(entry.relative);
                let git_tracked = git.contains(&full);
                if entry
                    .relative
                    .parent()
                    .into_iter()
                    .flat_map(Path::components)
                    .any(|part| {
                        GENERATED_DIRS
                            .iter()
                            .any(|directory| part.as_os_str() == *directory)
                    })
                    && !git_tracked
                {
                    return;
                }
                let Some(category) = FileCategory::of_path(entry.relative)
                    .or(git_tracked.then_some(FileCategory::Code))
                else {
                    return;
                };
                if inventory.files.len() >= MAX_FILES {
                    truncated = true;
                    return;
                }
                let collected_id = collected.get(&full).map(|id| (*id).clone());
                match from_metadata(
                    root,
                    root_identity,
                    entry,
                    created,
                    category,
                    git_tracked,
                    collected_id,
                ) {
                    Some(file) => inventory.insert(file),
                    None => truncated = true,
                }
            },
        );
        cancel.check().map_err(|_| ())?;
        git_partial |= git.incomplete;
        match result {
            Ok(summary) => truncated |= summary.incomplete,
            Err(_) => truncated = true,
        }

        // Git can name tracked files inside hidden/generated directories that the
        // asset traversal intentionally omits. Observe those exact index paths
        // through the same constrained root before exposing them to the reader.
        for full in git.paths_within(&root.path) {
            cancel.check().map_err(|_| ())?;
            if inventory.contains(&full) {
                continue;
            }
            if inventory.files.len() >= MAX_FILES {
                truncated = true;
                break;
            }
            let Ok(relative) = full.strip_prefix(&root.path) else {
                continue;
            };
            if depth.is_some_and(|depth| relative.components().count() > depth + 1) {
                truncated = true;
                continue;
            }
            let Some(parent) = relative.parent() else {
                continue;
            };
            let parent_path = if parent.as_os_str().is_empty() {
                root.path.clone()
            } else {
                root.path.join(parent)
            };
            let Ok(directory) = local_source::root_identity(&parent_path) else {
                continue;
            };
            let parent_identity = FileIdentity {
                device: directory.device,
                inode: directory.inode,
            };
            let Some(name) = relative.file_name() else {
                continue;
            };
            let key = jwm_file_core::IndexChildKey {
                directory: parent.into(),
                directory_identity: parent_identity,
                name: name.into(),
            };
            let Ok(jwm_file_core::IndexChildState::Present {
                kind: FileKind::Regular,
                identity: item,
            }) = jwm_file_core::observe_index_child(&root.path, root_identity, &key, cancel)
            else {
                continue;
            };
            let category = FileCategory::of_path(relative).unwrap_or(FileCategory::Code);
            if let Some(file) = observe_file(
                root,
                root_identity,
                IndexEntry {
                    relative,
                    parent_identity,
                    identity: item,
                    kind: FileKind::Regular,
                    bytes: None,
                    modified: None,
                },
                category,
                true,
                collected.get(&full).map(|id| (*id).clone()),
                cancel,
            ) {
                inventory.insert(file);
            }
        }
        if local_source::root_identity(&root.path).ok() != Some(identity) {
            inventory.rollback(start);
            truncated = true;
        }
    }
    cancel.check().map_err(|_| ())?;
    let mut files = inventory.files;
    drop(inventory.paths);
    files.shrink_to_fit();
    sort_files(&mut files, SortOrder::RecentlyAdded);
    Ok(ScanOutcome {
        files,
        truncated,
        git_partial,
    })
}

pub(in crate::knowledge_ui) fn observe_path(
    root: &Root,
    path: &Path,
    expected: FileIdentity,
    collected_id: Option<String>,
    cancel: &Cancellation,
) -> Option<SourceFile> {
    let root_id = local_source::root_identity(&root.path).ok()?;
    if root_id.key_bytes().as_slice() != root.identity {
        return None;
    }
    let relative = path.strip_prefix(&root.path).ok()?;
    let parent = relative.parent()?;
    let parent_path = if parent.as_os_str().is_empty() {
        root.path.clone()
    } else {
        root.path.join(parent)
    };
    let parent_id = local_source::root_identity(&parent_path).ok()?;
    let root_identity = FileIdentity {
        device: root_id.device,
        inode: root_id.inode,
    };
    let parent_identity = FileIdentity {
        device: parent_id.device,
        inode: parent_id.inode,
    };
    let source = observe_file(
        root,
        root_identity,
        IndexEntry {
            relative,
            parent_identity,
            identity: expected,
            kind: FileKind::Regular,
            bytes: None,
            modified: None,
        },
        FileCategory::of_path(relative).unwrap_or(FileCategory::Code),
        false,
        collected_id,
        cancel,
    )?;
    if local_source::root_identity(&root.path).ok() != Some(root_id) {
        return None;
    }
    Some(source)
}

fn observe_file(
    root: &Root,
    root_identity: FileIdentity,
    entry: IndexEntry<'_>,
    category: FileCategory,
    git_tracked: bool,
    collected_id: Option<String>,
    cancel: &Cancellation,
) -> Option<SourceFile> {
    let IndexEntry {
        relative,
        parent_identity,
        identity,
        ..
    } = entry;
    let source = open_indexed_preview(
        &root.path,
        root_identity,
        relative,
        parent_identity,
        identity,
        cancel,
    )
    .ok()?;
    let metadata = source.clone_input().ok()?.metadata().ok()?;
    from_metadata(
        root,
        root_identity,
        IndexEntry {
            bytes: Some(metadata.len()),
            modified: metadata.modified().ok(),
            ..entry
        },
        metadata.created().ok(),
        category,
        git_tracked,
        collected_id,
    )
}

// A walk already pinned the parent and leaf. Keep their witnesses for the
// preview/collect paths, which revalidate them before reading any content.
fn from_metadata(
    root: &Root,
    root_identity: FileIdentity,
    entry: IndexEntry<'_>,
    created: Option<SystemTime>,
    category: FileCategory,
    git_tracked: bool,
    collected_id: Option<String>,
) -> Option<SourceFile> {
    static EMPTY_MARK: LazyLock<Arc<SourceMark>> = LazyLock::new(Arc::default);
    let IndexEntry {
        relative,
        parent_identity,
        identity,
        ..
    } = entry;
    let modified = entry.modified.unwrap_or(UNIX_EPOCH);
    let added = created.unwrap_or(modified);
    let full = root.path.join(relative);
    // Borrow plain lowercase paths directly. Escaped names need the same
    // lossless spelling the list uses, including invalid UTF-8 and quotes.
    let folded = if full.as_os_str().as_encoded_bytes().iter().all(|&byte| {
        (b' '..=b'~').contains(&byte)
            && !byte.is_ascii_uppercase()
            && !matches!(byte, b'\\' | b'\'' | b'"')
    }) {
        None
    } else {
        let mut text = display_native_name(full.as_os_str());
        if text.is_ascii() {
            text.make_ascii_lowercase();
        } else {
            text = text.to_lowercase();
        }
        Some(text.into_boxed_str())
    };
    let name_start = folded
        .as_deref()
        .map_or_else(|| full.as_os_str().as_encoded_bytes(), str::as_bytes)
        .iter()
        .rposition(|&byte| byte == b'/')
        .map_or(0, |index| index + 1);
    Some(SourceFile {
        root: root.path.clone(),
        root_identity,
        folded,
        name_start,
        relative: relative.into(),
        full,
        identity,
        parent_identity,
        category,
        git_tracked,
        collected_id,
        added,
        modified,
        bytes: entry.bytes?,
        mark: EMPTY_MARK.clone(),
        project_mark: EMPTY_MARK.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink, time::Duration};

    #[test]
    fn filename_query_roundtrips_displayed_native_names_notes_and_directory_terms() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let base = std::env::temp_dir().join(format!(
            "jwm-source-query-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        let raw = OsStr::from_bytes(b"memo-\x80.md");
        let literal = OsStr::new(r"memo-\x80.md");
        let replacement = OsStr::new("memo-�.md");
        let quote = OsStr::new("Ray's.md");
        let newline = OsStr::new("row\nbreak.md");
        fs::create_dir(&base).unwrap();
        for name in [
            raw,
            literal,
            replacement,
            quote,
            newline,
            OsStr::new("x80.md"),
        ] {
            fs::write(base.join(name), "fixture").unwrap();
        }
        for name in [
            OsStr::from_bytes(b"reports-\x80"),
            OsStr::new(r"reports-\x80"),
            OsStr::new("reports-�"),
            OsStr::new("reports/nested"),
        ] {
            fs::create_dir_all(base.join(name)).unwrap();
            fs::write(base.join(name).join("summary.txt"), "report").unwrap();
        }
        let root = Root {
            path: base.clone(),
            identity: local_source::root_identity(&base)
                .unwrap()
                .key_bytes()
                .to_vec(),
        };
        let mut files = scan_roots(&[root], &[], &Cancellation::default())
            .unwrap()
            .files;
        fs::remove_dir_all(&base).unwrap();
        assert_eq!(files.len(), 10);
        let quoted = files
            .iter_mut()
            .find(|file| file.relative == Path::new(quote))
            .unwrap();
        Arc::make_mut(&mut quoted.mark).note = "Bob's field notes".into();
        let matched = |text: &str| {
            let query = FilenameQuery::new(text);
            files
                .iter()
                .filter(|file| query.matches(file))
                .map(|file| file.relative.clone())
                .collect::<Vec<_>>()
        };
        for name in [raw, literal, replacement, quote, newline] {
            let shown = jwm_file_core::display_native_name(name);
            assert_eq!(matched(&shown), [PathBuf::from(name)], "{shown:?}");
        }
        assert_eq!(matched(r"\x80.md"), [PathBuf::from(raw)]);
        assert_eq!(matched(r"\\x80.md"), [PathBuf::from(literal)]);
        assert_eq!(matched("Ray's"), [PathBuf::from(quote)]);
        assert_eq!(matched("BOB's notes"), [PathBuf::from(quote)]);
        for folder in [
            OsStr::from_bytes(b"reports-\x80"),
            OsStr::new(r"reports-\x80"),
            OsStr::new("reports-�"),
        ] {
            let name = jwm_file_core::display_native_name(folder);
            assert_eq!(
                matched(&format!("dir:{name} summary")),
                [Path::new(folder).join("summary.txt")]
            );
        }
        assert_eq!(
            matched(r"folder:reports\nested"),
            [PathBuf::from("reports/nested/summary.txt")]
        );
    }

    #[test]
    fn overlapping_sources_deduplicate_paths_and_preserve_raw_names_and_witnesses() {
        use std::os::unix::ffi::OsStrExt;
        let base = std::env::temp_dir().join(format!(
            "jwm-overlap-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        let project = base.join("Reports");
        fs::create_dir_all(&project).unwrap();
        let name = std::ffi::OsStr::from_bytes(b"SUMMARY-\xff.md");
        let original = project.join(name);
        fs::write(&original, "first").unwrap();
        fs::write(base.join(name), "second").unwrap();
        let root = |path: &Path| Root {
            path: path.to_owned(),
            identity: local_source::root_identity(path)
                .unwrap()
                .key_bytes()
                .to_vec(),
        };
        let cancel = Cancellation::default();
        let outcome = scan_roots(&[root(&base), root(&project)], &[], &cancel).unwrap();
        assert_eq!(outcome.files.len(), 2);
        assert!(!outcome.truncated);
        let query = FilenameQuery::new("dir:reports SUMMARY");
        let matches: Vec<_> = outcome
            .files
            .iter()
            .filter(|file| query.matches(file))
            .collect();
        assert_eq!(matches.len(), 1);
        let file = matches[0];
        assert_eq!(project_path(file), Some(project.as_path()));
        assert_eq!(file.full, original);
        assert_eq!(file.bytes, 5);
        assert!(Arc::ptr_eq(&file.mark, &file.project_mark));
        fs::rename(&original, project.join("saved.md")).unwrap();
        fs::write(&original, "replacement").unwrap();
        assert!(
            open_indexed_preview(
                &file.root,
                file.root_identity,
                &file.relative,
                file.parent_identity,
                file.identity,
                &cancel
            )
            .is_err()
        );

        let mut inventory = Inventory::default();
        for file in &outcome.files {
            inventory.insert(file.clone());
        }
        inventory.rollback(1);
        assert!(inventory.contains(&outcome.files[0].full));
        assert!(!inventory.contains(&outcome.files[1].full));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn scoped_discovery_stops_at_its_directory_horizon() {
        let folder = std::env::temp_dir().join(format!(
            "jwm-catalog-depth-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        let at_limit: PathBuf = std::iter::repeat_n("nested", 8).collect();
        let at_limit = folder.join(at_limit);
        let deeper = at_limit.join("deeper");
        fs::create_dir_all(&deeper).unwrap();
        fs::write(at_limit.join("included.md"), "eligible report").unwrap();
        fs::write(deeper.join("outside.md"), "deep report").unwrap();
        let root = Root {
            identity: local_source::root_identity(&folder)
                .unwrap()
                .key_bytes()
                .to_vec(),
            path: folder.clone(),
        };
        let cancel = Cancellation::default();
        let scoped =
            scan_roots_with_depth(std::slice::from_ref(&root), &[], Some(8), &cancel).unwrap();
        assert_eq!(scoped.files.len(), 1);
        assert!(scoped.truncated);
        assert_eq!(scoped.files[0].full, at_limit.join("included.md"));
        assert_eq!(scan_roots(&[root], &[], &cancel).unwrap().files.len(), 2);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn discovers_recent_files_past_the_old_limit_and_checks_root_identity() {
        let folder = std::env::temp_dir().join(format!(
            "jwm-source-catalog-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&folder).unwrap();
        for number in 0..2_010 {
            fs::write(folder.join(format!("record-{number:04}.md")), "# Report").unwrap();
        }
        fs::create_dir(folder.join(".hidden")).unwrap();
        fs::write(folder.join(".hidden/hidden.md"), "hidden").unwrap();
        fs::write(folder.join("table.csv"), "step,value\n1,2").unwrap();
        symlink(folder.join("record-0000.md"), folder.join("linked.md")).unwrap();
        let identity = local_source::root_identity(&folder).unwrap();
        let root = Root {
            path: folder.clone(),
            identity: identity.key_bytes().to_vec(),
        };
        let mut outcome =
            scan_roots(std::slice::from_ref(&root), &[], &Cancellation::default()).unwrap();
        assert!(!outcome.truncated);
        assert_eq!(outcome.files.len(), 2_011);
        assert_eq!(
            outcome
                .files
                .iter()
                .filter(|file| file.category == FileCategory::Table)
                .count(),
            1
        );
        assert!(
            !outcome
                .files
                .iter()
                .any(|file| file.relative == Path::new("linked.md"))
        );
        let newest = outcome
            .files
            .iter_mut()
            .find(|file| file.relative == Path::new("record-2009.md"))
            .unwrap();
        newest.added = UNIX_EPOCH + Duration::from_secs(10_000_000_000);
        sort_files(&mut outcome.files, SortOrder::RecentlyAdded);
        assert_eq!(outcome.files[0].relative, Path::new("record-2009.md"));
        let replacement = Root {
            identity: vec![0; root.identity.len()],
            ..root
        };
        let rejected = scan_roots(&[replacement], &[], &Cancellation::default()).unwrap();
        assert!(rejected.files.is_empty());
        assert!(rejected.truncated);
        let cancelled = Cancellation::default();
        cancelled.cancel();
        assert!(scan_roots(&[], &[], &cancelled).is_err());
        assert!(
            scan_roots(
                &[Root {
                    path: folder.clone(),
                    identity: identity.key_bytes().to_vec()
                }],
                &[],
                &cancelled
            )
            .is_err()
        );
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn folder_scope_queries_and_time_filters_compose_before_sorting() {
        let folder = std::env::temp_dir().join(format!(
            "jwm-source-filters-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(folder.join("project/eval/plots")).unwrap();
        fs::write(folder.join("project/eval/report.html"), "<h1>Result</h1>").unwrap();
        fs::write(folder.join("project/eval/plots/curve.txt"), "curve").unwrap();
        fs::write(
            folder.join("project/summary.canvas.tsx"),
            "export default function Summary() {} ",
        )
        .unwrap();
        let identity = local_source::root_identity(&folder).unwrap();
        let root = Root {
            path: folder.clone(),
            identity: identity.key_bytes().to_vec(),
        };
        let mut outcome = scan_roots(&[root], &[], &Cancellation::default()).unwrap();
        assert_eq!(outcome.files.len(), 3);
        assert!(
            outcome
                .files
                .iter()
                .any(|file| file.category == FileCategory::Html)
        );
        assert!(
            outcome
                .files
                .iter()
                .any(|file| file.category == FileCategory::Canvas)
        );
        let mut scope = BrowseScope {
            project: Some(folder.join("project")),
            folder: Some(folder.join("project/eval")),
            ..BrowseScope::default()
        };
        let now = SystemTime::now();
        assert_eq!(
            outcome
                .files
                .iter()
                .filter(|file| scope.matches(file, now))
                .count(),
            2
        );
        scope.direct_only = true;
        assert_eq!(
            outcome
                .files
                .iter()
                .filter(|file| scope.matches(file, now))
                .count(),
            1
        );
        assert_eq!(
            outcome
                .files
                .iter()
                .filter(|file| FilenameQuery::new("dir:eval report").matches(file))
                .count(),
            1
        );
        assert_eq!(
            outcome
                .files
                .iter()
                .filter(|file| FilenameQuery::new("folder:plots curve").matches(file))
                .count(),
            1
        );
        let report = outcome
            .files
            .iter_mut()
            .find(|file| file.category == FileCategory::Html)
            .unwrap();
        report.modified = now - Duration::from_secs(8 * 86_400);
        Arc::make_mut(&mut report.mark).note = "verified robot experiment".into();
        Arc::make_mut(&mut report.mark).starred = true;
        assert!(FilenameQuery::new("robot experiment").matches(report));
        scope.age_days = 7;
        assert!(!scope.matches(report, now));
        sort_files(&mut outcome.files, SortOrder::CollectedFirst);
        assert_eq!(outcome.files[0].category, FileCategory::Html);
        sort_files(&mut outcome.files, SortOrder::Size);
        assert!(
            outcome
                .files
                .windows(2)
                .all(|pair| pair[0].bytes >= pair[1].bytes)
        );
        fs::remove_dir_all(folder).unwrap();
    }
}
