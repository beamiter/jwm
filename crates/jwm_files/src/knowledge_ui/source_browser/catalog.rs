//! Bounded source discovery for the Knowledge landing page.

use super::super::{code_workspace, image_workspace, media_workspace, pdf, text_workspace};
use jwm_content_index::RESEARCH_WALK_OPTIONS;
use jwm_file_core::{
    Cancellation, FileIdentity, FileKind, open_indexed_preview, visit_local_index,
};
use jwm_knowledge::{local_source, store::Root};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_FILES: usize = 120_000;
const GENERATED_DIRS: &[&str] = &["node_modules", "target", "__pycache__", "dist", "build"];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum FileCategory {
    #[default]
    All,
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
    pub(super) const ALL: [Self; 10] = [
        Self::All,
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

    pub(super) fn id(self) -> &'static str {
        match self {
            Self::All => "all",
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

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::All => "全部类型",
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

    pub(super) fn matches(self, file: &SourceFile) -> bool {
        self == Self::All || self == file.category
    }

    pub(super) fn of_path(path: &Path) -> Option<Self> {
        let extension = |names: &[&str]| {
            path.extension()
                .is_some_and(|ext| names.iter().any(|name| ext.eq_ignore_ascii_case(name)))
        };
        if extension(&["csv", "tsv"]) {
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
pub(super) enum SortOrder {
    #[default]
    RecentlyAdded,
    RecentlyModified,
    Name,
}

impl SortOrder {
    pub(super) const ALL: [Self; 3] = [Self::RecentlyAdded, Self::RecentlyModified, Self::Name];

    pub(super) fn id(self) -> &'static str {
        match self {
            Self::RecentlyAdded => "recently-added",
            Self::RecentlyModified => "recently-modified",
            Self::Name => "name",
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::RecentlyAdded => "最近加入",
            Self::RecentlyModified => "最近修改",
            Self::Name => "文件名",
        }
    }
}

#[derive(Clone)]
pub(super) struct SourceFile {
    pub(super) root: PathBuf,
    pub(super) root_identity: FileIdentity,
    pub(super) relative: PathBuf,
    pub(super) full: PathBuf,
    pub(super) identity: FileIdentity,
    pub(super) parent_identity: FileIdentity,
    pub(super) category: FileCategory,
    pub(super) collected_id: Option<String>,
    /// Filesystem creation time, falling back to modification time when unavailable.
    pub(super) added: SystemTime,
    pub(super) modified: SystemTime,
    pub(super) search_key: String,
    name_key: String,
}

pub(super) struct ScanOutcome {
    pub(super) files: Vec<SourceFile>,
    pub(super) truncated: bool,
}

pub(super) fn sort_files(files: &mut [SourceFile], order: SortOrder) {
    files.sort_by(|left, right| {
        let date_order = match order {
            SortOrder::RecentlyAdded => right.added.cmp(&left.added),
            SortOrder::RecentlyModified => right.modified.cmp(&left.modified),
            SortOrder::Name => std::cmp::Ordering::Equal,
        };
        date_order
            .then_with(|| left.name_key.cmp(&right.name_key))
            .then_with(|| left.full.cmp(&right.full))
    });
}

pub(super) fn scan_roots(
    roots: &[Root],
    collected: &[(PathBuf, String)],
    cancel: &Cancellation,
) -> Result<ScanOutcome, ()> {
    cancel.check().map_err(|_| ())?;
    let collected: HashMap<_, _> = collected.iter().map(|(path, id)| (path, id)).collect();
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    let mut truncated = false;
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
        let result = visit_local_index(
            &root.path,
            root_identity,
            RESEARCH_WALK_OPTIONS,
            cancel,
            |entry| {
                if entry.kind != FileKind::Regular {
                    return;
                }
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
                {
                    return;
                }
                let Some(category) = FileCategory::of_path(entry.relative) else {
                    return;
                };
                let full = root.path.join(entry.relative);
                if files.len() >= MAX_FILES {
                    truncated = true;
                    return;
                }
                if !seen.insert(full.clone()) {
                    return;
                }
                let metadata = open_indexed_preview(
                    &root.path,
                    root_identity,
                    entry.relative,
                    entry.parent_identity,
                    entry.identity,
                    cancel,
                )
                .and_then(|source| {
                    source
                        .clone_input()
                        .and_then(|file| file.metadata())
                        .map_err(jwm_file_core::PreviewError::Io)
                });
                let Ok(metadata) = metadata else {
                    truncated = true;
                    return;
                };
                let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
                let added = metadata.created().unwrap_or(modified);
                let relative = entry.relative.to_path_buf();
                let collected_id = collected.get(&full).map(|id| (*id).clone());
                files.push(SourceFile {
                    root: root.path.clone(),
                    root_identity,
                    search_key: relative.to_string_lossy().to_lowercase(),
                    name_key: relative
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_lowercase(),
                    relative,
                    full,
                    identity: entry.identity,
                    parent_identity: entry.parent_identity,
                    category,
                    collected_id,
                    added,
                    modified,
                });
            },
        );
        cancel.check().map_err(|_| ())?;
        match result {
            Ok(summary) => truncated |= summary.incomplete,
            Err(_) => truncated = true,
        }
        if local_source::root_identity(&root.path).ok() != Some(identity) {
            files.retain(|file| {
                if file.root == root.path {
                    seen.remove(&file.full);
                    false
                } else {
                    true
                }
            });
            truncated = true;
        }
    }
    cancel.check().map_err(|_| ())?;
    sort_files(&mut files, SortOrder::RecentlyAdded);
    Ok(ScanOutcome { files, truncated })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink, time::Duration};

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
        let mut outcome = scan_roots(&[root.clone()], &[], &Cancellation::default()).unwrap();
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
}
