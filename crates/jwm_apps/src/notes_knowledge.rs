//! Opt-in portable document identities and a bounded, derived knowledge index.
use super::{MAX_TEXT_BYTES, read_limited};
use jwm_content_core::FileVersion;
use std::{
    collections::HashMap,
    fs,
    io::{Read, Write},
    os::fd::AsRawFd,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

const PREFIX: &str = "<!-- jwm-document-id: ";
const MAX_FILES: usize = 2048;
const MAX_BYTES: usize = 32 * 1024 * 1024;

fn source_spans(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut spans = Vec::new();
    let mut fence = None;
    let mut offset = 0;
    let mut inline = 0;
    let mut runs: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut position = 0;
    while position < text.len() {
        if text.as_bytes()[position] == b'`' {
            let count = text.as_bytes()[position..]
                .iter()
                .take_while(|byte| **byte == b'`')
                .count();
            runs.entry(count).or_default().push(position);
            position += count;
        } else {
            position += 1;
        }
    }
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start_matches(' ');
        let indent = line.len() - trimmed.len();
        let marker = trimmed.as_bytes().first().copied();
        let count = marker
            .map(|marker| trimmed.bytes().take_while(|b| *b == marker).count())
            .unwrap_or(0);
        if indent <= 3
            && matches!(marker, Some(b'`' | b'~'))
            && count >= 3
            && (inline == 0 || fence.is_some())
        {
            if let Some((character, length)) = fence {
                if marker == Some(character)
                    && count >= length
                    && trimmed[count..].trim().is_empty()
                {
                    fence = None;
                }
            } else if inline == 0 {
                fence = Some((marker.unwrap(), count));
            }
            offset += line.len();
            continue;
        }
        if fence.is_none() {
            let mut start = 0;
            let mut index = 0;
            while index < line.len() {
                if line.as_bytes()[index] == b'`' {
                    let count = line.as_bytes()[index..]
                        .iter()
                        .take_while(|b| **b == b'`')
                        .count();
                    if inline == 0 {
                        let has_close = runs.get(&count).is_some_and(|positions| {
                            positions.last().is_some_and(|last| *last > offset + index)
                        });
                        if !has_close {
                            index += count;
                            continue;
                        }
                        if start < index {
                            spans.push(offset + start..offset + index);
                        }
                        inline = count;
                    } else if count == inline {
                        inline = 0;
                    }
                    index += count;
                    start = index;
                } else {
                    index += 1;
                }
            }
            if inline == 0 && start < line.len() {
                spans.push(offset + start..offset + line.len());
            }
        }
        offset += line.len();
    }
    spans
}

pub(super) fn document_id(text: &str) -> Result<Option<String>, String> {
    let mut found = None;
    let spans = source_spans(text);
    let mut offset = 0;
    for raw in text.split_inclusive('\n') {
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.starts_with(PREFIX) {
            let index = spans.partition_point(|span| span.end <= offset);
            if spans
                .get(index)
                .is_some_and(|span| span.start <= offset && span.end >= offset + line.len())
            {
                let id = line
                    .strip_prefix(PREFIX)
                    .and_then(|line| line.strip_suffix(" -->"))
                    .filter(|id| valid_id(id))
                    .ok_or("笔记的文档 ID 无效，请检查元数据。")?;
                if found.is_some() {
                    return Err("笔记包含多个文档 ID，无法确定身份。".into());
                }
                found = Some(id.to_owned());
            }
        }
        offset += raw.len();
    }
    Ok(found)
}

