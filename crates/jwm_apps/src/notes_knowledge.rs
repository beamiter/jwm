//! The bounded, derived knowledge index for a managed Notes notebook.
use super::{MAX_TEXT_BYTES, read_limited};
use crate::notes_scope::NotebookScope;
use jwm_content_core::FileVersion;
use jwm_knowledge::markdown::{document_id, links, new_id, valid_id};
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

const MAX_FILES: usize = 2048;
const MAX_BYTES: usize = 32 * 1024 * 1024;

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
        Self::refresh_in(root, None, cancelled)
    }

    pub fn refresh_in(
        root: &Path,
        scope: Option<&NotebookScope>,
        cancelled: impl Fn() -> bool,
    ) -> Result<Self, String> {
        let root_file = if let Some(scope) = scope {
            scope.directory()?
        } else {
            fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(root)
                .map_err(|e| e.to_string())?
        };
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
        if let Some(scope) = scope {
            scope.verify()?;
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

    pub fn open(
        &self,
        id: &str,
        scope: Option<&NotebookScope>,
    ) -> Result<(super::TextFile, String), String> {
        let path = self.resolve(id)?;
        let (document, text) = match scope {
            Some(scope) => super::Notes::load_scoped_member(scope, &path, None)?,
            None => super::TextFile::load(gio::File::for_path(path))?,
        };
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
    use jwm_knowledge::markdown::with_identity;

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
}
