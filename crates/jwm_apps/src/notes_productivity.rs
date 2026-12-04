//! Atomic daily/draft publication and pinned, read-only template expansion.
use super::{
    MAX_TEXT_BYTES,
    storage::{anchored, rename},
};
use crate::notes_scope::NotebookScope;
use jwm_content_core::FileVersion;
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_TEMPLATE: u64 = 256 * 1024;
static NEXT: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum EvidenceTemplate {
    Research,
    Engineering,
}

impl EvidenceTemplate {
    pub(crate) const ALL: [Self; 2] = [Self::Research, Self::Engineering];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Research => "研究记录",
            Self::Engineering => "工程验证",
        }
    }

    pub(super) fn markdown(self) -> &'static str {
        match self {
            Self::Research => concat!(
                "# 研究记录\n\n",
                "## 研究问题\n\n{{cursor}}\n\n",
                "## 当前结论\n\n\n",
                "## 来源摘录\n\n\n",
                "## 对应论文、代码与实验视频\n\n",
                "### 论文\n\n\n",
                "### 代码\n\n\n",
                "### 实验视频\n\n\n",
                "## 尚未解决的问题\n\n\n",
                "## 下一步实验\n\n",
            ),
            Self::Engineering => concat!(
                "# 工程验证记录\n\n",
                "## 现象或主张\n\n{{cursor}}\n\n",
                "## 对应源码版本\n\n\n",
                "## 源码支持\n\n\n",
                "## 失败日志\n\n\n",
                "## 成功验证记录\n\n",
                "### 隔离 CI 验证\n\n\n",
                "### 真实桌面验证\n\n\n",
                "## 环境与验证范围\n\n\n",
                "## 待验证项\n\n\n",
                "## 后续动作\n\n",
            ),
        }
    }
}