pub(super) fn restore_identity(text: &str, identity: &str) -> Result<String, String> {
    let spans = source_spans(text);
    let canonical = format!("{PREFIX}{identity} -->");
    let mut result = String::new();
    let mut offset = 0;
    let mut inserted = false;
    for raw in text.split_inclusive('\n') {
        let line = raw.trim_end_matches(['\r', '\n']);
        let index = spans.partition_point(|span| span.end <= offset);
        if line.starts_with(PREFIX)
            && spans
                .get(index)
                .is_some_and(|span| span.start <= offset && span.end >= offset + line.len())
        {
            if !inserted {
                result.push_str(&canonical);
                inserted = true;
            }
            result.push_str(&raw[line.len()..]);
        } else {
            result.push_str(raw);
        }
        offset += raw.len();
    }
    if !inserted {
        let appended = with_identity(&result, identity);
        if document_id(&appended)?.as_deref() == Some(identity) {
            return Ok(appended);
        }
        let mut insertion = 0;
        if result.starts_with("---\n") || result.starts_with("---\r\n") {
            let mut offset = 0;
            for (index, line) in result.split_inclusive('\n').enumerate() {
                offset += line.len();
                if index > 0 && matches!(line.trim(), "---" | "...") {
                    insertion = offset;
                    break;
                }
            }
        }
        result.insert_str(insertion, &format!("{canonical}\n"));
    }
    if document_id(&result)?.as_deref() != Some(identity) {
        return Err("此版本无法保留当前文档 ID，当前内容已保留。".into());
    }
    Ok(result)
}

fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub(super) fn new_id() -> Result<String, String> {
    let mut bytes = [0; 16];
    fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .map_err(|e| e.to_string())?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

pub(super) fn with_identity(text: &str, id: &str) -> String {
    format!("{text}\n{PREFIX}{id} -->\n")
}

type LinkTarget = (std::ops::Range<usize>, String, Option<String>);

pub(super) fn links(text: &str) -> Vec<(std::ops::Range<usize>, String)> {
    link_targets(text)
        .into_iter()
        .map(|(range, id, _)| (range, id))
        .collect()
}

pub(super) fn link_targets(text: &str) -> Vec<LinkTarget> {
    let mut result = Vec::new();
    for span in source_spans(text) {
        let source = &text[span.clone()];
        let mut start = 0;
        while let Some(offset) = source[start..].find("[[id:") {
            let begin = start + offset;
            let Some(end) = source[begin + 5..]
                .find("]]")
                .map(|offset| begin + 5 + offset)
            else {
                break;
            };
            let target = source[begin + 5..end].split('|').next().unwrap();
            let (id, block) = target
                .split_once('#')
                .map_or((target, None), |(id, block)| (id, Some(block)));
            if valid_id(id) && block.is_none_or(valid_id) {
                result.push((
                    span.start + begin..span.start + end + 2,
                    id.to_owned(),
                    block.map(str::to_owned),
                ));
            }
            start = end + 2;
        }
    }
    result
}

/// Portable tag metadata lives on standalone Markdown comment lines.
pub(super) fn tags(text: &str) -> std::collections::BTreeSet<String> {
    let prefix = "<!-- jwm-tags: ";
    let spans = source_spans(text);
    let mut result = std::collections::BTreeSet::new();
    let mut offset = 0;
    for raw in text.split_inclusive('\n') {
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(value) = line
            .strip_prefix(prefix)
            .and_then(|line| line.strip_suffix(" -->"))
        {
            let index = spans.partition_point(|span| span.end <= offset);
            if spans
                .get(index)
                .is_some_and(|span| span.start <= offset && span.end >= offset + line.len())
            {
                let values: Vec<_> = value.split(',').map(str::trim).collect();
                if values.len() <= 64
                    && values
                        .iter()
                        .all(|tag| tag.chars().count() <= 64 && valid_tag(tag))
                {
                    result.extend(values.into_iter().map(str::to_lowercase));
                    if result.len() > 64 {
                        return std::collections::BTreeSet::new();
                    }
                }
            }
        }
        offset += raw.len();
    }
    result
}

fn valid_tag(tag: &str) -> bool {
    // Search queries are already lowercase. Unicode casing can expand a
    // 64-character source name, so validate the normalized form separately.
    !tag.is_empty()
        && tag.chars().count() <= 128
        && tag.chars().all(|character| {
            character.is_alphanumeric()
                || matches!(character, '\u{0300}'..='\u{036f}' | '-' | '_' | '/' | '.')
        })
}

pub(super) fn query_text(query: &str) -> Option<&str> {
    let mut remainder = query;
    while let Some(tag) = remainder.strip_prefix("tag:") {
        let end = tag.find(char::is_whitespace).unwrap_or(tag.len());
        if !valid_tag(&tag[..end]) {
            return None;
        }
        remainder = tag[end..].trim_start();
    }
    Some(remainder)
}

pub(super) fn matches_query(text: &str, query: &str) -> bool {
    let Some(remainder) = query_text(query) else {
        return false;
    };
    let mut filters = query;
    if filters != remainder {
        let available = tags(text);
        while let Some(tag) = filters.strip_prefix("tag:") {
            let end = tag.find(char::is_whitespace).unwrap_or(tag.len());
            if !available.contains(&tag[..end]) {
                return false;
            }
            filters = tag[end..].trim_start();
        }
    }
    remainder.is_empty() || text.to_lowercase().contains(remainder)
}

pub(super) struct Entry {
    pub path: PathBuf,
    pub title: String,
    id: Option<String>,
    links: Vec<String>,
    version: FileVersion,
    signature: Vec<i64>,
}

pub(super) struct Index {
    entries: Vec<Entry>,
}
impl Index {
    pub fn rebuild(root: &Path) -> Result<Self, String> {
        Self::refresh(root, || false)
    }

    pub fn refresh(root: &Path, cancelled: impl Fn() -> bool) -> Result<Self, String> {
        let root_file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(root)
            .map_err(|e| e.to_string())?;
        let anchored_root = PathBuf::from(format!("/proc/self/fd/{}", root_file.as_raw_fd()));
        let cached = Self::load_cache(&anchored_root);
        let mut reused = 0;
        let mut pending = vec![(
            root.to_path_buf(),
            root_file.try_clone().map_err(|e| e.to_string())?,
            0,
        )];
        let mut entries = Vec::new();
        let mut bytes = 0;
        let mut visited = 0;
        while let Some((directory, opened_directory, depth)) = pending.pop() {
            let anchored = PathBuf::from(format!("/proc/self/fd/{}", opened_directory.as_raw_fd()));
            for item in fs::read_dir(&anchored).map_err(|e| e.to_string())? {
                if cancelled() {
                    return Err("知识索引已取消。".into());
                }
                visited += 1;
                if visited > MAX_FILES * 4 {
                    return Err("知识索引目录项超过 8192 项。".into());
                }
                let item = item.map_err(|e| e.to_string())?;
                let path = directory.join(item.file_name());
                let anchored_path = anchored.join(item.file_name());
                let kind = item.file_type().map_err(|e| e.to_string())?;
                if kind.is_dir() {
                    if item.file_name().as_bytes().starts_with(b".") {
                        continue;
                    }
                    if depth == 16 {
                        return Err("知识索引目录深度超过 16 层。".into());
                    }
                    let child = fs::OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                        .open(&anchored_path)
                        .map_err(|e| e.to_string())?;
                    pending.push((path, child, depth + 1));
                    continue;
                }
                if !kind.is_file()
                    || !path.extension().is_some_and(|extension| {
                        ["md", "markdown", "txt"]
                            .iter()
                            .any(|value| extension.eq_ignore_ascii_case(value))
                    })
                {
                    continue;
                }
                if entries.len() == MAX_FILES {
                    return Err("知识索引超过 2048 篇笔记。".into());
                }
                let file = fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(&anchored_path)
                    .map_err(|e| e.to_string())?;
                let metadata = file.metadata().map_err(|e| e.to_string())?;
                if !metadata.is_file() || metadata.len() > MAX_TEXT_BYTES {
                    return Err("知识索引遇到超过 8 MiB 的笔记。".into());
                }
                let version = FileVersion::from(&metadata);
                bytes += metadata.len() as usize;
                let signature = vec![
                    metadata.dev() as i64,
                    metadata.ino() as i64,
                    metadata.len() as i64,
                    metadata.mtime(),
                    metadata.mtime_nsec(),
                    metadata.ctime(),
                    metadata.ctime_nsec(),
                ];
                if bytes > MAX_BYTES {
                    return Err("知识索引内容超过 32 MiB。".into());
                }
                if let Some(value) = cached.get(&path)
                    && value["signature"] == serde_json::json!(signature)
                    && let Some(entry) = Self::cached_entry(&path, version, &signature, value)
                {
                    if FileVersion::from(&file.metadata().map_err(|e| e.to_string())?) != version
                        || FileVersion::from(
                            &fs::symlink_metadata(&path).map_err(|e| e.to_string())?,
                        ) != version
                    {
                        return Err("建立知识索引期间笔记已更改，请重试。".into());
                    }
                    reused += 1;
                    entries.push(entry);
                    continue;
                }
                let content = read_limited(&file)?;
                let text =
                    std::str::from_utf8(&content).map_err(|_| "知识索引遇到非 UTF-8 笔记。")?;
                if FileVersion::from(&file.metadata().map_err(|e| e.to_string())?) != version
                    || FileVersion::from(&fs::symlink_metadata(&path).map_err(|e| e.to_string())?)
                        != version
                {
                    return Err("建立知识索引期间笔记已更改，请重试。".into());
                }
                entries.push(Entry {
                    path,
                    title: crate::note_title(text),
                    id: document_id(text)?,
                    links: links(text).into_iter().map(|(_, id)| id).collect(),
                    version,
                    signature,
                });
            }
        }
        let mut identities = HashMap::new();
        for entry in &entries {
            if let Some(id) = &entry.id
                && identities.insert(id, &entry.path).is_some()
            {
                return Err(format!(
                    "文档 ID {id} 重复，请为复制的笔记删除 ID 元数据后重新生成链接。"
                ));
            }
        }
        if cancelled() {
            return Err("知识索引已取消。".into());
        }
        let index = Self { entries };
        index.persist(&anchored_root, reused)?;
        Ok(index)
    }

    fn load_cache(root: &Path) -> HashMap<PathBuf, serde_json::Value> {
        let load = || -> Option<HashMap<PathBuf, serde_json::Value>> {
            let file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(root.join(".jwm-knowledge-index.json"))
                .ok()?;
            if !file.metadata().ok()?.is_file() {
                return None;
            }
            let mut content = Vec::new();
            file.take(64 * 1024 * 1024 + 1)
                .read_to_end(&mut content)
                .ok()?;
            if content.len() > 64 * 1024 * 1024 {
                return None;
            }
            let value: serde_json::Value = serde_json::from_slice(&content).ok()?;
            if value["schema_version"] != 3 {
                return None;
            }
            let entries = value["entries"].as_array()?;
            if entries.len() > MAX_FILES {
                return None;
            }
            let mut result = HashMap::new();
            for entry in entries {
                let bytes: Vec<u8> = entry["path_bytes"]
                    .as_array()?
                    .iter()
                    .map(|byte| u8::try_from(byte.as_u64()?).ok())
                    .collect::<Option<_>>()?;
                result.insert(
                    PathBuf::from(std::ffi::OsString::from_vec(bytes)),
                    entry.clone(),
                );
            }
            Some(result)
        };
        load().unwrap_or_default()
    }

    fn cached_entry(
        path: &Path,
        version: FileVersion,
        signature: &[i64],
        value: &serde_json::Value,
    ) -> Option<Entry> {
        let id = if value["id"].is_null() {
            None
        } else {
            let id = value["id"].as_str()?;
            if !valid_id(id) {
                return None;
            }
            Some(id.to_owned())
        };
        let links: Vec<String> = value["links"]
            .as_array()?
            .iter()
            .map(|value| {
                let id = value.as_str()?;
                valid_id(id).then(|| id.to_owned())
            })
            .collect::<Option<_>>()?;
        let title = value["title"].as_str()?;
        if title.chars().count() > 48 {
            return None;
        }
        Some(Entry {
            path: path.to_path_buf(),
            title: title.to_owned(),
            id,
            links,
            version,
            signature: signature.to_vec(),
        })
    }

    fn persist(&self, root: &Path, reused: usize) -> Result<(), String> {
        let snapshot: Vec<_> = self
            .entries
            .iter()
            .map(|entry| {
                serde_json::json!({
                    "path_bytes": entry.path.as_os_str().as_bytes(), "id": entry.id,
                    "title": entry.title, "links": entry.links,
                    "signature": entry.signature,
                })
            })
            .collect();
        let temporary = root.join(format!(".jwm-knowledge-{}.tmp", new_id()?));
        let result = (|| -> std::io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)?;
            file.write_all(&serde_json::to_vec(
                &serde_json::json!({"schema_version": 3, "entries": snapshot, "reused_entries": reused}),
            )?)?;
            file.sync_all()?;
            fs::rename(&temporary, root.join(".jwm-knowledge-index.json"))?;
            fs::File::open(root)?.sync_all()
        })();
        let _ = fs::remove_file(temporary);
        result.map_err(|e| e.to_string())
    }

    pub fn resolve(&self, id: &str) -> Result<PathBuf, String> {
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.id.as_deref() == Some(id))
            .ok_or("链接目标不在当前笔记目录中。")?;
        let metadata = fs::symlink_metadata(&entry.path).map_err(|e| e.to_string())?;
        if !metadata.is_file() || FileVersion::from(&metadata) != entry.version {
            return Err("链接目标已更改，请重试。".into());
        }
        Ok(entry.path.clone())
    }

    pub fn open(&self, id: &str) -> Result<(super::TextFile, String), String> {
        let path = self.resolve(id)?;
        let (document, text) = super::TextFile::load(gio::File::for_path(path))?;
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.id.as_deref() == Some(id))
            .ok_or("链接目标缺失。")?;
        if document.stamp != entry.version || document_id(&text)?.as_deref() != Some(id) {
            return Err("链接目标在读取期间已改变，请重试。".into());
        }
        Ok((document, text))
    }

    pub fn backlink_versions(&self, id: &str) -> HashMap<PathBuf, FileVersion> {
        self.entries
            .iter()
            .filter(|entry| entry.links.iter().any(|link| link == id))
            .map(|entry| (entry.path.clone(), entry.version))
            .collect()
    }

    pub fn backlinks(&self, id: &str) -> Vec<(PathBuf, String)> {
        self.entries
            .iter()
            .filter(|entry| entry.links.iter().any(|link| link == id))
            .map(|entry| (entry.path.clone(), entry.title.clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_link_target_validation_preserves_document_grouping() {
        let id = "0123456789abcdef0123456789abcdef";
        let block = "fedcba9876543210fedcba9876543210";
        let text = format!("[[id:{id}#{block}|block]] [[id:{id}|doc]] [[id:{id}#bad|bad]]");
        let targets = link_targets(&text);
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].1, id);
        assert_eq!(targets[0].2.as_deref(), Some(block));
        assert!(targets[1].2.is_none());
        assert_eq!(
            links(&text)
                .iter()
                .map(|(_, id)| id.as_str())
                .collect::<Vec<_>>(),
            vec![id, id]
        );
    }

    #[test]
    fn persisted_index_reuses_unchanged_documents_and_invalidates_edits_moves_and_corruption() {
        let dir = std::env::temp_dir().join(format!("jwm-knowledge-cache-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let id = "0123456789abcdef0123456789abcdef";
        let target = dir.join("target.md");
        let source = dir.join("source.md");
        fs::write(&target, with_identity("Target", id)).unwrap();
        fs::write(&source, format!("Source [[id:{id}|Target]]")).unwrap();
        let reused = || -> u64 {
            let value: serde_json::Value =
                serde_json::from_slice(&fs::read(dir.join(".jwm-knowledge-index.json")).unwrap())
                    .unwrap();
            value["reused_entries"].as_u64().unwrap()
        };
        assert_eq!(Index::rebuild(&dir).unwrap().backlinks(id).len(), 1);
        assert_eq!(reused(), 0);
        Index::rebuild(&dir).unwrap();
        assert_eq!(reused(), 2);
        fs::write(&source, "Source without links").unwrap();
        assert!(Index::rebuild(&dir).unwrap().backlinks(id).is_empty());
        assert_eq!(reused(), 1);
        let moved = dir.join("renamed.md");
        fs::rename(&target, &moved).unwrap();
        assert_eq!(Index::rebuild(&dir).unwrap().resolve(id).unwrap(), moved);
        assert_eq!(reused(), 1);
        fs::write(dir.join(".jwm-knowledge-index.json"), "broken").unwrap();
        Index::rebuild(&dir).unwrap();
        assert_eq!(reused(), 0);
        assert!(Index::refresh(&dir, || true).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn code_examples_do_not_create_document_ids_or_knowledge_links() {
        let id = "0123456789abcdef0123456789abcdef";
        let link = format!("[[id:{id}|Target]]");
        let text = format!(
            "```markdown\n{link}\n<!-- jwm-document-id: bad -->\n```\n`{link}` and ``code {link}``\n~~~\n{link}\n~~~\n{link}\n"
        );
        assert_eq!(links(&text).len(), 1);
        assert!(document_id(&text).unwrap().is_none());
        assert_eq!(links(&format!("unmatched ` text {link}")).len(), 1);
        assert_eq!(
            links(&format!("`multiline\n{link}\ncode`\n{link}")).len(),
            1
        );
    }

    #[test]
    fn portable_tags_filter_without_changing_literal_body_search() {
        let text = "Title\nNeedle with spaces\n<!-- jwm-tags: Work, 中文, work -->\n```markdown\n<!-- jwm-tags: hidden -->\n```\n";
        assert_eq!(tags(text).into_iter().collect::<Vec<_>>(), ["work", "中文"]);
        assert!(matches_query(text, "tag:work tag:中文 needle with spaces"));
        assert!(matches_query(text, "needle with spaces"));
        assert!(!matches_query(text, "tag:hidden"));
        assert!(!matches_query(text, "tag:unknown needle"));
        assert!(!matches_query(text, "tag:work missing"));
        assert!(!matches_query(text, "tag:"));
        assert!(tags("<!-- jwm-tags: malformed tag -->").is_empty());
        assert!(tags("`<!-- jwm-tags: inline -->`").is_empty());
        assert_eq!(crate::note_title("<!-- jwm-tags: work -->"), "未命名备忘录");
        assert!(matches_query("<!-- jwm-tags: İ -->", "tag:i\u{0307}"));
        let expanded = "İ".repeat(64);
        assert!(matches_query(
            &format!("<!-- jwm-tags: {expanded} -->"),
            &format!("tag:{}", expanded.to_lowercase())
        ));
    }

    #[test]
    fn identity_metadata_and_link_ranges_reject_ambiguous_or_malformed_ids() {
        let id = "0123456789abcdef0123456789abcdef";
        let text = with_identity("\u{feff}Original\r\n[[example]]", id);
        assert!(text.starts_with("\u{feff}Original\r\n[[example]]"));
        assert_eq!(document_id(&text).unwrap().as_deref(), Some(id));
        assert!(document_id(&with_identity(&text, id)).is_err());
        assert!(document_id("<!-- jwm-document-id: bad -->").is_err());
        let link = format!("中 [[id:{id}|文档]] 后");
        let parsed = links(&link);
        assert_eq!(parsed.len(), 1);
        assert_eq!(&link[parsed[0].0.clone()], format!("[[id:{id}|文档]]"));
        assert!(links("[[id:bad|invalid]]").is_empty());
        assert_eq!(crate::note_title(&with_identity("", id)), "未命名备忘录");
    }
}