pub(super) struct Notebook {
    pub root: PathBuf,
    pub identity: (u64, u64),
    directory: File,
    scope: Option<NotebookScope>,
}
pub(super) struct Created {
    pub path: PathBuf,
    pub file: File,
    pub version: FileVersion,
    pub created: bool,
    root: PathBuf,
    root_identity: (u64, u64),
    parent: PathBuf,
    parent_identity: (u64, u64),
    scope: Option<NotebookScope>,
}
impl Created {
    pub fn validate(&self) -> Result<(), String> {
        if FileVersion::from(&self.file.metadata().map_err(|e| e.to_string())?) != self.version {
            return Err("新笔记在载入期间已改变。".into());
        }
        let named = match &self.scope {
            Some(scope) => super::search::open_scoped_member(scope, &self.path),
            None => super::search::open_member(&self.root, self.root_identity, &self.path),
        }?;
        if FileVersion::from(&named.metadata().map_err(|e| e.to_string())?) != self.version {
            return Err("新笔记路径已被替换。".into());
        }
        let parent = if self.parent == self.root {
            fs::metadata(&self.parent)
        } else {
            fs::symlink_metadata(&self.parent)
        }
        .map_err(|e| e.to_string())?;
        if !parent.is_dir() || FileVersion::from(&parent).identity() != self.parent_identity {
            return Err("笔记父目录已被替换。".into());
        }
        Ok(())
    }
}
impl Notebook {
    pub fn open(root: &Path) -> Result<Self, String> {
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(root)
            .map_err(|e| e.to_string())?;
        let identity =
            FileVersion::from(&directory.metadata().map_err(|e| e.to_string())?).identity();
        Ok(Self {
            root: root.into(),
            identity,
            directory,
            scope: None,
        })
    }
    pub fn scoped(scope: NotebookScope) -> Result<Self, String> {
        Ok(Self {
            root: scope.root().to_path_buf(),
            identity: scope.identity(),
            directory: scope.directory()?,
            scope: Some(scope),
        })
    }
    fn folder(&self, name: Option<&str>, create: bool) -> Result<(File, PathBuf), String> {
        if let Some(scope) = &self.scope {
            scope.verify()?;
        }
        let named = fs::metadata(&self.root).map_err(|e| e.to_string())?;
        if !named.is_dir() || FileVersion::from(&named).identity() != self.identity {
            return Err("笔记本目录已被替换。".into());
        }
        if let Some(name) = name {
            if !matches!(name, "Daily" | "Captures") {
                return Err("无效的笔记目录。".into());
            }
            if create {
                let value = std::ffi::CString::new(name).expect("static folder");
                if unsafe { libc::mkdirat(self.directory.as_raw_fd(), value.as_ptr(), 0o700) } != 0
                {
                    let error = std::io::Error::last_os_error();
                    if error.kind() != std::io::ErrorKind::AlreadyExists {
                        return Err(error.to_string());
                    }
                }
                self.directory.sync_all().map_err(|e| e.to_string())?;
            }
            let folder = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(anchored(&self.directory, name))
                .map_err(|e| e.to_string())?;
            Ok((folder, self.root.join(name)))
        } else {
            Ok((
                self.directory.try_clone().map_err(|e| e.to_string())?,
                self.root.clone(),
            ))
        }
    }
    fn opened(
        &self,
        parent: &File,
        path: PathBuf,
        parent_path: PathBuf,
    ) -> Result<Created, String> {
        let name = path.file_name().ok_or("笔记文件名无效。")?;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(anchored(parent, &name.to_string_lossy()))
            .map_err(|e| e.to_string())?;
        let metadata = file.metadata().map_err(|e| e.to_string())?;
        if !metadata.is_file() || metadata.len() > MAX_TEXT_BYTES {
            return Err("今日日记不是可读取的普通文本文件。".into());
        }
        let entry = Created {
            version: FileVersion::from(&metadata),
            path,
            file,
            created: false,
            root: self.root.clone(),
            root_identity: self.identity,
            parent: parent_path,
            parent_identity: FileVersion::from(&parent.metadata().map_err(|e| e.to_string())?)
                .identity(),
            scope: self.scope.clone(),
        };
        entry.validate()?;
        Ok(entry)
    }
    pub fn existing_daily(&self, day: &str) -> Result<Option<Created>, String> {
        valid_day(day)?;
        let path = self.root.join("Daily").join(format!("{day}.md"));
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.to_string()),
            Ok(_) => {
                let (parent, parent_path) = self.folder(Some("Daily"), false)?;
                self.opened(&parent, path, parent_path).map(Some)
            }
        }
    }
    fn publish(
        &self,
        folder: Option<&str>,
        name: &str,
        bytes: &[u8],
        reuse: bool,
    ) -> Result<Created, String> {
        if bytes.len() as u64 > MAX_TEXT_BYTES {
            return Err("生成的笔记超过 8 MiB。".into());
        }
        let (parent, parent_path) = self.folder(folder, true)?;
        let pending = format!(
            ".jwm-new-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let pending_path = anchored(&parent, &pending);
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&pending_path)
            .map_err(|e| e.to_string())?;
        let identity = FileVersion::from(&output.metadata().map_err(|e| e.to_string())?).identity();
        let result = (|| {
            output
                .write_all(bytes)
                .and_then(|()| output.sync_all())
                .map_err(|e| e.to_string())?;
            let path = parent_path.join(name);
            let created = match rename(&parent, &pending, name) {
                Ok(()) => true,
                Err(error) if reuse && anchored(&parent, name).exists() => {
                    let _ = error;
                    false
                }
                Err(error) => return Err(error),
            };
            parent.sync_all().map_err(|e| e.to_string())?;
            let mut result = self.opened(&parent, path, parent_path)?;
            result.created = created;
            Ok(result)
        })();
        if fs::symlink_metadata(&pending_path)
            .ok()
            .is_some_and(|metadata| {
                metadata.is_file() && FileVersion::from(&metadata).identity() == identity
            })
        {
            let _ = fs::remove_file(pending_path);
        }
        result
    }
    pub fn daily(&self, day: &str, bytes: &[u8]) -> Result<Created, String> {
        valid_day(day)?;
        self.publish(Some("Daily"), &format!("{day}.md"), bytes, true)
    }
    pub fn draft(&self, capture: bool, bytes: &[u8]) -> Result<Created, String> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let name = format!(
            "{now}-{}-{}.md",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        self.publish(capture.then_some("Captures"), &name, bytes, false)
    }
}
fn valid_day(day: &str) -> Result<(), String> {
    if day.len() != 10
        || day.as_bytes()[4] != b'-'
        || day.as_bytes()[7] != b'-'
        || !day
            .bytes()
            .enumerate()
            .all(|(i, b)| matches!(i, 4 | 7) || b.is_ascii_digit())
    {
        return Err("本地日期格式无效。".into());
    }
    Ok(())
}
pub(super) fn template(root: &Path, path: &Path) -> Result<Vec<u8>, String> {
    let identity = FileVersion::from(&fs::metadata(root).map_err(|e| e.to_string())?).identity();
    let file = super::search::open_member(root, identity, path)?;
    let before = FileVersion::from(&file.metadata().map_err(|e| e.to_string())?);
    if before.byte_len() > MAX_TEMPLATE {
        return Err("模板超过 256 KiB。".into());
    }
    let mut bytes = Vec::new();
    (&file)
        .take(MAX_TEMPLATE + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_TEMPLATE
        || FileVersion::from(&file.metadata().map_err(|e| e.to_string())?) != before
    {
        return Err("模板在读取期间改变。".into());
    }
    let named = super::search::open_member(root, identity, path)?;
    if FileVersion::from(&named.metadata().map_err(|e| e.to_string())?) != before {
        return Err("模板已被替换。".into());
    }
    std::str::from_utf8(&bytes).map_err(|_| "模板不是 UTF-8 文本。")?;
    Ok(bytes)
}
pub(super) struct Expanded {
    pub bytes: String,
    pub cursor: usize,
}
pub(super) fn expand(bytes: &[u8], day: &str, time: &str) -> Result<Expanded, String> {
    let (text, bom, crlf) = super::decode_note_bytes(bytes)?;
    let mut text = text.replace("{{date}}", day).replace("{{time}}", time);
    if super::knowledge::document_id(&text)
        .ok()
        .flatten()
        .is_some()
    {
        text = super::knowledge::restore_identity(&text, &super::knowledge::new_id()?)?;
    }
    let mut markers = text.match_indices("{{cursor}}");
    let cursor = markers.next().map(|(index, _)| index).unwrap_or(text.len());
    if markers.next().is_some() {
        return Err("模板只能包含一个 {{cursor}} 标记。".into());
    }
    if cursor < text.len() {
        text.replace_range(cursor..cursor + "{{cursor}}".len(), "");
    }
    let bytes = super::encode_text(&text, bom, crlf)?;
    let raw = bytes.strip_prefix('\u{feff}').unwrap_or(&bytes);
    let raw_cursor = if crlf {
        text[..cursor].replace('\n', "\r\n").len()
    } else {
        cursor
    };
    let cursor = if super::uses_only_crlf(raw) {
        raw[..raw_cursor].replace("\r\n", "\n").len()
    } else {
        raw_cursor
    };
    Ok(Expanded { bytes, cursor })
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "jwm-notes-productivity-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn concurrent_daily_publication_is_complete_idempotent_and_never_overwrites() {
        let fixture = Fixture::new();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let mut workers = Vec::new();
        for text in ["Writer one", "Writer two"] {
            let root = fixture.0.clone();
            let barrier = barrier.clone();
            workers.push(std::thread::spawn(move || {
                let notebook = Notebook::open(&root).unwrap();
                barrier.wait();
                let value = notebook.daily("2026-12-02", text.as_bytes()).unwrap();
                (value.created, value.path)
            }));
        }
        let values: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect();
        assert_eq!(values.iter().filter(|value| value.0).count(), 1);
        assert_eq!(values[0].1, values[1].1);
        let bytes = fs::read(&values[0].1).unwrap();
        assert!(bytes == b"Writer one" || bytes == b"Writer two");
        let notebook = Notebook::open(&fixture.0).unwrap();
        let existing = notebook.daily("2026-12-02", b"must not replace").unwrap();
        assert!(!existing.created);
        assert_eq!(fs::read(existing.path).unwrap(), bytes);
        let outside = fixture.0.join("outside");
        fs::write(&outside, "outside").unwrap();
        fs::remove_file(&values[0].1).unwrap();
        std::os::unix::fs::symlink(&outside, &values[0].1).unwrap();
        assert!(notebook.existing_daily("2026-12-02").is_err());
        assert_eq!(fs::read_to_string(outside).unwrap(), "outside");
    }
    #[test]
    fn template_is_read_only_bounded_and_cursor_expansion_regenerates_document_id() {
        let fixture = Fixture::new();
        let file = fixture.0.join("meeting.md");
        let original = "\u{feff}# {{date}}\r\n{{cursor}}At {{time}}\r\n<!-- jwm-document-id: 0123456789abcdef0123456789abcdef -->\r\n";
        fs::write(&file, original).unwrap();
        let bytes = template(&fixture.0, &file).unwrap();
        let first = expand(&bytes, "2026-12-02", "09:14").unwrap();
        let second = expand(&bytes, "2026-12-02", "09:14").unwrap();
        assert!(first.bytes.starts_with("\u{feff}# 2026-12-02\r\nAt 09:14"));
        assert_eq!(first.cursor, "# 2026-12-02\n".len());
        assert_ne!(
            super::super::knowledge::document_id(&first.bytes).unwrap(),
            super::super::knowledge::document_id(&second.bytes).unwrap()
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), original);
        assert!(expand(b"{{cursor}}{{cursor}}", "2026-12-02", "09:14").is_err());
        let alias = fixture.0.join("alias.md");
        std::os::unix::fs::symlink(&file, &alias).unwrap();
        assert!(template(&fixture.0, &alias).is_err());
        let oversized = fixture.0.join("large.md");
        File::create(&oversized)
            .unwrap()
            .set_len(MAX_TEMPLATE + 1)
            .unwrap();
        assert!(template(&fixture.0, &oversized).is_err());
    }
}
