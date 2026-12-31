pub use jwm_content_mermaid::worker_entry as mermaid_worker_entry;
#[path = "notes_attachments.rs"]
pub(crate) mod attachments;
#[path = "notes_history.rs"]
mod history;
#[path = "notes_knowledge.rs"]
mod knowledge_index;
#[path = "notes_productivity.rs"]
mod productivity;
pub(crate) use productivity::EvidenceTemplate;
#[path = "notes_picture.rs"]
mod picture;
#[path = "notes_search.rs"]
mod search;
#[path = "notes_storage.rs"]
mod storage;
#[path = "notes_video.rs"]
mod video;
use crate::{
    editor::Editor,
    note_title,
    notes_scope::{NotebookScope, descriptor_path},
    preview::{Format, Preview},
};
use gio::{self, glib, prelude::*};
use jwm_content_core::FileVersion;
use jwm_knowledge::{
    blocks, markdown as knowledge, notes_member::RegisteredNotesRoute, store::Store, text_workspace,
};
use std::collections::HashMap;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, TryRecvError},
};
use std::time::Instant;

const MAX_TEXT_BYTES: u64 = 8 * 1024 * 1024;
const SIZE_ERROR: &str =
    "编码后的文件超过 8 MiB（含 BOM 和换行）。未写入文件，编辑内容仍保留，请缩短内容后重试。";

fn read_limited(reader: impl Read) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_TEXT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_TEXT_BYTES {
        return Err("文件实际内容超过 8 MiB，未打开或修改原文件。".into());
    }
    Ok(bytes)
}

// GIO's local etag can collide when two files have the same timestamp.
// Keep the descriptor version fields as an independent replacement check.
fn local_file_version(file: &gio::File) -> Result<FileVersion, String> {
    file.path()
        .ok_or("请选择本地文件。")?
        .metadata()
        .map(|metadata| FileVersion::from(&metadata))
        .map_err(|error| error.to_string())
}
#[derive(Debug)]
pub(crate) enum SaveError {
    Conflict,
    Other(String),
}

impl SaveError {
    pub(crate) fn message(self) -> String {
        match self {
            Self::Conflict => "文件已被其他程序修改，请另存为以保留当前内容。".into(),
            Self::Other(message) => message,
        }
    }
}

/// Identity of the dirty buffer shown in a conflict prompt. Use the loaded
/// stamp, not the changed on-disk stamp: recovery must still work after a
/// second external edit without overwriting either version.
pub(crate) struct ConflictTarget {
    file: gio::File,
    stamp: FileVersion,
    revision: u64,
}

impl ConflictTarget {
    pub(crate) fn matches(&self, notes: &Notes) -> bool {
        notes.dirty
            && notes.editor.revision == self.revision
            && notes
                .document
                .as_ref()
                .is_some_and(|document| document.file == self.file && document.stamp == self.stamp)
    }
}

/// Etags and local file identity protect against conflicting external edits.
pub struct TextFile {
    pub file: gio::File,
    etag: Option<glib::GString>,
    bom: bool,
    crlf: bool,
    stamp: FileVersion,
}

impl TextFile {
    pub fn load(file: gio::File) -> Result<(Self, String), String> {
        Self::load_with_reader(file, |stream| read_limited(stream.into_read()))
    }

    fn load_with_reader(
        file: gio::File,
        read: impl FnOnce(gio::FileInputStream) -> Result<Vec<u8>, String>,
    ) -> Result<(Self, String), String> {
        let path = file.path().ok_or("请选择本地文件。")?;
        let metadata = path.metadata().map_err(|error| error.to_string())?;
        if !metadata.is_file() || metadata.len() > MAX_TEXT_BYTES {
            return Err("请选择不超过 8 MiB 的 UTF-8 文本文件。".into());
        }
        let stamp = FileVersion::from(&metadata);
        let stream = file
            .read(gio::Cancellable::NONE)
            .map_err(|error| error.to_string())?;
        let etag = stream
            .query_info("etag::value", gio::Cancellable::NONE)
            .map_err(|error| error.to_string())?
            .etag();
        // A stale metadata size must never permit an unbounded allocation.
        let bytes = read(stream)?;
        if local_file_version(&file)? != stamp {
            return Err("读取期间文件已被其他程序修改，请重新打开。".into());
        }
        let (text, bom, crlf) = decode_note_bytes(&bytes)?;
        Ok((
            Self {
                file,
                etag,
                bom,
                crlf,
                stamp,
            },
            text,
        ))
    }

    fn save(&mut self, text: &str) -> Result<(), SaveError> {
        self.save_with_sync(text, sync_saved_note)
    }

    fn save_with_sync(
        &mut self,
        text: &str,
        sync: impl FnOnce(&Path, FileVersion, &[u8]) -> Result<(), SaveError>,
    ) -> Result<(), SaveError> {
        if local_file_version(&self.file).map_err(SaveError::Other)? != self.stamp {
            return Err(SaveError::Conflict);
        }
        let text = encode_text(text, self.bom, self.crlf).map_err(SaveError::Other)?;
        self.save_encoded(&text, sync)
    }

    fn save_encoded(
        &mut self,
        text: &str,
        sync: impl FnOnce(&Path, FileVersion, &[u8]) -> Result<(), SaveError>,
    ) -> Result<(), SaveError> {
        if local_file_version(&self.file).map_err(SaveError::Other)? != self.stamp {
            return Err(SaveError::Conflict);
        }
        let etag = self
            .file
            .replace_contents(
                text.as_bytes(),
                self.etag.as_deref(),
                true,
                gio::FileCreateFlags::PRIVATE,
                gio::Cancellable::NONE,
            )
            .map_err(|error| {
                if error.matches(gio::IOErrorEnum::WrongEtag) {
                    SaveError::Conflict
                } else {
                    SaveError::Other(format!("保存失败：{error}"))
                }
            })?;
        let version = local_file_version(&self.file).map_err(SaveError::Other)?;
        let path = self
            .file
            .path()
            .ok_or_else(|| SaveError::Other("请选择本地文件。".into()))?;
        let result = sync(&path, version, text.as_bytes());
        if !matches!(result, Err(SaveError::Conflict)) {
            // A sync error after publication keeps the edited buffer dirty
            // and can retry with the published version. A conflict does not
            // adopt a replacement's version.
            self.etag = etag;
            self.stamp = version;
        }
        result
    }
}

fn sync_saved_note(path: &Path, version: FileVersion, encoded: &[u8]) -> Result<(), SaveError> {
    use std::{fs::OpenOptions, os::unix::fs::OpenOptionsExt};
    let confirm_error = |error: std::io::Error| {
        SaveError::Other(format!(
            "文件已写入，但持久化确认失败，编辑内容仍保留：{error}"
        ))
    };
    let parent_path = path
        .parent()
        .ok_or_else(|| SaveError::Other("无法找到文件目录。".into()))?;
    let parent = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(parent_path)
        .map_err(confirm_error)?;
    let parent_version = FileVersion::from(&parent.metadata().map_err(confirm_error)?);
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(confirm_error)?;
    let metadata = file.metadata().map_err(confirm_error)?;
    if !metadata.is_file()
        || FileVersion::from(&metadata) != version
        || version.byte_len() != encoded.len() as u64
    {
        return Err(SaveError::Conflict);
    }
    let mut reader = &file;
    let mut buffer = [0; 8192];
    for expected in encoded.chunks(buffer.len()) {
        let actual = &mut buffer[..expected.len()];
        if let Err(error) = reader.read_exact(actual) {
            return if error.kind() == std::io::ErrorKind::UnexpectedEof {
                Err(SaveError::Conflict)
            } else {
                Err(confirm_error(error))
            };
        }
        if actual != expected {
            return Err(SaveError::Conflict);
        }
    }
    file.sync_all().map_err(confirm_error)?;
    parent.sync_all().map_err(confirm_error)?;
    let opened = FileVersion::from(&file.metadata().map_err(confirm_error)?);
    let named = std::fs::symlink_metadata(path).ok();
    let named_parent = std::fs::metadata(parent_path).ok();
    if opened != version
        || named.as_ref().map(FileVersion::from) != Some(version)
        || named_parent
            .as_ref()
            .map(FileVersion::from)
            .map(FileVersion::identity)
            != Some(parent_version.identity())
    {
        return Err(SaveError::Conflict);
    }
    Ok(())
}

fn decode_note_bytes(bytes: &[u8]) -> Result<(String, bool, bool), String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "文件不是 UTF-8 文本，未修改原文件。")?;
    if text.contains('\0') {
        return Err("文件含有空字节，无法作为文本编辑。".into());
    }
    let bom = text.starts_with('\u{feff}');
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let crlf = uses_only_crlf(text);
    Ok((
        if crlf {
            text.replace("\r\n", "\n")
        } else {
            text.to_owned()
        },
        bom,
        crlf,
    ))
}

fn uses_only_crlf(mut text: &str) -> bool {
    let mut seen = false;
    while let Some(index) = text.find(['\r', '\n']) {
        let Some(rest) = text[index..].strip_prefix("\r\n") else {
            return false;
        };
        seen = true;
        text = rest;
    }
    seen
}

fn encoding_overhead(text: &str, bom: bool, crlf: bool) -> usize {
    let extra_newlines = if crlf {
        text.bytes().filter(|byte| *byte == b'\n').count()
    } else {
        0
    };
    extra_newlines + if bom { 3 } else { 0 }
}

fn encode_text(text: &str, bom: bool, crlf: bool) -> Result<String, String> {
    // Check final bytes before allocating another copy or touching the target.
    let size = text.len().checked_add(encoding_overhead(text, bom, crlf));
    if size.is_none_or(|size| size as u64 > MAX_TEXT_BYTES) {
        return Err(SIZE_ERROR.into());
    }
    let text = if crlf {
        text.replace('\n', "\r\n")
    } else {
        text.to_owned()
    };
    Ok(if bom { format!("\u{feff}{text}") } else { text })
}

fn recovery_name(path: &Path, index: usize) -> Result<std::ffi::OsString, String> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let suffix = if index == 1 {
        " (恢复副本)".into()
    } else {
        format!(" (恢复副本 {index})")
    };
    let extension = path.extension().map(OsStrExt::as_bytes);
    let extra = extension.map_or(0, |ext| 1 + ext.len());
    let limit = 255usize
        .checked_sub(suffix.len() + extra)
        .filter(|limit| *limit >= 4)
        .ok_or("原文件扩展名过长，请改用另存为。")?;
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("Notes");
    let mut end = stem.len().min(limit);
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    let mut name = stem.as_bytes()[..end].to_vec();
    name.extend_from_slice(suffix.as_bytes());
    if let Some(extension) = extension {
        name.push(b'.');
        name.extend_from_slice(extension);
    }
    Ok(std::ffi::OsString::from_vec(name))
}

fn publish_recovery(
    source: &Path,
    encoded: &[u8],
    pinned_parent: Option<&std::fs::File>,
    reserved: impl Fn(&Path) -> bool,
) -> Result<PathBuf, String> {
    use std::{
        fs::{self, DirBuilder, OpenOptions},
        io::{ErrorKind, Write},
        os::unix::fs::{DirBuilderExt, OpenOptionsExt},
        time::{SystemTime, UNIX_EPOCH},
    };

    let parent = source.parent().ok_or("无法找到原文件的目录。")?;
    let destination = pinned_parent.map_or_else(|| parent.to_path_buf(), descriptor_path);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| error.to_string())?
        .as_nanos();
    struct Staging(PathBuf);
    impl Drop for Staging {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0.join("draft"));
            let _ = std::fs::remove_dir(&self.0);
        }
    }
    let mut staging = None;
    for i in 0..16 {
        let path = destination.join(format!(".jwm-notes-{}-{stamp}-{i}", std::process::id()));
        match DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => {
                staging = Some(Staging(path));
                break;
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
    let staging = staging.ok_or("无法创建临时恢复文件，请改用另存为。")?;
    let draft = staging.0.join("draft");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&draft)
        .map_err(|error| error.to_string())?;
    file.write_all(encoded)
        .and_then(|()| file.sync_all())
        .map_err(|error| error.to_string())?;
    drop(file);

    for index in 1..=64 {
        let name = recovery_name(source, index)?;
        let path = parent.join(&name);
        if reserved(&path) {
            continue;
        }
        // Publish only complete bytes. Never replace a file or follow a
        // symlink occupying a candidate name, even if it appeared mid-save.
        match fs::hard_link(&draft, destination.join(name)) {
            Ok(()) => {
                // Remove the staging name before the caller records ctime.
                drop(staging);
                return Ok(path);
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
    Err("恢复副本名称已用完，请改用另存为。".into())
}

pub fn create_note(directory: &Path) -> Result<PathBuf, String> {
    use std::{
        fs::{DirBuilder, OpenOptions},
        os::unix::fs::{DirBuilderExt, OpenOptionsExt},
        time::{SystemTime, UNIX_EPOCH},
    };
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)
        .map_err(|error| error.to_string())?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| error.to_string())?
        .as_nanos();
    for sequence in 0..100 {
        let path = directory.join(format!("{stamp}-{}-{sequence}.md", std::process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => {
                let version = FileVersion::from(&file.metadata().map_err(|e| e.to_string())?);
                sync_saved_note(&path, version, b"").map_err(SaveError::message)?;
                return Ok(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
    Err("无法创建新备忘录。".into())
}

type NotesRows = Vec<(PathBuf, String)>;
pub(crate) type SearchWake = Arc<dyn Fn() + Send + Sync>;

fn trace_provisional_search(generation: u64, phase: &str) {
    if std::env::var_os("JWM_NOTES_PREVIEW_TRACE").is_some() {
        eprintln!("JWM_NOTES_PREVIEW generation={generation} phase={phase}");
    }
}

enum SearchUpdate {
    Preview(search::ProvisionalRows),
    Final(Result<search::Snapshot, String>),
}

struct ActiveSearch {
    result: Receiver<SearchUpdate>,
    cancelled: Arc<AtomicBool>,
}

#[cfg(test)]
fn scan_rows(directory: &Path, query: &str, cancelled: impl Fn() -> bool) -> NotesRows {
    let flag = AtomicBool::new(cancelled());
    search::direct(directory, query, &flag)
        .map(|snapshot| snapshot.rows)
        .unwrap_or_default()
}

struct AttachmentTarget {
    root: PathBuf,
    path: PathBuf,
    identity: (u64, u64),
    stamp: FileVersion,
    revision: u64,
    cursor: usize,
    anchor: usize,
    _source: std::fs::File,
}
enum AttachmentResult {
    Imported(String, String),
    Opened(AttachmentPreview),
    VideoCitation(String),
    PictureCitation(String),
}
struct AttachmentWorker {
    target: AttachmentTarget,
    citation_capture: bool,
    result: Receiver<Result<AttachmentResult, String>>,
    cancelled: Arc<AtomicBool>,
}

enum KnowledgeAction {
    Copy { id: String, link: String },
    Follow { id: String, block: Option<String> },
    Backlinks(String),
}
impl KnowledgeAction {
    fn lookup(&self) -> (&str, bool) {
        match self {
            Self::Copy { id, .. } | Self::Follow { id, .. } => (id, false),
            Self::Backlinks(id) => (id, true),
        }
    }
}
struct KnowledgeRequest {
    action: KnowledgeAction,
    source: PathBuf,
    stamp: FileVersion,
    revision: u64,
    query: String,
}
struct KnowledgeWorker {
    request: KnowledgeRequest,
    result: Receiver<Result<knowledge_index::Index, String>>,
    cancelled: Arc<AtomicBool>,
}

#[cfg(test)]
struct SearchTestCache(PathBuf);
#[cfg(test)]
impl SearchTestCache {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Self(std::env::temp_dir().join(format!(
            "jwm-notes-test-cache-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )))
    }
}
#[cfg(test)]
impl Drop for SearchTestCache {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct HistorySource {
    root: PathBuf,
    path: PathBuf,
    identity: (u64, u64),
    file: std::fs::File,
    bytes: Vec<u8>,
}

pub(crate) use attachments::Preview as AttachmentPreview;

pub(crate) struct CaptureView {
    pub editor: Editor,
    pub error: Option<String>,
    notebook: productivity::Notebook,
}

pub(crate) struct HistoryView {
    pub versions: Vec<history::Version>,
    pub selected: usize,
    pub preview: String,
    pub offset: usize,
    root: PathBuf,
    root_identity: (u64, u64),
    path: PathBuf,
    stamp: FileVersion,
    revision: u64,
    _source: std::fs::File,
    payload: Option<Vec<u8>>,
}

impl HistoryView {
    pub fn select(&mut self, selected: usize) -> Result<(), String> {
        let Some(version) = self.versions.get(selected) else {
            return Ok(());
        };
        let store = history::Store::open(&self.root, self.root_identity)?;
        let bytes = store.read(version)?;
        let (text, _, _) = decode_note_bytes(&bytes)?;
        self.preview = text.chars().take(480).collect();
        self.payload = Some(bytes);
        self.selected = selected;
        if selected < self.offset {
            self.offset = selected;
        }
        if selected >= self.offset + 4 {
            self.offset = selected - 3;
        }
        Ok(())
    }
    pub fn label(&self, index: usize) -> String {
        let version = &self.versions[index];
        let date = glib::DateTime::from_unix_local((version.timestamp / 1_000_000_000) as i64)
            .and_then(|date| date.format("%m-%d %H:%M:%S"))
            .map(|date| date.to_string())
            .unwrap_or_default();
        format!(
            "{date}.{:03} · {} · {} B",
            version.timestamp % 1_000_000_000 / 1_000_000,
            version.reason.label(),
            version.bytes
        )
    }
}

pub(crate) struct Notes {
    notebook: Option<NotebookScope>,
    registered_routes: HashMap<PathBuf, RegisteredNotesRoute>,
    pub document: Option<TextFile>,
    history_scope: Option<(PathBuf, (u64, u64))>,
    pub editor: Editor,
    pub preview: crate::preview::Preview,
    pub search: Editor,
    pub find: crate::find::Find,
    pub directory: PathBuf,
    pub rows: NotesRows,
    row_versions: HashMap<PathBuf, FileVersion>,
    row_scope: Option<(u64, u64)>,
    query_text: String,
    query_generation: u64,
    // A list refresh can preserve a settled filter without blanking its visible list.
    painted_refresh: bool,
    provisional_titles: Vec<String>,
    search_wake: Option<SearchWake>,
    search_active: Option<ActiveSearch>,
    search_maintenance: Option<Arc<AtomicBool>>,
    #[cfg(test)]
    search_test_cache: Arc<SearchTestCache>,
    pending_search: Option<(String, bool)>,
    knowledge_active: Option<KnowledgeWorker>,
    attachment_active: Option<AttachmentWorker>,
    pub(crate) attachment_ready: Option<AttachmentPreview>,
    pub(crate) attachment_error: Option<SaveError>,
    knowledge_pending: Option<KnowledgeRequest>,
    pub(crate) knowledge_clipboard: Option<String>,
    pub(crate) knowledge_focus: Option<bool>,
    backlinks_target: Option<String>,
    pub managed: bool,
    pub dirty: bool,
    pub due: Option<Instant>,
    pub status: String,
    pub list_scroll: f64,
    #[cfg(test)]
    refreshes: usize,
}

impl Notes {
    pub fn new(path: Option<PathBuf>) -> Result<Self, String> {
        Self::new_in(path, None, None)
    }

    pub(crate) fn new_scoped(
        scope: NotebookScope,
        path: Option<PathBuf>,
        expected: Option<[u8; 56]>,
    ) -> Result<Self, String> {
        scope.verify()?;
        Self::new_in(path, Some(scope), expected)
    }

    fn new_in(
        path: Option<PathBuf>,
        notebook: Option<NotebookScope>,
        expected: Option<[u8; 56]>,
    ) -> Result<Self, String> {
        let directory = notebook.as_ref().map_or_else(
            || glib::user_data_dir().join("jwm/notes"),
            |scope| scope.root().to_path_buf(),
        );
        let mut this = Self {
            document: None,
            registered_routes: HashMap::new(),
            history_scope: None,
            editor: Editor::default(),
            preview: crate::preview::Preview::default(),
            search: Editor::default(),
            find: crate::find::Find::default(),
            directory,
            rows: vec![],
            row_versions: HashMap::new(),
            row_scope: None,
            query_text: String::new(),
            query_generation: 0,
            painted_refresh: false,
            provisional_titles: Vec::new(),
            search_wake: None,
            search_active: None,
            search_maintenance: None,
            #[cfg(test)]
            search_test_cache: Arc::new(SearchTestCache::new()),
            pending_search: None,
            knowledge_active: None,
            attachment_active: None,
            attachment_ready: None,
            attachment_error: None,
            knowledge_pending: None,
            knowledge_clipboard: None,
            knowledge_focus: None,
            backlinks_target: None,
            managed: notebook.is_some() || path.is_none(),
            notebook,
            dirty: false,
            due: None,
            status: "自动保存已开启 · Ctrl+N 新建 · Ctrl+F 搜索".into(),
            list_scroll: 0.,
            #[cfg(test)]
            refreshes: 0,
        };
        if let Some(path) = path {
            if let Some(scope) = &this.notebook {
                let (document, text) = Self::load_scoped_member(scope, &path, expected)?;
                this.adopt_document(document, text);
                this.refresh();
            } else {
                this.load(path)?;
            }
        } else {
            this.refresh();
            if let Some((path, _)) = this.rows.first() {
                this.load(path.clone())?;
            } else {
                this.create_blank()?;
            }
        }
        Ok(this)
    }
    pub fn load(&mut self, path: PathBuf) -> Result<(), String> {
        let (document, text) = match &self.notebook {
            Some(scope) => Self::load_scoped_member(scope, &path, None)?,
            None => TextFile::load(gio::File::for_path(path))?,
        };
        self.adopt_document(document, text);
        Ok(())
    }

    pub(crate) fn sync_scope(&self) -> Option<&NotebookScope> {
        if self.managed {
            self.notebook.as_ref()
        } else {
            None
        }
    }

    pub(crate) fn scoped_member_version(
        scope: &NotebookScope,
        path: &Path,
    ) -> Result<FileVersion, String> {
        let path = scope.member_path(path)?;
        let file = search::open_scoped_member(scope, &path)?;
        let metadata = file.metadata().map_err(|error| error.to_string())?;
        if metadata.len() > MAX_TEXT_BYTES {
            return Err("请选择不超过 8 MiB 的 UTF-8 文本文件。".into());
        }
        Ok(FileVersion::from(&metadata))
    }

    /// An import cannot share the draft with another asynchronous editor
    /// operation. Require a settled, saved draft; never save it on behalf of
    /// the confirmation action.
    pub(crate) fn sync_import_ready(&self) -> bool {
        self.sync_scope().is_some()
            && !self.dirty
            && self.due.is_none()
            && self.editor.preedit.is_empty()
            && self.attachment_active.is_none()
            && self.attachment_ready.is_none()
            && self.attachment_error.is_none()
            && self.knowledge_active.is_none()
            && self.knowledge_pending.is_none()
            && self.knowledge_clipboard.is_none()
            && self.knowledge_focus.is_none()
    }

    pub(crate) fn open_version(&self) -> Option<FileVersion> {
        self.document.as_ref().map(|document| document.stamp)
    }

    fn document_version(&self, document: &TextFile) -> Result<FileVersion, String> {
        match &self.notebook {
            Some(scope) => {
                let path = document.file.path().ok_or("没有打开的笔记。")?;
                Self::scoped_member_version(scope, &path)
            }
            None => local_file_version(&document.file),
        }
    }

    fn load_scoped_member(
        scope: &NotebookScope,
        path: &Path,
        expected: Option<[u8; 56]>,
    ) -> Result<(TextFile, String), String> {
        let path = scope.member_path(path)?;
        let file = search::open_scoped_member(scope, &path)?;
        let version = FileVersion::from(&file.metadata().map_err(|error| error.to_string())?);
        if expected.is_some_and(|expected| version.cache_key_bytes() != expected) {
            return Err("笔记在启动期间已更改，请重新打开。".into());
        }
        let pinned = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
        let (mut document, text) = TextFile::load(gio::File::for_path(pinned))?;
        if document.stamp != version || Self::scoped_member_version(scope, &path)? != version {
            return Err("笔记在读取期间已被更改或替换。".into());
        }
        document.file = gio::File::for_path(&path);
        Ok((document, text))
    }

    fn adopt_document(&mut self, document: TextFile, text: String) {
        if let Some(path) = document.file.path() {
            jwm_content_recent::publish(path, jwm_content_recent::Kind::Note, document.stamp);
        }
        self.cancel_knowledge();
        self.cancel_attachment();
        self.backlinks_target = None;
        if !self.managed {
            self.history_scope = None;
        } else if let Some(scope) = &self.notebook {
            self.history_scope = Some((scope.root().to_path_buf(), scope.identity()));
        } else if let Some(path) = document.file.path() {
            let retained = self.history_scope.as_ref().is_some_and(|(root, identity)| {
                path.starts_with(root)
                    && std::fs::metadata(root).ok().is_some_and(|metadata| {
                        FileVersion::from(&metadata).identity() == *identity
                    })
            });
            if !retained {
                self.history_scope = std::fs::metadata(&self.directory)
                    .ok()
                    .filter(|metadata| metadata.is_dir() && path.starts_with(&self.directory))
                    .map(|metadata| {
                        (
                            self.directory.clone(),
                            FileVersion::from(&metadata).identity(),
                        )
                    });
            }
        }
        let format = document
            .file
            .path()
            .as_deref()
            .map(Format::detect)
            .unwrap_or_default();
        self.document = Some(document);
        self.editor = Editor::new(text);
        self.editor.set_language(format.language());
        self.editor.monospace = format.language().is_some();
        let split = matches!(
            format,
            Format::Html | Format::Jsx(_) | Format::Checksums(..)
        );
        self.preview = Preview::new(format, split);
        self.bind_preview_media();
        self.preview.reveal_media_on_open(&self.editor.text);
        self.find = crate::find::Find::default();
        self.dirty = false;
        self.due = None;
        self.status = if self.managed {
            "自动保存已开启 · Ctrl+N 新建"
        } else {
            "Ctrl+S 保存 · Ctrl+Shift+S 另存为"
        }
        .into();
    }
    /// Explicitly re-read a clean external document. Do not change any
    /// document state until the bounded, consistent read succeeds.
    pub fn reload_external(&mut self) -> Result<bool, String> {
        if self.managed {
            return Ok(false);
        }
        if self.dirty {
            return Err(
                "当前有未保存的修改，未重新载入。请先保存，或另存副本后重新打开原文件。".into(),
            );
        }
        if !self.editor.preedit.is_empty()
            || !self.find.query.preedit.is_empty()
            || !self.find.replacement.preedit.is_empty()
        {
            return Ok(false);
        }
        let file = self
            .document
            .as_ref()
            .ok_or("没有可重新载入的文件。")?
            .file
            .clone();
        let (document, text) = TextFile::load(file)?;
        let changed = self.editor.text != text;
        if changed {
            let (line, column) = self.editor.position();
            let monospace = self.editor.monospace;
            self.editor = Editor::new(text);
            self.editor.monospace = monospace;
            self.editor.move_to_position(line, column);
            self.editor.set_language(self.preview.format.language());
            self.preview = Preview::new(self.preview.format, self.preview.enabled);
            self.find = crate::find::Find::default();
        }
        // Even a byte-for-byte replacement may have a new inode/etag.
        // Also adopt any new BOM/newline format when decoded text matches.
        self.document = Some(document);
        self.bind_preview_media();
        self.status = "已从磁盘重新载入".into();
        Ok(changed)
    }
    pub fn title(&self) -> String {
        let title = if self.managed {
            note_title(&self.editor.text)
        } else {
            self.document
                .as_ref()
                .and_then(|d| d.file.basename())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "文本文件".into())
        };
        format!("{}{title}", if self.dirty { "• " } else { "" })
    }
    pub fn editor_status(&mut self) -> String {
        if self.managed {
            return self.status.clone();
        }
        let (line, column) = self.editor.position();
        let raw_endings = self.editor.line_endings();
        let (bom, crlf) = self
            .document
            .as_ref()
            .map(|d| (d.bom, d.crlf))
            .unwrap_or_default();
        let endings = match (crlf, raw_endings) {
            (true, "LF") => "CRLF",
            // The existing CRLF save mode prefixes every LF with CR.
            (true, "CRLF") => "混合换行",
            _ => raw_endings,
        };
        format!(
            "行 {line} · 字素列 {column} · UTF-8{} · {endings} · {} · {}",
            if bom { " BOM" } else { "" },
            self.preview.format.title(),
            self.status
        )
    }
    // A single-line replacement cannot change the number of encoded line endings.
    pub(crate) fn replacement_limit(&self) -> usize {
        let extra = self.document.as_ref().map_or(0, |file| {
            encoding_overhead(&self.editor.text, file.bom, file.crlf)
        });
        (MAX_TEXT_BYTES as usize).saturating_sub(extra)
    }

    pub fn edited(&mut self) {
        self.cancel_knowledge();
        self.cancel_attachment();
        if self.find.enabled {
            self.find.document_edited(&mut self.editor);
        }
        self.dirty = true;
        self.status = if self.managed {
            "等待自动保存…"
        } else {
            "有未保存的修改 · Ctrl+S 保存"
        }
        .into();
        self.due = self
            .managed
            .then(|| Instant::now() + std::time::Duration::from_millis(700));
    }
    fn persist(&mut self) -> Result<bool, SaveError> {
        self.persist_reason(history::Reason::Save)
    }

    fn persist_reason(&mut self, reason: history::Reason) -> Result<bool, SaveError> {
        self.due = None;
        if !self.dirty {
            return Ok(false);
        }
        let document = self
            .document
            .as_ref()
            .ok_or_else(|| SaveError::Other("没有可保存的文件。".into()))?;
        let version = self.document_version(document).map_err(|error| {
            if self.notebook.is_some() {
                SaveError::Conflict
            } else {
                SaveError::Other(error)
            }
        })?;
        if version != document.stamp {
            return Err(SaveError::Conflict);
        }
        // A normal save of this exact immutable draft is not a draft switch.
        // Advance only our own capture's stamp, never one supplied externally.
        let advance_citation_stamp = self.attachment_active.as_ref().is_some_and(|active| {
            active.citation_capture
                && !active.cancelled.load(Ordering::Relaxed)
                && active.target.stamp == version
                && active.target.revision == self.editor.revision
                && active.target.cursor == self.editor.cursor
                && active.target.anchor == self.editor.anchor
                && document.file.path().as_ref() == Some(&active.target.path)
        });
        if self.managed {
            let encoded = encode_text(&self.editor.text, document.bom, document.crlf)
                .map_err(SaveError::Other)?;
            let source = self.history_source()?;
            let id = knowledge::document_id(&self.editor.text).ok().flatten();
            let (primary, legacy) = history::keys(&source.root, &source.path, id.as_deref())
                .map_err(SaveError::Other)?;
            let store =
                history::Store::open(&source.root, source.identity).map_err(SaveError::Other)?;
            let _ = self.import_old_backup(
                &store,
                &primary,
                &legacy,
                &source.root,
                &source.path,
                source.identity,
            )?;
            store
                .capture(&primary, &legacy, &source.bytes, reason)
                .map_err(SaveError::Other)?;
            // Pin the predecessor inode through the final publication guard.
            let result = self.save_managed_encoded(&encoded, &source);
            drop(source.file);
            result?;
        } else {
            self.document
                .as_mut()
                .expect("document")
                .save(&self.editor.text)?;
        }
        if advance_citation_stamp
            && let Some(active) = &mut self.attachment_active
            && let Some(document) = &self.document
        {
            active.target.stamp = document.stamp;
        }
        self.dirty = false;
        self.status = "已保存".into();
        Ok(true)
    }

    pub(crate) fn bind_registered_route(
        &mut self,
        route: RegisteredNotesRoute,
    ) -> Result<(), String> {
        let scope = self.notebook.as_ref().ok_or("缺少原始笔记本。")?;
        let source = self.history_source().map_err(SaveError::message)?;
        let document = self.document.as_ref().ok_or("没有打开的笔记。")?;
        let original = std::str::from_utf8(&source.bytes).map_err(|e| e.to_string())?;
        let store = Store::from_environment().map_err(|e| e.to_string())?;
        text_workspace::validate_registered_note(
            &store,
            &route,
            scope.root(),
            &source.path,
            document.stamp,
            original,
            &jwm_file_core::Cancellation::default(),
        )
        .map_err(|e| e.to_string())?;
        self.registered_routes.insert(source.path, route);
        Ok(())
    }

    fn save_managed_encoded(
        &mut self,
        encoded: &str,
        source: &HistorySource,
    ) -> Result<(), SaveError> {
        let document = self.document.as_mut().expect("document");
        let Some(scope) = &self.notebook else {
            return document.save_encoded(encoded, sync_saved_note);
        };
        let path = document.file.path().ok_or(SaveError::Conflict)?;
        if let Some(route) = self.registered_routes.get(&path) {
            let original = std::str::from_utf8(&source.bytes).map_err(|_| SaveError::Conflict)?;
            let mut store =
                Store::from_environment().map_err(|error| SaveError::Other(error.to_string()))?;
            let saved = text_workspace::save_registered_note(
                &mut store,
                route,
                scope.root(),
                &path,
                document.stamp,
                original,
                encoded,
                &jwm_file_core::Cancellation::default(),
            )
            .map_err(|error| match error {
                text_workspace::TextWorkspaceError::Unavailable(_)
                | text_workspace::TextWorkspaceError::Source(
                    jwm_knowledge::local_source::LocalSourceError::Changed,
                )
                | text_workspace::TextWorkspaceError::Store(
                    jwm_knowledge::store::StoreError::RootNotAuthorized,
                ) => SaveError::Conflict,
                error => SaveError::Other(format!("已保留未保存的编辑内容：{error}")),
            })?;
            document.stamp = saved.version;
            // The verified route remains attached to this exact path. Its
            // future saves use the full file witness rather than a GIO etag.
            document.etag = None;
            return Ok(());
        }
        let name = path.file_name().ok_or(SaveError::Conflict)?;
        let parent = scope
            .member_parent(&path)
            .map_err(|_| SaveError::Conflict)?;
        let pinned = descriptor_path(&parent).join(name);
        let metadata = std::fs::symlink_metadata(&pinned).map_err(|_| SaveError::Conflict)?;
        if !metadata.is_file()
            || FileVersion::from(&metadata) != document.stamp
            || Self::scoped_member_version(scope, &path).ok() != Some(document.stamp)
        {
            return Err(SaveError::Conflict);
        }
        let original = std::mem::replace(&mut document.file, gio::File::for_path(pinned));
        let result = document.save_encoded(encoded, |saved, version, bytes| {
            sync_saved_note(saved, version, bytes)?;
            if Self::scoped_member_version(scope, &path).ok() != Some(version) {
                return Err(SaveError::Conflict);
            }
            Ok(())
        });
        document.file = original;
        result
    }
    fn history_source(&self) -> Result<HistorySource, SaveError> {
        let document = self
            .document
            .as_ref()
            .ok_or_else(|| SaveError::Other("没有打开的笔记。".into()))?;
        let path = document.file.path().ok_or(SaveError::Conflict)?;
        let (root, identity) = self
            .history_scope
            .clone()
            .or_else(|| {
                std::fs::metadata(&self.directory)
                    .ok()
                    .filter(|metadata| metadata.is_dir() && path.starts_with(&self.directory))
                    .map(|metadata| {
                        (
                            self.directory.clone(),
                            FileVersion::from(&metadata).identity(),
                        )
                    })
            })
            .ok_or(SaveError::Conflict)?;
        let source = match &self.notebook {
            Some(scope) => search::open_scoped_member(scope, &path),
            None => search::open_member(&root, identity, &path),
        }
        .map_err(|_| SaveError::Conflict)?;
        if FileVersion::from(&source.metadata().map_err(|_| SaveError::Conflict)?) != document.stamp
        {
            return Err(SaveError::Conflict);
        }
        let bytes = read_limited(&source).map_err(SaveError::Other)?;
        if FileVersion::from(&source.metadata().map_err(|_| SaveError::Conflict)?) != document.stamp
        {
            return Err(SaveError::Conflict);
        }
        Ok(HistorySource {
            root,
            path,
            identity,
            file: source,
            bytes,
        })
    }
    fn import_old_backup(
        &self,
        store: &history::Store,
        primary: &str,
        legacy: &str,
        root: &Path,
        path: &Path,
        identity: (u64, u64),
    ) -> Result<Option<Vec<history::Version>>, SaveError> {
        // A nonempty result is already the validated, sorted snapshot list
        // for this locked Store. No legacy import takes place in that branch.
        let versions = store.list(primary, legacy).map_err(SaveError::Other)?;
        if !versions.is_empty() {
            return Ok(Some(versions));
        }
        let mut backup = path.as_os_str().to_os_string();
        backup.push("~");
        let backup = PathBuf::from(backup);
        match std::fs::symlink_metadata(&backup) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(SaveError::Other(error.to_string())),
            Ok(_) => (),
        }
        let source = search::open_member(root, identity, &backup).map_err(SaveError::Other)?;
        let stamp = FileVersion::from(
            &source
                .metadata()
                .map_err(|error| SaveError::Other(error.to_string()))?,
        );
        let bytes = read_limited(&source).map_err(SaveError::Other)?;
        if FileVersion::from(
            &source
                .metadata()
                .map_err(|error| SaveError::Other(error.to_string()))?,
        ) != stamp
        {
            return Err(SaveError::Conflict);
        }
        store
            .capture(primary, legacy, &bytes, history::Reason::Legacy)
            .map_err(SaveError::Other)?;
        Ok(None)
    }
    pub(crate) fn is_markdown_document(&self) -> bool {
        self.preview.format == Format::Markdown
            && (self.managed
                || self
                    .document
                    .as_ref()
                    .and_then(|d| d.file.path())
                    .is_some_and(|p| {
                        p.extension().is_some_and(|ext| {
                            ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown")
                        })
                    }))
    }

    fn bind_preview_media(&mut self) {
        if !self.is_markdown_document() {
            return;
        }
        let Some(path) = self.document.as_ref().and_then(|d| d.file.path()) else {
            return;
        };
        let scope = if self.managed {
            self.history_scope.clone()
        } else {
            path.parent().and_then(|parent| {
                let meta = parent.metadata().ok()?;
                Some((parent.to_owned(), FileVersion::from(&meta).identity()))
            })
        };
        if let Some((root, identity)) = scope {
            self.preview.bind_media(root, identity, path);
        }
    }

    pub(crate) fn paste_image(
        &mut self,
        image: arboard::ImageData<'static>,
    ) -> Result<(), SaveError> {
        if !self.is_markdown_document() || !self.editor.preedit.is_empty() {
            return Err(SaveError::Other(
                "请在笔记或 Markdown 正文中粘贴图片。".into(),
            ));
        }
        if self.attachment_active.is_some() {
            return Err(SaveError::Other(
                "另一个附件仍在处理，请稍后再粘贴。".into(),
            ));
        }
        if self.managed {
            self.persist()?;
        }
        let target = self.attachment_target()?;
        let label = "粘贴图片.png".to_owned();
        if self.search_wake.is_none() {
            let digest = attachments::import_clipboard(
                &target.root,
                target.identity,
                image,
                &AtomicBool::new(false),
            )
            .map_err(SaveError::Other)?;
            return self.insert_imported_attachment(&target, &digest, &label);
        }
        let root = target.root.clone();
        let identity = target.identity;
        self.start_attachment(target, move |cancelled| {
            let digest = attachments::import_clipboard(&root, identity, image, cancelled)?;
            Ok(AttachmentResult::Imported(digest, label))
        })
    }

    fn attachment_target(&self) -> Result<AttachmentTarget, SaveError> {
        let document = self.document.as_ref().ok_or(SaveError::Conflict)?;
        let (root, identity, path, file) = if self.managed {
            let source = self.history_source()?;
            (source.root, source.identity, source.path, source.file)
        } else {
            // External Markdown shares the private sibling store. Never autosave its source.
            let path = document.file.path().ok_or(SaveError::Conflict)?;
            let scope = NotebookScope::open(path.parent().ok_or(SaveError::Conflict)?)
                .map_err(SaveError::Other)?;
            let file = search::open_scoped_member(&scope, &path).map_err(SaveError::Other)?;
            if FileVersion::from(&file.metadata().map_err(|_| SaveError::Conflict)?)
                != document.stamp
            {
                return Err(SaveError::Conflict);
            }
            (scope.root().to_owned(), scope.identity(), path, file)
        };
        Ok(AttachmentTarget {
            root,
            path,
            identity,
            stamp: document.stamp,
            revision: self.editor.revision,
            cursor: self.editor.cursor,
            anchor: self.editor.anchor,
            _source: file,
        })
    }
    fn attachment_is_current(&self, target: &AttachmentTarget) -> bool {
        self.editor.revision == target.revision
            && self.editor.cursor == target.cursor
            && self.editor.anchor == target.anchor
            && self.document.as_ref().is_some_and(|document| {
                document.file.path().as_ref() == Some(&target.path)
                    && document.stamp == target.stamp
                    && self.document_version(document).ok() == Some(target.stamp)
            })
            && std::fs::metadata(&target.root)
                .ok()
                .is_some_and(|metadata| FileVersion::from(&metadata).identity() == target.identity)
    }
    pub(crate) fn can_record(&self) -> bool {
        self.managed
            && self.document.is_some()
            && self.attachment_active.is_none()
            && self.attachment_ready.is_none()
            && self.attachment_error.is_none()
            && self.knowledge_active.is_none()
            && self.knowledge_pending.is_none()
            && self.editor.cursor == self.editor.anchor
            && self.editor.preedit.is_empty()
    }

    pub(crate) fn attach_file(&mut self, path: &Path) -> Result<(), SaveError> {
        self.import_file(path, None)
    }

    pub(crate) fn attach_recording(
        &mut self,
        path: &Path,
        recording: crate::notes_recording::Recording,
    ) -> Result<(), SaveError> {
        self.import_file(path, Some(recording))
    }

    fn import_file(
        &mut self,
        path: &Path,
        recording: Option<crate::notes_recording::Recording>,
    ) -> Result<(), SaveError> {
        if !self.managed {
            return Err(SaveError::Other("请在笔记本内插入附件。".into()));
        }
        if self.attachment_active.is_some() {
            return Err(SaveError::Other(
                "已有附件任务正在处理，Esc 可取消。".into(),
            ));
        }
        let input = attachments::PinnedSource::open(path).map_err(SaveError::Other)?;
        self.persist()?;
        let target = self.attachment_target()?;
        if self.search_wake.is_none() {
            let digest = attachments::import(&target.root, target.identity, &input)
                .map_err(SaveError::Other)?;
            return self.insert_imported_attachment(&target, &digest, &input.label);
        }
        let root = target.root.clone();
        let identity = target.identity;
        self.start_attachment(target, move |cancelled| {
            // Keep the WAV's directory entry (and therefore ctime) stable through import.
            let _recording = recording;
            let digest = attachments::import_until(&root, identity, &input, cancelled)?;
            Ok(AttachmentResult::Imported(digest, input.label))
        })
    }
    pub(crate) fn capture_video_citation(&mut self, path: PathBuf) -> Result<(), SaveError> {
        if !self.managed || self.search_wake.is_none() {
            return Err(SaveError::Other(
                "请在已打开的笔记本草稿中插入 Video 片段。".into(),
            ));
        }
        if self.attachment_active.is_some() {
            return Err(SaveError::Other("另一个附件或片段任务仍在处理。".into()));
        }
        if self.editor.cursor != self.editor.anchor {
            return Err(SaveError::Other("请定位插入点；不会覆盖所选正文。".into()));
        }
        let target = self.attachment_target()?;
        let draft = self.editor.text.clone();
        let cursor = target.cursor;
        self.start_attachment(target, move |cancelled| {
            video::capture(&path, &draft, cursor, cancelled).map(AttachmentResult::VideoCitation)
        })?;
        if let Some(active) = &mut self.attachment_active {
            active.citation_capture = true;
        }
        self.status = "请在 Video 中标记 A–B 并发送 · Esc 取消".into();
        Ok(())
    }

    pub(crate) fn capture_picture_citation(&mut self, path: PathBuf) -> Result<(), SaveError> {
        if !self.managed || self.search_wake.is_none() {
            return Err(SaveError::Other(
                "请在已打开的笔记本草稿中插入 Picture 区域。".into(),
            ));
        }
        if self.attachment_active.is_some() {
            return Err(SaveError::Other("另一个附件或片段任务仍在处理。".into()));
        }
        if self.editor.cursor != self.editor.anchor {
            return Err(SaveError::Other("请定位插入点；不会覆盖所选正文。".into()));
        }
        let target = self.attachment_target()?;
        let draft = self.editor.text.clone();
        let cursor = target.cursor;
        self.start_attachment(target, move |cancelled| {
            picture::capture(&path, &draft, cursor, cancelled)
                .map(AttachmentResult::PictureCitation)
        })?;
        if let Some(active) = &mut self.attachment_active {
            active.citation_capture = true;
        }
        self.status = "请在 Picture 中选择区域并发送 · Esc 取消".into();
        Ok(())
    }

    fn insert_imported_attachment(
        &mut self,
        target: &AttachmentTarget,
        digest: &str,
        label: &str,
    ) -> Result<(), SaveError> {
        if !self.attachment_is_current(target) {
            return Err(SaveError::Other(
                "附件已导入，当前笔记或光标已改变，请重新插入链接。".into(),
            ));
        }
        let link = attachments::markdown(&target.root, &target.path, digest, label)
            .map_err(SaveError::Other)?;
        let start = self.editor.selection().start;
        let after = self.editor.text.len() - self.editor.selection().len();
        if after.saturating_add(link.len()) > self.replacement_limit() {
            return Err(SaveError::Other(
                "插入附件后将超过 8 MiB，未修改正文。".into(),
            ));
        }
        self.editor.insert(&link);
        self.edited();
        if crate::notes_media::kind(Path::new(label)).is_some() {
            self.preview.show_media_at(start);
        }
        if self.managed {
            self.save_with_refresh()?;
            self.status = "附件已存入笔记本，链接已保存 · Ctrl+Enter 打开".into();
        } else {
            self.status = "图片已存入同目录的 .jwm-attachments · Ctrl+S 保存正文".into();
        }
        Ok(())
    }
    #[cfg(test)]
    pub(crate) fn attachment_preview(&self) -> Result<Option<AttachmentPreview>, String> {
        if !self.managed {
            return Ok(None);
        }
        let Some(path) = self
            .document
            .as_ref()
            .and_then(|document| document.file.path())
        else {
            return Ok(None);
        };
        let root = self
            .history_scope
            .as_ref()
            .map(|(root, _)| root)
            .unwrap_or(&self.directory);
        let Some((digest, label)) =
            attachments::reference(root, &path, &self.editor.text, self.editor.cursor)
        else {
            return Ok(None);
        };
        let source = self.history_source().map_err(SaveError::message)?;
        attachments::preview(&source.root, source.identity, &digest, label).map(Some)
    }
    pub(crate) fn open_attachment(&mut self) -> Result<bool, String> {
        self.open_attachment_at(self.editor.cursor)
    }
    pub(crate) fn open_attachment_at(&mut self, offset: usize) -> Result<bool, String> {
        if !self.managed && !self.is_markdown_document() {
            return Ok(false);
        }
        let Some(path) = self
            .document
            .as_ref()
            .and_then(|document| document.file.path())
        else {
            return Ok(false);
        };
        let root = self
            .history_scope
            .as_ref()
            .map(|(root, _)| root)
            .map(PathBuf::as_path)
            .unwrap_or_else(|| {
                if self.managed {
                    &self.directory
                } else {
                    path.parent().unwrap_or(Path::new("."))
                }
            });
        let Some((digest, label)) = attachments::reference(root, &path, &self.editor.text, offset)
        else {
            return Ok(false);
        };
        if self.attachment_active.is_some() {
            return Err("已有附件任务正在处理，Esc 可取消。".into());
        }
        let target = self.attachment_target().map_err(SaveError::message)?;
        if self.search_wake.is_none() {
            self.attachment_ready = Some(attachments::preview(
                &target.root,
                target.identity,
                &digest,
                label,
            )?);
            return Ok(true);
        }
        let root = target.root.clone();
        let identity = target.identity;
        self.start_attachment(target, move |cancelled| {
            attachments::preview_until(&root, identity, &digest, label, cancelled)
                .map(AttachmentResult::Opened)
        })
        .map_err(SaveError::message)?;
        Ok(true)
    }
    fn start_attachment(
        &mut self,
        target: AttachmentTarget,
        work: impl FnOnce(&AtomicBool) -> Result<AttachmentResult, String> + Send + 'static,
    ) -> Result<(), SaveError> {
        let wake = self.search_wake.as_ref().expect("attachment wake").clone();
        let flag = Arc::new(AtomicBool::new(false));
        let cancelled = flag.clone();
        let (send, result) = mpsc::channel();
        std::thread::Builder::new()
            .name("jwm-notes-attachment".into())
            .spawn(move || {
                let value = work(&cancelled);
                let _ = send.send(value);
                wake();
            })
            .map_err(|error| SaveError::Other(error.to_string()))?;
        self.attachment_active = Some(AttachmentWorker {
            target,
            citation_capture: false,
            result,
            cancelled: flag,
        });
        self.status = "正在后台处理附件 · Esc 取消".into();
        Ok(())
    }
    pub(crate) fn cancel_attachment(&mut self) {
        if let Some(active) = &self.attachment_active {
            active.cancelled.store(true, Ordering::Relaxed);
            self.status = "附件任务已取消，当前笔记已保留。".into();
        }
        self.attachment_ready = None;
    }
    pub(crate) fn poll_attachment(&mut self) -> bool {
        let Some(active) = &self.attachment_active else {
            return false;
        };
        let result = match active.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err("附件任务意外结束。".into()),
        };
        let active = self.attachment_active.take().expect("attachment worker");
        if active.cancelled.load(Ordering::Relaxed) {
            return true;
        }
        if !self.attachment_is_current(&active.target) {
            self.status = "附件任务已过期，当前笔记已保留。".into();
            return true;
        }
        match result {
            Ok(AttachmentResult::Imported(digest, label)) => {
                if let Err(error) = self.insert_imported_attachment(&active.target, &digest, &label)
                {
                    self.attachment_error = Some(error);
                }
            }
            Ok(AttachmentResult::Opened(preview)) => {
                self.status = "已校验附件 · Ctrl+Enter 重新打开".into();
                self.attachment_ready = Some(preview);
            }
            Ok(AttachmentResult::VideoCitation(insertion)) => {
                self.editor.insert(&insertion);
                self.edited();
                self.status = "已插入 Video 片段 · Ctrl+Enter 打开".into();
            }
            Ok(AttachmentResult::PictureCitation(insertion)) => {
                self.editor.insert(&insertion);
                self.edited();
                self.status = "已插入 Picture 区域 · Ctrl+Enter 打开".into();
            }
            Err(error) => self.attachment_error = Some(SaveError::Other(error)),
        }
        true
    }

    pub(crate) fn history_view(&mut self) -> Result<HistoryView, SaveError> {
        if !self.managed {
            return Err(SaveError::Other("版本历史用于当前笔记本内的笔记。".into()));
        }
        self.cancel_knowledge();
        self.cancel_attachment();
        self.persist()?;
        let source = self.history_source()?;
        let id = knowledge::document_id(&self.editor.text).ok().flatten();
        let (primary, legacy) =
            history::keys(&source.root, &source.path, id.as_deref()).map_err(SaveError::Other)?;
        let store =
            history::Store::open(&source.root, source.identity).map_err(SaveError::Other)?;
        let versions = match self.import_old_backup(
            &store,
            &primary,
            &legacy,
            &source.root,
            &source.path,
            source.identity,
        )? {
            Some(versions) => versions,
            // The initially empty path may have imported a legacy backup.
            // Observe the store again in that case, as before.
            None => store.list(&primary, &legacy).map_err(SaveError::Other)?,
        };
        drop(store);
        let mut view = HistoryView {
            versions,
            selected: 0,
            preview: String::new(),
            offset: 0,
            root: source.root,
            root_identity: source.identity,
            path: source.path,
            stamp: self.document.as_ref().expect("document").stamp,
            revision: self.editor.revision,
            _source: source.file,
            payload: None,
        };
        if !view.versions.is_empty() {
            view.select(0).map_err(SaveError::Other)?;
        }
        Ok(view)
    }
    pub(crate) fn restore_history(
        &mut self,
        view: &HistoryView,
        selected: usize,
    ) -> Result<(), SaveError> {
        if selected != view.selected
            || self.dirty
            || self.editor.revision != view.revision
            || self.document.as_ref().is_none_or(|document| {
                document.file.path().as_ref() != Some(&view.path) || document.stamp != view.stamp
            })
        {
            return Err(SaveError::Other(
                "历史预览已过期，请重新打开版本历史。".into(),
            ));
        }
        let source = self.history_source()?;
        if source.identity != view.root_identity {
            return Err(SaveError::Conflict);
        }
        let bytes = view
            .payload
            .as_ref()
            .ok_or_else(|| SaveError::Other("请选择一个历史版本。".into()))?;
        let (mut text, bom, crlf) = decode_note_bytes(bytes).map_err(SaveError::Other)?;
        if let Ok(Some(id)) = knowledge::document_id(&self.editor.text) {
            text = knowledge::restore_identity(&text, &id).map_err(SaveError::Other)?;
        }
        encode_text(&text, bom, crlf).map_err(SaveError::Other)?;
        let id = knowledge::document_id(&text).ok().flatten();
        let (primary, legacy) =
            history::keys(&source.root, &source.path, id.as_deref()).map_err(SaveError::Other)?;
        {
            let store =
                history::Store::open(&source.root, source.identity).map_err(SaveError::Other)?;
            let _ = self.import_old_backup(
                &store,
                &primary,
                &legacy,
                &source.root,
                &source.path,
                source.identity,
            )?;
            store
                .capture(&primary, &legacy, &source.bytes, history::Reason::Restore)
                .map_err(SaveError::Other)?;
        }
        // The approved snapshot is held in the modal, independent of later
        // pathname substitutions or retention pruning. Its current predecessor
        // is durable before changing either the editor or the original file.
        self.editor = Editor::new(text);
        let document = self.document.as_mut().expect("document");
        document.bom = bom;
        document.crlf = crlf;
        self.edited();
        self.persist_reason(history::Reason::Restore)?;
        let document = self.document.take().expect("document");
        let text = self.editor.text.clone();
        self.adopt_document(document, text);
        self.status = "已恢复历史版本 · 恢复前内容已保留".into();
        self.refresh_notebook();
        Ok(())
    }

    pub fn save(&mut self) -> Result<(), String> {
        self.save_with_refresh().map_err(SaveError::message)
    }

    /// Acknowledge the completed write immediately, but rebuild the notebook
    /// on its existing worker. Explicit save, close and autosave share this
    /// ordering; callers still decide how to present save failures.
    pub(crate) fn save_with_refresh(&mut self) -> Result<(), SaveError> {
        if self.persist()? && self.managed {
            self.refresh_notebook();
        }
        Ok(())
    }
    /// Re-scan results for the existing filter without touching the open note.
    pub fn refresh_notebook(&mut self) {
        if let Some(id) = self.backlinks_target.clone()
            && self.search.text == format!("[[id:{id}")
        {
            if let Err(error) = self.request_knowledge(KnowledgeAction::Backlinks(id)) {
                self.status = error;
            }
            return;
        }
        if !self.managed {
            return;
        }
        let keep_painted =
            !self.rows.is_empty() && (self.current_rows().is_some() || self.painted_refresh());
        self.update_query();
        self.painted_refresh = keep_painted && self.search_pending();
    }
    pub fn open_result(&mut self, path: PathBuf) -> Result<(), String> {
        if self.row_versions.contains_key(&path)
            && self
                .document
                .as_ref()
                .and_then(|document| document.file.path())
                .as_ref()
                != Some(&path)
        {
            return self.open_indexed_result(path);
        }
        // Keep save and load ordered; only the notebook scan belongs off
        // the input loop. If a save succeeded but loading failed, still
        // refresh so the saved title and modification time can be shown.
        let saved = self.persist().map_err(SaveError::message)?;
        let opened = self.load(path);
        if opened.is_ok() || saved {
            self.refresh_notebook();
        }
        opened
    }
    pub(crate) fn conflict_target(&self) -> Option<ConflictTarget> {
        if !self.dirty {
            return None;
        }
        let document = self.document.as_ref()?;
        Some(ConflictTarget {
            file: document.file.clone(),
            stamp: document.stamp,
            revision: self.editor.revision,
        })
    }

    pub(crate) fn keep_conflict_copy(
        &mut self,
        reserved: impl Fn(&Path) -> bool,
    ) -> Result<PathBuf, String> {
        if !self.dirty {
            return Err("没有需要保留的未保存修改。".into());
        }
        let source = self.document.as_ref().ok_or("没有可保存的文件。")?;
        let original = source.file.path().ok_or("请选择本地文件。")?;
        let (bom, crlf) = (source.bom, source.crlf);
        let bytes = encode_text(&self.editor.text, bom, crlf)?;
        let parent = self
            .notebook
            .as_ref()
            .map(|scope| scope.member_parent(&original))
            .transpose()?;
        let path = publish_recovery(&original, bytes.as_bytes(), parent.as_ref(), reserved)?;
        let read_path = match &parent {
            Some(parent) => {
                descriptor_path(parent).join(path.file_name().ok_or("副本文件名无效。")?)
            }
            None => path.clone(),
        };
        // Verify the bytes and stamp the new inode after removing its staging
        // hard link. Keep the editor's encoding rules and in-memory content.
        let (mut document, _) =
            TextFile::load_with_reader(gio::File::for_path(read_path), |stream| {
                let read = read_limited(stream.into_read())?;
                if read != bytes.as_bytes() {
                    return Err("副本已发生变化，当前编辑内容仍保留。".into());
                }
                Ok(read)
            })
            .map_err(|error| format!("副本已写入 {}，但无法切换：{error}", path.display()))?;
        if let Some(scope) = &self.notebook
            && Self::scoped_member_version(scope, &path).ok() != Some(document.stamp)
        {
            return Err("笔记本已变化，当前编辑内容仍保留。请另存为。".into());
        }
        document.file = gio::File::for_path(&path);
        document.bom = bom;
        document.crlf = crlf;
        self.document = Some(document);
        self.bind_preview_media();
        self.dirty = false;
        self.due = None;
        if self.managed {
            self.refresh_notebook();
        }
        self.status = format!("已保留副本：{}", path.display());
        Ok(path)
    }
    pub fn save_as(&mut self, path: &Path) -> Result<(), String> {
        let file = gio::File::for_path(path);
        if self.document.as_ref().is_some_and(|d| d.file == file) {
            return self.save();
        }
        let (bom, crlf) = self
            .document
            .as_ref()
            .map(|d| (d.bom, d.crlf))
            .unwrap_or_default();
        let encoded = encode_text(&self.editor.text, bom, crlf)?;
        let etag = file
            .replace_contents(
                encoded.as_bytes(),
                None,
                false,
                gio::FileCreateFlags::PRIVATE,
                gio::Cancellable::NONE,
            )
            .map_err(|e| e.to_string())?;
        if !self.managed {
            self.document = Some(TextFile {
                stamp: local_file_version(&file)?,
                file,
                etag,
                bom,
                crlf,
            });
            let format = Format::detect(path);
            if self.preview.format != format {
                self.editor.set_language(format.language());
                self.preview = Preview::new(format, self.preview.enabled);
            }
            self.bind_preview_media();
            self.dirty = false;
        }
        self.status = "已导出 / 保存文本文件".into();
        Ok(())
    }
    pub fn refresh(&mut self) {
        #[cfg(test)]
        {
            self.refreshes += 1;
        }
        self.advance_query();
        self.pending_search = None;
        self.cancel_scan();
        let query = self.search.text.to_lowercase();
        let cancelled = AtomicBool::new(false);
        let result = if let Some(scope) = &self.notebook {
            search::direct_in(&self.directory, Some(scope), &query, &cancelled)
        } else {
            search::direct(&self.directory, &query, &cancelled)
        };
        match result {
            Ok(snapshot) => self.publish_snapshot(snapshot),
            Err(error) => {
                self.publish_rows(Vec::new());
                self.status = error;
            }
        }
    }

    pub fn painted_refresh(&self) -> bool {
        self.painted_refresh && self.query_text == self.search.text && self.search_pending()
    }

    pub(crate) fn trace_visible_search_preview(&self) {
        trace_provisional_search(self.query_generation, "draw");
    }

    pub(crate) fn provisional_titles(&self) -> &[String] {
        if !self.painted_refresh() && self.query_text == self.search.text && self.search_pending() {
            &self.provisional_titles
        } else {
            &[]
        }
    }

    fn advance_query(&mut self) {
        if self.query_text != self.search.text {
            self.query_text.clone_from(&self.search.text);
            self.query_generation = self
                .query_generation
                .checked_add(1)
                .expect("search generations exhausted");
        }
    }

    fn cancel_scan(&self) {
        if let Some(cancelled) = &self.search_maintenance {
            cancelled.store(true, Ordering::Relaxed);
        }
        if let Some(active) = &self.search_active {
            active.cancelled.store(true, Ordering::Relaxed);
        }
    }

    pub fn set_search_wake(&mut self, wake: SearchWake) {
        self.search_wake = self.managed.then_some(wake);
    }

    pub fn current_rows(&self) -> Option<u64> {
        (!self.search_pending() && self.query_text == self.search.text)
            .then_some(self.query_generation)
    }

    pub fn search_pending(&self) -> bool {
        self.pending_search.is_some()
            || self
                .search_active
                .as_ref()
                .is_some_and(|active| !active.cancelled.load(Ordering::Relaxed))
    }

    pub fn update_query(&mut self) {
        if self
            .backlinks_target
            .as_ref()
            .is_some_and(|id| self.search.text != format!("[[id:{id}"))
        {
            self.backlinks_target = None;
        }
        self.painted_refresh = false;
        if self.search_wake.is_none() {
            self.refresh();
            return;
        }
        let new_query = self.query_text != self.search.text;
        self.advance_query();
        self.provisional_titles.clear();
        self.pending_search = Some((self.search.text.to_lowercase(), new_query));
        self.cancel_scan();
        self.start_scan();
    }

    fn search_cache_directory(&self) -> PathBuf {
        #[cfg(test)]
        {
            self.search_test_cache.0.clone()
        }
        #[cfg(not(test))]
        {
            glib::user_cache_dir().join("jwm/notes-search")
        }
    }

    fn start_scan(&mut self) {
        if self.search_active.is_some() {
            return;
        }
        let Some((query, new_query)) = self.pending_search.take() else {
            return;
        };
        let wake = self
            .search_wake
            .as_ref()
            .expect("search event missing")
            .clone();
        let flag = Arc::new(AtomicBool::new(false));
        let worker_flag = flag.clone();
        let generation = self.query_generation;
        let directory = self.directory.clone();
        let notebook = self.notebook.clone();
        let cache = self.search_cache_directory();
        #[cfg(test)]
        let cache_lease = self.search_test_cache.clone();
        let (tx, rx) = mpsc::channel();
        match std::thread::Builder::new()
            .name("jwm-notes-search".into())
            .spawn(move || {
                #[cfg(test)]
                let _cache_lease = cache_lease;
                // A preview is optional. Keep the existing single worker and
                // cancellation discipline. The SQL budget bounds the extra work
                // before reconciliation and no empty preview is ever displayed.
                if new_query {
                    match search::search_provisional(
                        &directory,
                        notebook.as_ref(),
                        &cache,
                        &query,
                        &worker_flag,
                        std::time::Instant::now() + std::time::Duration::from_millis(16),
                    ) {
                        Ok(Some(preview)) if !preview.rows.is_empty() => {
                            if !worker_flag.load(Ordering::Relaxed)
                                && tx.send(SearchUpdate::Preview(preview)).is_ok()
                            {
                                trace_provisional_search(generation, "queued");
                                wake();
                            }
                        }
                        Ok(Some(_)) => trace_provisional_search(generation, "empty"),
                        Ok(None) => trace_provisional_search(generation, "unavailable"),
                        Err(_) => trace_provisional_search(generation, "read-failed"),
                    }
                }
                if worker_flag.load(Ordering::Relaxed) {
                    // Dropping the sender and waking lets the UI start its replacement.
                    drop(tx);
                    wake();
                    return;
                }
                let rows = if let Some(scope) = &notebook {
                    search::scan_in(&directory, Some(scope), &cache, &query, worker_flag.clone())
                } else {
                    search::scan(&directory, &cache, &query, worker_flag.clone())
                };
                // Publish before waking the event loop. A closed window owns no receiver.
                // Only an unfiltered, successfully indexed refresh may start
                // maintenance. Final results do not wait for the optional DDL.
                let maintenance = rows.as_ref().ok().and_then(|snapshot| {
                    (query.is_empty() && snapshot.index_error.is_none())
                        .then_some(snapshot.root_identity)
                });
                let published = tx.send(SearchUpdate::Final(rows)).is_ok();
                wake();
                if published && let Some(identity) = maintenance {
                    let _ = search::maintain_preview_order(
                        &directory,
                        notebook.as_ref(),
                        &cache,
                        identity,
                        &worker_flag,
                    );
                }
            }) {
            Ok(_) => {
                self.search_maintenance = Some(flag.clone());
                self.search_active = Some(ActiveSearch {
                    result: rx,
                    cancelled: flag,
                })
            }
            Err(_) => self.refresh(),
        }
    }

    pub fn poll_search(&mut self) -> bool {
        let Some(active) = &self.search_active else {
            return false;
        };
        let mut changed = false;
        let result = loop {
            match active.result.try_recv() {
                Ok(SearchUpdate::Preview(preview)) => {
                    if !active.cancelled.load(Ordering::Relaxed) && !self.painted_refresh() {
                        self.provisional_titles =
                            preview.rows.into_iter().map(|(_, title)| title).collect();
                        changed = true;
                    }
                    // A final update already queued wins in the same UI turn.
                }
                Ok(SearchUpdate::Final(rows)) => {
                    if changed {
                        trace_provisional_search(self.query_generation, "coalesced-with-final");
                    }
                    break Some(rows);
                }
                Err(TryRecvError::Empty) => {
                    if changed {
                        trace_provisional_search(
                            self.query_generation,
                            "provisional-state-published",
                        );
                    }
                    return changed;
                }
                Err(TryRecvError::Disconnected) => break None,
            }
        };
        let active = self.search_active.take().expect("active scan");
        if active.cancelled.load(Ordering::Relaxed) {
            self.start_scan();
            // Start may synchronously recover from a thread creation failure.
            return !self.search_pending();
        }
        match result {
            Some(Ok(snapshot)) => self.publish_snapshot(snapshot),
            Some(Err(error)) => {
                self.publish_rows(Vec::new());
                self.status = error;
            }
            None => self.refresh(),
        }
        true
    }

    fn publish_snapshot(&mut self, snapshot: search::Snapshot) {
        if let Some(scope) = &self.notebook
            && (snapshot.root_identity != scope.identity() || scope.verify().is_err())
        {
            self.publish_rows(Vec::new());
            self.status = crate::notes_scope::CHANGED.into();
            return;
        }
        let error = snapshot.index_error.clone();
        self.publish_rows(snapshot.rows);
        self.row_versions = snapshot.versions;
        self.row_scope = Some(snapshot.root_identity);
        if self.managed
            && self.history_scope.is_none()
            && self
                .document
                .as_ref()
                .and_then(|document| document.file.path())
                .is_some_and(|path| path.starts_with(&self.directory))
        {
            self.history_scope = Some((self.directory.clone(), snapshot.root_identity));
        }
        if let Some(error) = error {
            self.status = format!("全文索引暂不可用，已使用文件扫描：{error}");
        }
    }

    pub(crate) fn open_indexed_result(&mut self, path: PathBuf) -> Result<(), String> {
        let expected = self
            .row_versions
            .get(&path)
            .copied()
            .ok_or("搜索结果已过期，请刷新。")?;
        let identity = self.row_scope.ok_or("搜索目录已过期，请刷新。")?;
        self.persist().map_err(SaveError::message)?;
        if let Some(scope) = &self.notebook {
            if identity != scope.identity() {
                return Err(crate::notes_scope::CHANGED.into());
            }
            let (document, text) =
                Self::load_scoped_member(scope, &path, Some(expected.cache_key_bytes()))?;
            self.adopt_document(document, text);
            self.refresh_notebook();
            return Ok(());
        }
        let opened = search::open_member(&self.directory, identity, &path)?;
        if FileVersion::from(&opened.metadata().map_err(|e| e.to_string())?) != expected {
            return Err("搜索结果已被修改或替换，请刷新。".into());
        }
        // GIO reads the pinned descriptor, then retains the logical path for
        // the existing identity/etag save guard. No second path read is needed.
        let pinned = PathBuf::from(format!("/proc/self/fd/{}", opened.as_raw_fd()));
        let (mut document, text) = TextFile::load(gio::File::for_path(pinned))?;
        if document.stamp != expected {
            return Err("搜索结果在读取期间已改变。".into());
        }
        let current = search::open_member(&self.directory, identity, &path)?;
        if FileVersion::from(&current.metadata().map_err(|e| e.to_string())?) != expected {
            return Err("搜索结果在读取期间已被替换。".into());
        }
        document.file = gio::File::for_path(&path);
        self.adopt_document(document, text);
        self.refresh_notebook();
        Ok(())
    }

    fn publish_rows(&mut self, rows: NotesRows) {
        // A refreshed result set invalidates hit regions from the prior frame,
        // including when the query text stayed the same.
        self.query_generation = self
            .query_generation
            .checked_add(1)
            .expect("search generations exhausted");
        self.row_versions.clear();
        self.row_scope = None;
        self.painted_refresh = false;
        self.provisional_titles.clear();
        self.rows = rows;
        self.list_scroll = self
            .list_scroll
            .min((self.rows.len() as f64 * 48. - 48.).max(0.));
    }

    fn knowledge_scope(&self) -> Result<(), String> {
        if !self.managed {
            return Err("请先在笔记本中打开笔记。".into());
        }
        let document = self.document.as_ref().ok_or("没有打开的笔记。")?;
        let path = document.file.path().ok_or("没有打开的笔记。")?;
        if let Some(scope) = &self.notebook {
            if Self::scoped_member_version(scope, &path)? != document.stamp {
                return Err("笔记已被其他程序修改，请重新打开。".into());
            }
            return Ok(());
        }
        let root = std::fs::canonicalize(&self.directory).map_err(|e| e.to_string())?;
        let metadata = std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if !metadata.is_file()
            || !std::fs::canonicalize(&path)
                .map_err(|e| e.to_string())?
                .starts_with(root)
        {
            return Err("当前笔记不在知识索引的目录范围内。".into());
        }
        Ok(())
    }

    pub(crate) fn copy_knowledge_link(&mut self) -> Result<String, String> {
        self.knowledge_scope()?;
        if knowledge::document_id(&self.editor.text)?.is_none() {
            let id = knowledge::new_id()?;
            let text = knowledge::with_identity(&self.editor.text, &id);
            if knowledge::document_id(&text)?.as_deref() != Some(&id) {
                return Err("请关闭未完成的代码块后再生成稳定链接。".into());
            }
            self.editor.cursor = self.editor.text.len();
            self.editor.anchor = self.editor.cursor;
            self.editor.insert(&text[self.editor.text.len()..]);
            self.edited();
        }
        self.persist().map_err(SaveError::message)?;
        let id = knowledge::document_id(&self.editor.text)?.ok_or("没有文档 ID。")?;
        let link = knowledge::link(&id, None, &self.title());
        self.request_knowledge(KnowledgeAction::Copy { id, link })?;
        Ok(self.knowledge_clipboard.take().unwrap_or_default())
    }

    pub(crate) fn copy_block_link(&mut self) -> Result<String, String> {
        self.knowledge_scope()?;
        let (mut text, cursor, block) = blocks::anchor(&self.editor.text, self.editor.cursor)?;
        if knowledge::document_id(&text)?.is_none() {
            text = knowledge::with_identity(&text, &knowledge::new_id()?);
        }
        let id = knowledge::document_id(&text)?.ok_or("无法生成文档 ID。")?;
        if text != self.editor.text {
            let anchor = self.editor.anchor;
            let inserted = cursor - self.editor.cursor;
            let insertion_start = blocks::resolve(&text, &block)?.start - inserted;
            self.editor.select_all();
            self.editor.insert(&text);
            self.editor.cursor = cursor;
            self.editor.anchor = if anchor >= insertion_start {
                anchor + inserted
            } else {
                anchor
            };
            self.edited();
        }
        self.persist().map_err(SaveError::message)?;
        let link = knowledge::link(&id, Some(&block), &self.title());
        self.request_knowledge(KnowledgeAction::Copy { id, link })?;
        Ok(self.knowledge_clipboard.take().unwrap_or_default())
    }

    pub(crate) fn follow_knowledge_link(&mut self) -> Result<(), String> {
        self.knowledge_scope()?;
        let (_, id, block) = knowledge::link_targets(&self.editor.text)
            .into_iter()
            .find(|(range, _, _)| {
                range.start <= self.editor.cursor && self.editor.cursor <= range.end
            })
            .ok_or("请将光标放在 [[id:…|标题]] 链接中。")?;
        self.persist().map_err(SaveError::message)?;
        self.request_knowledge(KnowledgeAction::Follow { id, block })
    }

    pub(crate) fn excerpt_at_caret(&self) -> Option<&str> {
        use jwm_markdown::references::{Kind, links};

        links(&self.editor.text)
            .into_iter()
            .find(|link| link.kind == Kind::Excerpt && link.range.contains(&self.editor.cursor))
            .map(|link| link.id)
    }

    pub(crate) fn show_backlinks(&mut self) -> Result<(), String> {
        self.knowledge_scope()?;
        let id = knowledge::document_id(&self.editor.text)?
            .ok_or("请先使用 Ctrl+Shift+L 为当前笔记生成稳定链接。")?;
        self.persist().map_err(SaveError::message)?;
        self.request_knowledge(KnowledgeAction::Backlinks(id))
    }

    fn request_knowledge(&mut self, action: KnowledgeAction) -> Result<(), String> {
        let document = self.document.as_ref().ok_or("没有打开的笔记。")?;
        let request = KnowledgeRequest {
            action,
            source: document.file.path().ok_or("需要本地笔记。")?,
            stamp: document.stamp,
            revision: self.editor.revision,
            query: self.search.text.clone(),
        };
        if self.search_wake.is_none() {
            let (id, backlinks) = request.action.lookup();
            let result = knowledge_index::Index::refresh(
                &self.directory,
                self.notebook.as_ref(),
                &self.knowledge_cache_directory(),
                id,
                backlinks,
                || false,
            );
            return self.finish_knowledge(request, result);
        }
        self.cancel_knowledge();
        self.knowledge_pending = Some(request);
        self.status = "正在后台更新知识索引…".into();
        self.start_knowledge();
        Ok(())
    }

    fn cancel_knowledge(&mut self) {
        self.knowledge_pending = None;
        self.knowledge_clipboard = None;
        self.knowledge_focus = None;
        if let Some(active) = &self.knowledge_active {
            active.cancelled.store(true, Ordering::Relaxed);
        }
    }

    fn knowledge_cache_directory(&self) -> PathBuf {
        #[cfg(test)]
        {
            self.search_test_cache.0.join("knowledge")
        }
        #[cfg(not(test))]
        {
            glib::user_cache_dir().join("jwm/notes-knowledge")
        }
    }

    fn start_knowledge(&mut self) {
        if self.knowledge_active.is_some() {
            return;
        }
        let Some(request) = self.knowledge_pending.take() else {
            return;
        };
        let Some(wake) = self.search_wake.clone() else {
            return;
        };
        let directory = self.directory.clone();
        let notebook = self.notebook.clone();
        let cache = self.knowledge_cache_directory();
        #[cfg(test)]
        let cache_lease = self.search_test_cache.clone();
        let (id, backlinks) = request.action.lookup();
        let id = id.to_owned();
        let flag = Arc::new(AtomicBool::new(false));
        let cancelled = flag.clone();
        let (send, result) = mpsc::channel();
        match std::thread::Builder::new()
            .name("jwm-notes-knowledge".into())
            .spawn(move || {
                #[cfg(test)]
                let _cache_lease = cache_lease;
                let index = knowledge_index::Index::refresh(
                    &directory,
                    notebook.as_ref(),
                    &cache,
                    &id,
                    backlinks,
                    || cancelled.load(Ordering::Relaxed),
                );
                let _ = send.send(index);
                wake();
            }) {
            Ok(_) => {
                self.knowledge_active = Some(KnowledgeWorker {
                    request,
                    result,
                    cancelled: flag,
                })
            }
            Err(error) => self.status = format!("无法启动知识索引任务：{error}"),
        }
    }

    fn apply_knowledge(
        &mut self,
        request: KnowledgeRequest,
        index: knowledge_index::Index,
    ) -> Result<(), String> {
        if let Some(scope) = &self.notebook {
            scope.verify()?;
        }
        let current = self.document.as_ref().ok_or("当前笔记已关闭。")?;
        if self.dirty
            || current.file.path().as_ref() != Some(&request.source)
            || current.stamp != request.stamp
            || self.editor.revision != request.revision
            || self.search.text != request.query
            || self.document_version(current)? != request.stamp
        {
            return Err("知识索引请求已过期，当前编辑内容已保留，请重试。".into());
        }
        match request.action {
            KnowledgeAction::Copy { link, .. } => {
                if index.resolve(self.notebook.as_ref())? != request.source {
                    return Err("当前笔记的身份与索引不符。".into());
                }
                self.knowledge_clipboard = Some(link);
                self.status = "稳定链接已复制 · Ctrl+Enter 打开链接 · Ctrl+Shift+B 反向链接".into();
            }
            KnowledgeAction::Follow { id, block } => {
                let (document, text) = index.open(&id, self.notebook.as_ref())?;
                let target = block
                    .as_deref()
                    .map(|block| blocks::resolve(&text, block))
                    .transpose()?;
                self.adopt_document(document, text);
                if let Some(target) = target {
                    self.editor.select(target);
                }
                self.refresh_notebook();
                self.knowledge_focus = Some(false);
            }
            KnowledgeAction::Backlinks(id) => {
                index.resolve(self.notebook.as_ref())?;
                self.cancel_scan();
                self.search_active = None;
                self.pending_search = None;
                self.search = Editor::new(format!("[[id:{id}"));
                self.backlinks_target = Some(id.clone());
                self.advance_query();
                self.publish_rows(index.rows);
                self.row_versions = index.versions;
                self.row_scope = Some(index.root_identity);
                self.list_scroll = 0.;
                self.status = format!("{} 篇笔记链接到当前文档 · Ctrl+F 搜索", self.rows.len());
                self.knowledge_focus = Some(true);
            }
        }
        Ok(())
    }

    fn finish_knowledge(
        &mut self,
        request: KnowledgeRequest,
        result: Result<knowledge_index::Index, String>,
    ) -> Result<(), String> {
        let owns_backlinks = matches!(&request.action, KnowledgeAction::Backlinks(id)
            if self.backlinks_target.as_ref() == Some(id))
            && self.editor.revision == request.revision
            && self.search.text == request.query
            && self
                .document
                .as_ref()
                .and_then(|document| document.file.path())
                .as_ref()
                == Some(&request.source);
        let result = result.and_then(|index| self.apply_knowledge(request, index));
        if owns_backlinks && result.is_err() {
            self.publish_rows(Vec::new());
        }
        result
    }

    pub(crate) fn poll_knowledge(&mut self) -> bool {
        let Some(active) = &self.knowledge_active else {
            return false;
        };
        let result = match active.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err("知识索引任务意外结束。".into()),
        };
        let active = self.knowledge_active.take().expect("knowledge worker");
        if !active.cancelled.load(Ordering::Relaxed)
            && let Err(error) = self.finish_knowledge(active.request, result)
        {
            self.status = error;
        }
        self.start_knowledge();
        true
    }

    pub(crate) fn has_backlinks_identity(&self) -> bool {
        knowledge::document_id(&self.editor.text)
            .ok()
            .flatten()
            .is_some()
    }
    pub(crate) fn media_link(&self) -> Option<PathBuf> {
        if self.preview.format != Format::Markdown || self.document.is_none() {
            return None;
        }
        crate::notes_media::links::target(&self.editor.text, self.editor.cursor)
    }

    pub(crate) fn open_media_link(
        &self,
    ) -> Result<Option<crate::notes_media::MediaPreview>, String> {
        let Some(relative) = self.media_link() else {
            return Ok(None);
        };
        if let Some(scope) = &self.notebook {
            scope.verify()?;
        }
        let document = self
            .document
            .as_ref()
            .and_then(|d| d.file.path())
            .ok_or("没有打开的文件。")?;
        crate::notes_media::links::open(&document, &relative).map(Some)
    }

    pub(crate) fn has_followable_link(&self) -> bool {
        if self.excerpt_at_caret().is_some() || self.media_link().is_some() {
            return true;
        }
        if !self.managed {
            return false;
        }
        if knowledge::links(&self.editor.text)
            .iter()
            .any(|(range, _)| range.start <= self.editor.cursor && self.editor.cursor <= range.end)
        {
            return true;
        }
        self.document
            .as_ref()
            .and_then(|document| document.file.path())
            .is_some_and(|path| {
                let root = self
                    .history_scope
                    .as_ref()
                    .map(|(root, _)| root)
                    .unwrap_or(&self.directory);
                attachments::reference(root, &path, &self.editor.text, self.editor.cursor).is_some()
            })
    }

    pub(crate) fn template_directory(&self) -> PathBuf {
        glib::user_config_dir().join("jwm/notes/templates")
    }
    fn local_clock() -> Result<(String, String), String> {
        let now = glib::DateTime::now_local().map_err(|e| e.to_string())?;
        Ok((
            now.format("%Y-%m-%d").map_err(|e| e.to_string())?.into(),
            now.format("%H:%M").map_err(|e| e.to_string())?.into(),
        ))
    }
    fn adopt_created(
        &mut self,
        created: productivity::Created,
        cursor: Option<usize>,
    ) -> Result<(), String> {
        created.validate()?;
        let pinned = PathBuf::from(format!("/proc/self/fd/{}", created.file.as_raw_fd()));
        let (mut document, text) = TextFile::load(gio::File::for_path(pinned))?;
        if document.stamp != created.version {
            return Err("新笔记在载入期间改变。".into());
        }
        created.validate()?;
        document.file = gio::File::for_path(&created.path);
        self.adopt_document(document, text);
        if let Some(cursor) = cursor {
            self.editor.cursor = cursor.min(self.editor.text.len());
            self.editor.anchor = self.editor.cursor;
        }
        self.search = Editor::default();
        self.list_scroll = 0.;
        self.update_query();
        Ok(())
    }
    pub(crate) fn daily_note(&mut self) -> Result<(), String> {
        let (day, time) = Self::local_clock()?;
        self.daily_note_at(&day, &time, &self.template_directory())
    }
    fn daily_note_at(&mut self, day: &str, time: &str, templates: &Path) -> Result<(), String> {
        if !self.managed {
            return Err("请先打开笔记本。".into());
        }
        let notebook = self.open_notebook()?;
        let path = self.directory.join("Daily").join(format!("{day}.md"));
        if self
            .document
            .as_ref()
            .and_then(|document| document.file.path())
            .as_ref()
            == Some(&path)
        {
            let existing = notebook
                .existing_daily(day)?
                .ok_or("今日日记已被移走，当前内容已保留。")?;
            if self
                .document
                .as_ref()
                .is_none_or(|document| document.stamp != existing.version)
            {
                return Err("今日日记已被外部修改，当前编辑内容已保留。".into());
            }
            return Ok(());
        }
        self.persist().map_err(SaveError::message)?;
        if let Some(existing) = notebook.existing_daily(day)? {
            return self.adopt_created(existing, None);
        }
        let template = templates.join("daily.md");
        let bytes = match std::fs::symlink_metadata(&template) {
            Ok(_) => productivity::template(templates, &template)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                b"# {{date}}\n\n{{cursor}}".to_vec()
            }
            Err(error) => return Err(error.to_string()),
        };
        let expanded = productivity::expand(&bytes, day, time)?;
        let created = notebook.daily(day, expanded.bytes.as_bytes())?;
        let cursor = created.created.then_some(expanded.cursor);
        self.adopt_created(created, cursor)
    }
    pub(crate) fn create_from_template(&mut self, path: &Path) -> Result<(), String> {
        if !self.managed {
            return Err("请先打开笔记本。".into());
        }
        let (day, time) = Self::local_clock()?;
        self.create_from_template_at(&self.template_directory(), path, &day, &time)
    }
    fn create_from_template_at(
        &mut self,
        templates: &Path,
        path: &Path,
        day: &str,
        time: &str,
    ) -> Result<(), String> {
        let bytes = productivity::template(templates, path)?;
        self.create_template_draft(&bytes, day, time)
    }
    pub(crate) fn create_evidence_note(
        &mut self,
        template: EvidenceTemplate,
    ) -> Result<(), String> {
        if !self.managed {
            return Err("请先打开笔记本。".into());
        }
        let (day, time) = Self::local_clock()?;
        self.create_template_draft(template.markdown().as_bytes(), &day, &time)
    }
    fn create_template_draft(&mut self, bytes: &[u8], day: &str, time: &str) -> Result<(), String> {
        let expanded = productivity::expand(bytes, day, time)?;
        self.persist().map_err(SaveError::message)?;
        let notebook = self.open_notebook()?;
        let created = notebook.draft(false, expanded.bytes.as_bytes())?;
        self.adopt_created(created, Some(expanded.cursor))
    }
    pub(crate) fn capture_view(&mut self) -> Result<CaptureView, String> {
        if !self.managed {
            return Err("请先打开笔记本。".into());
        }
        self.cancel_attachment();
        self.cancel_knowledge();
        Ok(CaptureView {
            editor: Editor::default(),
            error: None,
            notebook: self.open_notebook()?,
        })
    }
    pub(crate) fn save_capture(&mut self, view: &CaptureView) -> Result<PathBuf, String> {
        if view.editor.text.trim().is_empty() {
            return Err("请输入快速记录内容。".into());
        }
        let bytes = encode_text(&view.editor.text, false, false)?;
        let created = view.notebook.draft(true, bytes.as_bytes())?;
        created.validate()?;
        jwm_content_recent::publish(
            created.path.clone(),
            jwm_content_recent::Kind::Note,
            created.version,
        );
        let path = created.path;
        self.refresh_notebook();
        self.status = "快速记录已保存，当前笔记和光标已保留。".into();
        Ok(path)
    }

    pub fn new_note(&mut self) -> Result<(), String> {
        // Save the predecessor before creating a file, but do not scan an
        // obsolete filter on success. A new filter must hide the previous
        // rows until its worker settles, even when they were painted.
        let saved = self.persist().map_err(SaveError::message)?;
        if let Err(error) = self.create_blank() {
            if saved {
                self.refresh_notebook();
            }
            return Err(error);
        }
        self.search = Editor::default();
        self.list_scroll = 0.;
        self.update_query();
        Ok(())
    }

    fn open_notebook(&self) -> Result<productivity::Notebook, String> {
        match &self.notebook {
            Some(scope) => productivity::Notebook::scoped(scope.clone()),
            None => productivity::Notebook::open(&self.directory),
        }
    }

    fn create_blank(&mut self) -> Result<(), String> {
        if let Some(scope) = &self.notebook {
            let notebook = productivity::Notebook::scoped(scope.clone())?;
            self.adopt_created(notebook.draft(false, b"")?, None)
        } else {
            let path = create_note(&self.directory)?;
            self.load(path)
        }
    }

    pub fn trash(&mut self) -> Result<(), String> {
        self.save()?;
        if let Some(doc) = &self.document {
            if let Some(scope) = &self.notebook {
                let path = doc.file.path().ok_or("没有打开的笔记。")?;
                Self::trash_scoped(scope, &path, doc.stamp, &glib::user_data_dir())?;
            } else {
                doc.file
                    .trash(gio::Cancellable::NONE)
                    .map_err(|e| e.to_string())?;
            }
        }
        self.document = None;
        self.refresh();
        if let Some((path, _)) = self.rows.first() {
            self.load(path.clone())?;
        } else {
            self.new_note()?;
        }
        Ok(())
    }

    fn trash_scoped(
        scope: &NotebookScope,
        path: &Path,
        version: FileVersion,
        data_home: &Path,
    ) -> Result<(), String> {
        use jwm_file_core::{
            Cancellation, DirectoryHandle, FileIdentity, FileKind, HomeTrashWriteError,
            HomeTrashWriteOutcome, RegularMoveSource, TrashLocation, trash_item_at,
        };
        use std::os::unix::fs::DirBuilderExt as _;
        let parent = scope.member_parent(path)?;
        let held =
            DirectoryHandle::open(&descriptor_path(&parent)).map_err(|error| error.to_string())?;
        let displayed_parent = path.parent().ok_or("找不到笔记所在目录。")?;
        let name = path.file_name().ok_or("笔记文件名无效。")?;
        let cancel = Cancellation::default();
        if Self::scoped_member_version(scope, path)? != version {
            return Err("笔记已被其他程序修改，请重新打开。".into());
        }
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(data_home)
            .map_err(|error| error.to_string())?;
        let data_home = std::fs::canonicalize(data_home).map_err(|error| error.to_string())?;
        let trash =
            TrashLocation::resolve_for_directory(&data_home, displayed_parent, &held, &cancel)
                .map_err(|error| error.to_string())?;
        let timestamp = glib::DateTime::now_local()
            .and_then(|now| now.format("%Y-%m-%dT%H:%M:%S"))
            .map_err(|error| error.to_string())?;
        if Self::scoped_member_version(scope, path)? != version {
            return Err("笔记已被其他程序修改，请重新打开。".into());
        }
        let (device, inode) = version.identity();
        let source = RegularMoveSource {
            parent: &held,
            displayed_parent,
            name,
            identity: FileIdentity { device, inode },
        };
        match trash_item_at(&trash, source, FileKind::Regular, &timestamp, &cancel) {
            Ok(HomeTrashWriteOutcome::Moved { .. }) => Ok(()),
            Ok(HomeTrashWriteOutcome::MovedUnverified { .. }) => {
                Err("无法确认移至回收站的结果，请检查回收站。".into())
            }
            Err(HomeTrashWriteError::Refused(error)) => Err(error.to_string()),
            Err(HomeTrashWriteError::SidecarMayRemain { cause, .. }) => {
                Err(format!("无法确认回收站记录是否已清除：{cause}"))
            }
        }
    }
}

impl Drop for Notes {
    fn drop(&mut self) {
        self.cancel_scan();
        self.cancel_knowledge();
        self.cancel_attachment();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ScopedNotebookFixture(PathBuf);

    impl ScopedNotebookFixture {
        fn new() -> Self {
            let path = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "jwm-scoped-notebook-{}",
                knowledge::new_id().unwrap()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for ScopedNotebookFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn registered_native_notes_save_preserves_the_files_binding() {
        let fixture = ScopedNotebookFixture::new();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "notes::tests::registered_native_save_child",
                "--ignored",
                "--nocapture",
            ])
            .env("XDG_DATA_HOME", &fixture.0)
            .env("JWM_REGISTERED_NOTES_TEST", &fixture.0)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout)
                .contains("registered native Notes save verified")
        );
    }

    #[test]
    #[ignore = "invoked in an isolated XDG profile by registered_native_notes_save_preserves_the_files_binding"]
    fn registered_native_save_child() {
        let data = PathBuf::from(
            std::env::var_os("JWM_REGISTERED_NOTES_TEST").expect("isolated test child"),
        );
        assert_eq!(
            std::env::var_os("XDG_DATA_HOME").as_deref(),
            Some(data.as_os_str())
        );
        let root = data.join("notebook");
        std::fs::create_dir(&root).unwrap();
        let path = root.join("note.md");
        let original =
            "\u{feff}# Note\r\n<!-- jwm-document-id: 0123456789abcdef0123456789abcdef -->\r\n";
        std::fs::write(&path, original).unwrap();
        let cancel = jwm_file_core::Cancellation::default();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Review").unwrap();
        text_workspace::attach_root(&mut store, space, &root).unwrap();
        let opened =
            text_workspace::register_text(&mut store, space, &root, Path::new("note.md"), &cancel)
                .unwrap();
        let handoff = text_workspace::prepare_notes_launch(&store, &opened, &cancel).unwrap();
        let mut notes = Notes::new_scoped(
            NotebookScope::open(&root).unwrap(),
            Some(path.clone()),
            Some(handoff.verification.file),
        )
        .unwrap();
        notes
            .bind_registered_route(handoff.registered_route)
            .unwrap();
        for suffix in ["First\n", "Second\n"] {
            let end = notes.editor.text.len();
            notes.editor.select(end..end);
            notes.editor.insert(suffix);
            notes.edited();
            notes.persist().unwrap();
            let saved = std::fs::read_to_string(&path).unwrap();
            assert!(saved.starts_with("\u{feff}"));
            assert!(saved.ends_with(&suffix.replace('\n', "\r\n")));
            assert_eq!(
                text_workspace::open_text(&mut store, space, opened.document_id(), &cancel)
                    .unwrap()
                    .text(),
                saved
            );
            // Loading another member must not lend it this registered route.
            // Returning to the original path must retain the verified binding.
            let other = root.join("other.md");
            if !other.exists() {
                std::fs::write(&other, "# Other\n").unwrap();
            }
            notes.load(other.clone()).unwrap();
            assert!(!notes.registered_routes.contains_key(&other));
            notes.load(path.clone()).unwrap();
        }
        assert_eq!(notes.history_view().unwrap().versions.len(), 2);
        let saved = std::fs::read(&path).unwrap();
        let replacement = root.join("replace.md");
        std::fs::write(&replacement, &saved).unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        notes.editor.insert("not saved");
        notes.edited();
        assert!(matches!(notes.persist(), Err(SaveError::Conflict)));
        assert!(notes.dirty);
        assert_eq!(std::fs::read(&path).unwrap(), saved);
        assert!(
            text_workspace::open_text(&mut store, space, opened.document_id(), &cancel).is_err()
        );
        println!("registered native Notes save verified");
    }

    #[test]
    fn scoped_notebook_reuses_managed_saves_history_and_stable_links() {
        use std::os::unix::ffi::OsStringExt as _;
        let fixture = ScopedNotebookFixture::new();
        let root = fixture.0.join("research");
        let nested = root.join("archive");
        std::fs::create_dir_all(&nested).unwrap();
        let raw = std::ffi::OsString::from_vec(b"\xff.md".to_vec());
        let path = nested.join(&raw);
        let original = "\u{feff}# Evidence\r\n\r\nA cited paragraph\r\n";
        std::fs::write(&path, original).unwrap();
        let scope = NotebookScope::open(&root).unwrap();
        let expected = Notes::scoped_member_version(&scope, &path)
            .unwrap()
            .cache_key_bytes();
        let mut notes = Notes::new_scoped(
            scope,
            Some(PathBuf::from("archive").join(raw)),
            Some(expected),
        )
        .unwrap();
        assert!(notes.managed);
        assert_eq!(notes.document.as_ref().unwrap().file.path().unwrap(), path);
        assert_eq!(notes.rows[0].0, path);
        notes.editor.cursor = notes.editor.text.find("cited").unwrap();
        assert!(notes.copy_block_link().unwrap().contains('#'));
        let stored = std::fs::read_to_string(&path).unwrap();
        assert!(stored.starts_with("\u{feff}# Evidence\r\n"));
        assert!(stored.contains("jwm-block-id:"));
        assert_eq!(notes.history_view().unwrap().versions.len(), 1);
        let standalone = Notes::new(Some(path)).unwrap();
        assert!(!standalone.managed);
        assert!(standalone.rows.is_empty());
        assert!(standalone.knowledge_scope().is_err());
    }

    #[test]
    fn scoped_notebook_rejects_escape_symlinks_stale_launch_and_replaced_root() {
        use std::os::unix::fs::symlink;
        let fixture = ScopedNotebookFixture::new();
        let root = fixture.0.join("research");
        std::fs::create_dir(&root).unwrap();
        let path = root.join("note.md");
        let outside = fixture.0.join("outside.md");
        std::fs::write(&path, "original").unwrap();
        std::fs::write(&outside, "outside").unwrap();
        symlink(&path, root.join("alias.md")).unwrap();
        symlink(&root, fixture.0.join("alias-root")).unwrap();
        symlink(&fixture.0, root.join("alias-dir")).unwrap();
        let scope = NotebookScope::open(&root).unwrap();
        assert!(NotebookScope::open(&fixture.0.join("alias-root")).is_err());
        for invalid in [
            "../outside.md",
            "alias.md",
            "alias-dir/outside.md",
            outside.to_str().unwrap(),
        ] {
            assert!(Notes::new_scoped(scope.clone(), Some(invalid.into()), None).is_err());
        }
        let expected = Notes::scoped_member_version(&scope, &path)
            .unwrap()
            .cache_key_bytes();
        std::fs::write(&path, "newer version").unwrap();
        assert!(Notes::new_scoped(scope.clone(), Some(path.clone()), Some(expected)).is_err());
        let mut notes = Notes::new_scoped(scope, Some(path.clone()), None).unwrap();
        notes.editor.select_all();
        notes.editor.insert("unsaved draft");
        notes.edited();
        let original_root = fixture.0.join("moved-notebook");
        std::fs::rename(&root, &original_root).unwrap();
        std::fs::create_dir(&root).unwrap();
        std::fs::write(&path, "replacement").unwrap();
        assert!(matches!(
            notes.save_with_refresh(),
            Err(SaveError::Conflict)
        ));
        assert!(notes.keep_conflict_copy(|_| false).is_err());
        assert!(notes.new_note().is_err());
        assert!(notes.trash().is_err());
        notes.refresh();
        assert!(notes.rows.is_empty());
        assert!(notes.dirty);
        assert_eq!(notes.editor.text, "unsaved draft");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "replacement");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        assert_eq!(
            std::fs::read_to_string(original_root.join("note.md")).unwrap(),
            "newer version"
        );
    }

    #[test]
    fn scoped_trash_records_the_real_notebook_path() {
        use std::os::unix::fs::DirBuilderExt as _;
        let fixture = ScopedNotebookFixture::new();
        let root = fixture.0.join("notes");
        let data = fixture.0.join("data");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let path = root.join("safe.md");
        std::fs::write(&path, "keep me in Trash").unwrap();
        let scope = NotebookScope::open(&root).unwrap();
        let version = Notes::scoped_member_version(&scope, &path).unwrap();
        Notes::trash_scoped(&scope, &path, version, &data).unwrap();
        assert!(!path.exists());
        let mut files = std::fs::read_dir(data.join("Trash/files")).unwrap();
        let payload = files.next().unwrap().unwrap();
        assert!(files.next().is_none());
        assert_eq!(
            std::fs::read_to_string(payload.path()).unwrap(),
            "keep me in Trash"
        );
        let mut sidecar = payload.file_name();
        sidecar.push(".trashinfo");
        let bytes = std::fs::read(data.join("Trash/info").join(sidecar)).unwrap();
        let info = jwm_file_core::parse_home_trash_info(&bytes, &data).unwrap();
        assert_eq!(info.original, path);
    }

    #[test]
    fn saved_note_sync_rejects_replacement_and_failed_sync_allows_retry() {
        let dir = std::env::temp_dir().join(format!("jwm-note-sync-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("note.md");
        std::fs::write(&path, "original").unwrap();
        let (mut document, _) = TextFile::load(gio::File::for_path(&path)).unwrap();
        assert!(
            document
                .save_with_sync("published", |path, version, bytes| {
                    assert_eq!(bytes, b"published");
                    assert_eq!(FileVersion::from(&path.metadata().unwrap()), version);
                    Err(SaveError::Other("injected sync failure".into()))
                })
                .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"published");
        let start = Instant::now();
        document.save("retry").unwrap();
        eprintln!("durable small-note retry {:?}", start.elapsed());
        assert_eq!(std::fs::read(&path).unwrap(), b"retry");
        assert_eq!(std::fs::read(dir.join("note.md~")).unwrap(), b"published");
        let version = document.stamp;
        let replacement = dir.join("replacement");
        std::fs::write(&replacement, "retry").unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert!(sync_saved_note(&path, version, b"retry").is_err());
        assert!(document.save("must preserve external").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"retry");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stable_block_links_follow_edits_and_rename_without_adopting_ambiguous_target() {
        let dir = std::env::temp_dir().join(format!("jwm-block-flow-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let target = dir.join("target.md");
        let source = dir.join("source.md");
        std::fs::write(&target, "# Target\n\nNeedle paragraph\n").unwrap();
        std::fs::write(&source, "Source\n").unwrap();
        let mut notes = Notes::new(Some(target.clone())).unwrap();
        notes.directory = dir.clone();
        notes.managed = true;
        notes.editor.cursor = notes.editor.text.find("Needle").unwrap() + 3;
        notes.editor.anchor = notes.editor.cursor - 2;
        let link = notes.copy_block_link().unwrap();
        assert!(link.contains('#'));
        assert_eq!(&notes.editor.text[notes.editor.selection()], "ee");
        assert_eq!(notes.copy_block_link().unwrap(), link);
        notes.editor.cursor = notes.editor.text.len();
        notes.editor.anchor = notes.editor.cursor;
        notes.editor.insert(&format!("\n\nSelf {link}"));
        notes.edited();
        notes.follow_knowledge_link().unwrap();
        assert_eq!(
            notes.document.as_ref().unwrap().file.path().unwrap(),
            target
        );
        assert_eq!(
            notes.editor.text[notes.editor.selection()].trim(),
            "Needle paragraph"
        );
        notes.open_result(source.clone()).unwrap();
        notes.editor.insert(&link);
        notes.edited();
        notes.persist().unwrap();
        let moved = dir.join("renamed.md");
        let saved = std::fs::read_to_string(&target).unwrap();
        std::fs::rename(&target, &moved).unwrap();
        std::fs::write(
            &moved,
            format!(
                "Before\n\n{}",
                saved.replace("Needle paragraph", "Needle edited paragraph")
            ),
        )
        .unwrap();
        notes.editor.cursor = 5;
        notes.follow_knowledge_link().unwrap();
        assert_eq!(notes.document.as_ref().unwrap().file.path().unwrap(), moved);
        assert_eq!(
            notes.editor.text[notes.editor.selection()].trim(),
            "Needle edited paragraph"
        );
        notes.open_result(source.clone()).unwrap();
        let duplicate = std::fs::read_to_string(&moved).unwrap();
        let start = duplicate.find("<!-- jwm-block-id:").unwrap();
        let end = duplicate[start..].find(" -->").unwrap() + start + 4;
        std::fs::write(
            &moved,
            format!("{duplicate}\n{}\nDuplicate\n", &duplicate[start..end]),
        )
        .unwrap();
        notes.editor.cursor = 5;
        assert!(notes.follow_knowledge_link().is_err());
        assert_eq!(
            notes.document.as_ref().unwrap().file.path().unwrap(),
            source
        );
        std::fs::write(&source, "external replacement").unwrap();
        assert!(notes.copy_block_link().is_err());
        assert_eq!(
            std::fs::read_to_string(&source).unwrap(),
            "external replacement"
        );
        assert!(notes.dirty);
        assert!(notes.knowledge_clipboard.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stable_links_survive_save_move_and_restart_with_backlinks_and_collision_rejection() {
        let dir = std::env::temp_dir().join(format!("jwm-knowledge-flow-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let target = dir.join("target.md");
        let source = dir.join("source.txt");
        std::fs::write(&target, "Target\n原始内容\r\n").unwrap();
        std::fs::write(&source, "Source\n").unwrap();
        let mut notes = Notes::new(Some(target.clone())).unwrap();
        notes.directory = dir.clone();
        notes.managed = true;
        let link = notes.copy_knowledge_link().unwrap();
        let saved = std::fs::read_to_string(&target).unwrap();
        assert!(saved.starts_with("Target\n原始内容\r\n"));
        assert_eq!(notes.copy_knowledge_link().unwrap(), link);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), saved);
        notes.open_result(source.clone()).unwrap();
        notes.editor.cursor = notes.editor.text.len();
        notes.editor.anchor = notes.editor.cursor;
        notes.editor.insert(&link);
        notes.edited();
        notes.save().unwrap();
        drop(notes);
        let nested = dir.join("folder");
        std::fs::create_dir(&nested).unwrap();
        let moved = nested.join("renamed.markdown");
        std::fs::rename(&target, &moved).unwrap();
        let mut restarted = Notes::new(Some(source.clone())).unwrap();
        restarted.directory = dir.clone();
        restarted.managed = true;
        restarted.editor.cursor = restarted.editor.text.len();
        restarted.follow_knowledge_link().unwrap();
        assert_eq!(
            restarted.document.as_ref().unwrap().file.path().unwrap(),
            moved
        );
        restarted.show_backlinks().unwrap();
        assert_eq!(restarted.rows, vec![(source.clone(), "Source".into())]);
        std::fs::write(
            dir.join("code-example.md"),
            format!("```markdown\n{link}\n```\n"),
        )
        .unwrap();
        restarted.refresh_notebook();
        assert_eq!(restarted.rows, vec![(source.clone(), "Source".into())]);
        assert!(!dir.join(".jwm-knowledge-index.json").exists());
        let id = knowledge::document_id(&saved).unwrap().unwrap();
        let cache = restarted.knowledge_cache_directory();
        let refresh = || knowledge_index::Index::refresh(&dir, None, &cache, &id, true, || false);
        std::fs::copy(&moved, dir.join("duplicate.md")).unwrap();
        assert!(refresh().err().unwrap().contains("重复"));
        std::fs::remove_file(dir.join("duplicate.md")).unwrap();
        std::os::unix::fs::symlink(&moved, dir.join("ignored.md")).unwrap();
        refresh().unwrap();
        std::fs::write(
            dir.join("malformed.md"),
            "<!-- jwm-document-id: invalid -->",
        )
        .unwrap();
        assert!(refresh().is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn late_background_knowledge_results_preserve_unsaved_edits() {
        let dir = std::env::temp_dir().join(format!("jwm-knowledge-late-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let target = dir.join("target.md");
        let source = dir.join("source.md");
        std::fs::write(&target, "Target").unwrap();
        let mut notes = Notes::new(Some(target)).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        let link = notes.copy_knowledge_link().unwrap();
        std::fs::write(&source, format!("Source\n{link}")).unwrap();
        notes.open_result(source.clone()).unwrap();
        let (send, ready) = mpsc::channel();
        notes.set_search_wake(Arc::new(move || {
            let _ = send.send(());
        }));
        notes.editor.cursor = notes.editor.text.len();
        notes.follow_knowledge_link().unwrap();
        assert!(notes.knowledge_active.is_some());
        notes.editor.insert(" new unsaved content");
        notes.edited();
        ready
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        assert!(notes.poll_knowledge());
        assert!(notes.dirty && notes.editor.text.ends_with("new unsaved content"));
        assert_eq!(
            notes.document.as_ref().unwrap().file.path().unwrap(),
            source
        );
        assert!(notes.knowledge_clipboard.is_none() && notes.knowledge_focus.is_none());
        drop(notes);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn managed_knowledge_worker_resolves_ten_thousand_notes_and_refuses_distant_duplicate() {
        use std::time::Duration;

        fn finish(notes: &mut Notes, ready: &Receiver<()>) {
            let deadline = Instant::now() + Duration::from_secs(30);
            while notes.knowledge_active.is_some() {
                ready
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap();
                notes.poll_knowledge();
            }
        }

        let fixture = ScopedNotebookFixture::new();
        let root = fixture.0.join("research");
        std::fs::create_dir(&root).unwrap();
        let id = "0123456789abcdef0123456789abcdef";
        let wiki = knowledge::link(id, None, "Research target");
        for folder in 0..200 {
            let path = root.join(format!("folder-{folder:03}"));
            std::fs::create_dir(&path).unwrap();
            for entry in 0..50 {
                let path = path.join(format!("entry-{entry:02}.md"));
                std::fs::write(path, "# Background note\n").unwrap();
            }
        }
        let target = root.join("folder-000/entry-00.md");
        let source = root.join("folder-199/entry-49.md");
        std::fs::write(&target, knowledge::with_identity("Research target", id)).unwrap();
        std::fs::write(&source, format!("Research source\n\n{wiki}")).unwrap();
        let scope = NotebookScope::open(&root).unwrap();
        let mut notes = Notes::new_scoped(scope, Some(source.clone()), None).unwrap();
        let (send, ready) = mpsc::channel();
        notes.set_search_wake(Arc::new(move || {
            let _ = send.send(());
        }));
        notes.editor.cursor = notes.editor.text.find("[[id:").unwrap();
        notes.editor.anchor = notes.editor.cursor;
        notes.follow_knowledge_link().unwrap();
        assert!(notes.knowledge_active.is_some());
        finish(&mut notes, &ready);
        assert_eq!(
            notes.document.as_ref().unwrap().file.path().unwrap(),
            target
        );

        notes.show_backlinks().unwrap();
        finish(&mut notes, &ready);
        assert_eq!(notes.rows, vec![(source.clone(), "Research source".into())]);
        assert!(notes.row_versions.contains_key(&source));

        let last = root.join("folder-200");
        std::fs::create_dir(&last).unwrap();
        let duplicate = last.join("distant-clone.md");
        std::fs::copy(&target, &duplicate).unwrap();
        notes.show_backlinks().unwrap();
        finish(&mut notes, &ready);
        assert!(notes.status.contains("重复"), "{}", notes.status);
        assert!(notes.rows.is_empty());
        assert_eq!(
            notes.document.as_ref().unwrap().file.path().unwrap(),
            target
        );

        std::fs::remove_file(duplicate).unwrap();
        std::fs::remove_file(&source).unwrap();
        notes.show_backlinks().unwrap();
        finish(&mut notes, &ready);
        assert!(notes.rows.is_empty());
        assert!(notes.status.starts_with("0 篇"), "{}", notes.status);
    }

    #[test]
    fn daily_template_and_capture_keep_distinct_drafts_and_current_cursor() {
        let dir = std::env::temp_dir().join(format!("jwm-notes-create-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let current = dir.join("current.md");
        std::fs::write(&current, "Current").unwrap();
        let templates = dir.join("configured");
        std::fs::create_dir(&templates).unwrap();
        let template = templates.join("Meeting.md");
        std::fs::write(&template, "Template {{date}}\n{{cursor}}tail").unwrap();
        let mut notes = Notes::new(Some(current.clone())).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        notes.refresh();
        notes
            .daily_note_at("2026-12-02", "09:14", &templates)
            .unwrap();
        let daily = notes.document.as_ref().unwrap().file.path().unwrap();
        notes.editor.insert("Draft ");
        notes.edited();
        let text = notes.editor.text.clone();
        let cursor = notes.editor.cursor;
        let revision = notes.editor.revision;
        notes
            .daily_note_at("2026-12-02", "09:14", &templates)
            .unwrap();
        assert_eq!(notes.editor.text, text);
        assert_eq!(notes.editor.cursor, cursor);
        assert_eq!(notes.editor.revision, revision);
        assert!(notes.dirty);
        notes
            .create_from_template_at(&templates, &template, "2026-12-02", "09:14")
            .unwrap();
        let first = notes.document.as_ref().unwrap().file.path().unwrap();
        assert_eq!(notes.editor.cursor, "Template 2026-12-02\n".len());
        notes
            .create_from_template_at(&templates, &template, "2026-12-02", "09:14")
            .unwrap();
        let second = notes.document.as_ref().unwrap().file.path().unwrap();
        assert_ne!(first, second);
        assert_ne!(first, daily);
        assert!(first.is_file());
        notes.editor.insert("User draft ");
        notes.edited();
        let text = notes.editor.text.clone();
        let cursor = notes.editor.cursor;
        let revision = notes.editor.revision;
        let mut capture = notes.capture_view().unwrap();
        capture.editor.insert("Captured independently");
        let path = notes.save_capture(&capture).unwrap();
        let again = notes.save_capture(&capture).unwrap();
        assert_ne!(path, again);
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            "Captured independently"
        );
        assert_eq!(notes.editor.text, text);
        assert_eq!(notes.editor.cursor, cursor);
        assert_eq!(notes.editor.revision, revision);
        assert!(notes.dirty);
        let replacement = dir.join("replacement");
        std::fs::write(&replacement, "External current").unwrap();
        std::fs::rename(replacement, &second).unwrap();
        assert!(
            notes
                .daily_note_at("2026-12-03", "10:00", &templates)
                .is_err()
        );
        assert!(!dir.join("Daily/2026-12-03.md").exists());
        assert_eq!(notes.editor.text, text);
        assert_eq!(std::fs::read_to_string(second).unwrap(), "External current");
        assert_eq!(
            std::fs::read_to_string(template).unwrap(),
            "Template {{date}}\n{{cursor}}tail"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn built_in_evidence_templates_create_independent_drafts_at_the_question() {
        let dir = std::env::temp_dir().join(format!(
            "jwm-notes-evidence-{}",
            knowledge::new_id().unwrap()
        ));
        std::fs::create_dir(&dir).unwrap();
        let current = dir.join("current.md");
        std::fs::write(&current, "# Existing record\n").unwrap();
        let mut notes = Notes::new(Some(current.clone())).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        notes.refresh();

        notes
            .create_evidence_note(EvidenceTemplate::Research)
            .unwrap();
        let research = notes.document.as_ref().unwrap().file.path().unwrap();
        assert_eq!(
            &notes.editor.text[..notes.editor.cursor],
            "# 研究记录\n\n## 研究问题\n\n"
        );
        assert!(notes.editor.text.contains("## 来源摘录"));
        assert!(notes.editor.text.contains("### 实验视频"));
        notes.editor.insert("接触约束");
        notes.edited();
        notes
            .create_evidence_note(EvidenceTemplate::Engineering)
            .unwrap();
        let engineering = notes.document.as_ref().unwrap().file.path().unwrap();
        assert_ne!(research, engineering);
        assert_eq!(
            &notes.editor.text[..notes.editor.cursor],
            "# 工程验证记录\n\n## 现象或主张\n\n"
        );
        assert!(notes.editor.text.contains("### 隔离 CI 验证"));
        assert!(notes.editor.text.contains("### 真实桌面验证"));
        assert!(notes.editor.text.contains("## 待验证项"));
        assert!(
            std::fs::read_to_string(research)
                .unwrap()
                .contains("接触约束")
        );
        assert_eq!(
            std::fs::read_to_string(current).unwrap(),
            "# Existing record\n"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn video_citation_reply_uses_only_the_original_draft_and_caret() {
        let dir = std::env::temp_dir().join(format!("jwm-video-draft-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let note = dir.join("note.md");
        std::fs::write(&note, "笔记").unwrap();
        let mut notes = Notes::new(Some(note.clone())).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        let insertion =
            jwm_markdown::references::excerpt_reference("abcdabcdabcdabcdabcdabcdabcdabcd")
                .unwrap();
        let (wake, ready) = mpsc::channel();
        notes.set_search_wake(Arc::new(move || {
            let _ = wake.send(());
        }));
        let queue = |notes: &mut Notes| {
            let target = notes.attachment_target().unwrap();
            let insertion = insertion.clone();
            notes
                .start_attachment(target, move |_| {
                    Ok(AttachmentResult::VideoCitation(insertion))
                })
                .unwrap();
            notes.attachment_active.as_mut().unwrap().citation_capture = true;
            ready
                .recv_timeout(std::time::Duration::from_secs(3))
                .unwrap();
        };
        queue(&mut notes);
        notes.editor.cursor = "笔".len();
        notes.editor.anchor = notes.editor.cursor;
        assert!(notes.poll_attachment());
        assert_eq!(notes.editor.text, "笔记");
        notes.editor.insert("草");
        notes.edited();
        queue(&mut notes);
        assert!(notes.persist().unwrap());
        assert!(notes.poll_attachment());
        assert_eq!(notes.editor.text, format!("笔草{insertion}记"));
        assert!(notes.dirty);
        assert_eq!(std::fs::read_to_string(&note).unwrap(), "笔草记");
        assert!(!notes.poll_attachment());
        notes.save().unwrap();
        assert_eq!(
            std::fs::read_to_string(&note).unwrap(),
            format!("笔草{insertion}记")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn picture_citation_reply_uses_only_the_original_draft_and_caret() {
        let dir = std::env::temp_dir().join(format!("jwm-picture-draft-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let note = dir.join("note.md");
        std::fs::write(&note, "笔记").unwrap();
        let mut notes = Notes::new(Some(note.clone())).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        let insertion =
            jwm_markdown::references::excerpt_reference("abcdabcdabcdabcdabcdabcdabcdabcd")
                .unwrap();
        let (wake, ready) = mpsc::channel();
        notes.set_search_wake(Arc::new(move || {
            let _ = wake.send(());
        }));
        let queue = |notes: &mut Notes| {
            let target = notes.attachment_target().unwrap();
            let insertion = insertion.clone();
            notes
                .start_attachment(target, move |_| {
                    Ok(AttachmentResult::PictureCitation(insertion))
                })
                .unwrap();
            notes.attachment_active.as_mut().unwrap().citation_capture = true;
            ready
                .recv_timeout(std::time::Duration::from_secs(3))
                .unwrap();
        };
        queue(&mut notes);
        notes.editor.cursor = "笔".len();
        notes.editor.anchor = notes.editor.cursor;
        assert!(notes.poll_attachment());
        assert_eq!(notes.editor.text, "笔记");
        notes.editor.insert("草");
        notes.edited();
        queue(&mut notes);
        assert!(notes.persist().unwrap());
        assert!(notes.poll_attachment());
        assert_eq!(notes.editor.text, format!("笔草{insertion}记"));
        assert!(notes.dirty);
        assert_eq!(std::fs::read_to_string(&note).unwrap(), "笔草记");
        assert!(!notes.poll_attachment());
        notes.save().unwrap();
        assert_eq!(
            std::fs::read_to_string(&note).unwrap(),
            format!("笔草{insertion}记")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn late_attachment_completion_cannot_insert_into_a_changed_note() {
        let dir = std::env::temp_dir().join(format!("jwm-attach-late-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let note = dir.join("note.md");
        let input = dir.join("source.txt");
        std::fs::write(&note, "Notebook").unwrap();
        std::fs::write(&input, "Owned").unwrap();
        let mut notes = Notes::new(Some(note.clone())).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        notes.refresh();
        let (send, ready) = mpsc::channel();
        notes.set_search_wake(Arc::new(move || {
            let _ = send.send(());
        }));
        notes.attach_file(&input).unwrap();
        assert!(notes.attachment_active.is_some());
        notes.editor.insert("User edit ");
        notes.edited();
        ready
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        assert!(notes.poll_attachment());
        assert_eq!(notes.editor.text, "User edit Notebook");
        assert!(notes.dirty);
        assert!(!notes.editor.text.contains(".jwm-attachments/"));
        assert_eq!(std::fs::read_to_string(note).unwrap(), "Notebook");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn managed_attachment_import_saves_standard_link_and_reopens_owned_bytes() {
        let dir = std::env::temp_dir().join(format!("jwm-notes-attach-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("note.md");
        std::fs::write(&path, "Notebook\n").unwrap();
        let source = dir.join("source.txt");
        std::fs::write(&source, "Attachment visible").unwrap();
        let mut notes = Notes::new(Some(path.clone())).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        notes.refresh();
        notes.editor.cursor = notes.editor.text.len();
        notes.editor.anchor = notes.editor.cursor;
        notes.attach_file(&source).unwrap();
        assert!(!notes.dirty);
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("](<.jwm-attachments/")
        );
        assert_eq!(
            notes.attachment_preview().unwrap().unwrap().body,
            "Attachment visible"
        );
        let before = notes.editor.text.clone();
        let replacement = dir.join("replacement");
        std::fs::write(&replacement, "External note").unwrap();
        std::fs::rename(replacement, &path).unwrap();
        assert!(notes.attach_file(&source).is_err());
        assert_eq!(notes.editor.text, before);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "External note");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn empty_history_view_observes_newly_imported_legacy_backup() {
        let dir =
            std::env::temp_dir().join(format!("jwm-history-first-view-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("note.txt");
        let backup = dir.join("note.txt~");
        std::fs::write(&path, b"Current").unwrap();
        let mut notes = Notes::new(Some(path.clone())).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        notes.refresh();
        let scans = history::scan_count();
        assert!(notes.history_view().unwrap().versions.is_empty());
        assert_eq!(history::scan_count() - scans, 2);
        std::fs::write(&backup, b"Legacy predecessor").unwrap();
        let view = notes.history_view().unwrap();
        assert_eq!(view.versions.len(), 1);
        assert!(matches!(view.versions[0].reason, history::Reason::Legacy));
        assert_eq!(
            view.payload.as_deref(),
            Some(b"Legacy predecessor".as_slice())
        );
        assert_eq!(std::fs::read(path).unwrap(), b"Current");
        assert_eq!(std::fs::read(backup).unwrap(), b"Legacy predecessor");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn nonempty_history_view_reuses_one_locked_scan_and_preserves_legacy_backup() {
        let dir = std::env::temp_dir().join(format!("jwm-history-reuse-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("note.txt");
        let original = b"\xef\xbb\xbfOriginal\r\n";
        std::fs::write(&path, original).unwrap();
        let mut notes = Notes::new(Some(path.clone())).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        notes.refresh();
        notes.editor.select_all();
        notes.editor.insert("Changed\n");
        notes.edited();
        notes.save().unwrap();
        let current = std::fs::read(&path).unwrap();
        let legacy = dir.join("note.txt~");
        std::fs::write(
            &legacy,
            b"Legacy should not be imported after history exists",
        )
        .unwrap();
        let scans = history::scan_count();
        let view = notes.history_view().unwrap();
        assert_eq!(history::scan_count() - scans, 1);
        assert_eq!(view.versions.len(), 1);
        assert_eq!(view.payload.as_deref(), Some(original.as_slice()));
        assert_eq!(std::fs::read(&path).unwrap(), current);
        assert_eq!(
            std::fs::read(&legacy).unwrap(),
            b"Legacy should not be imported after history exists"
        );
        notes.restore_history(&view, 0).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), original);
        let scans = history::scan_count();
        let view = notes.history_view().unwrap();
        assert_eq!(history::scan_count() - scans, 1);
        assert_eq!(view.payload.as_deref(), Some(current.as_slice()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn managed_history_restores_exact_encoding_backs_up_current_and_imports_old_backup() {
        let dir =
            std::env::temp_dir().join(format!("jwm-history-roundtrip-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("old-note.txt");
        std::fs::write(&path, "\u{feff}Alpha\r\nOne\r\n").unwrap();
        std::fs::write(dir.join("old-note.txt~"), "Legacy predecessor").unwrap();
        let mut notes = Notes::new(Some(path.clone())).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        notes.refresh();
        for text in ["Beta\nTwo\n", "Gamma\nThree\n"] {
            notes.editor.select_all();
            notes.editor.insert(text);
            notes.edited();
            notes.save().unwrap();
        }
        let mut view = notes.history_view().unwrap();
        assert!(
            view.versions
                .iter()
                .any(|version| matches!(version.reason, history::Reason::Legacy))
        );
        let index = (0..view.versions.len())
            .find(|index| {
                view.select(*index).unwrap();
                view.preview.starts_with("Alpha")
            })
            .unwrap();
        notes.restore_history(&view, index).unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            "\u{feff}Alpha\r\nOne\r\n".as_bytes()
        );
        let mut view = notes.history_view().unwrap();
        assert!(view.preview.starts_with("Gamma"));
        assert!(matches!(view.versions[0].reason, history::Reason::Restore));
        notes.restore_history(&view, 0).unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            "\u{feff}Gamma\r\nThree\r\n".as_bytes()
        );
        view = notes.history_view().unwrap();
        let replacement = dir.join("replacement");
        std::fs::write(&replacement, "External replacement").unwrap();
        std::fs::rename(replacement, &path).unwrap();
        assert!(matches!(
            notes.restore_history(&view, 0),
            Err(SaveError::Conflict)
        ));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "External replacement"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unsafe_history_directory_blocks_restore_before_editor_or_source_changes() {
        let dir =
            std::env::temp_dir().join(format!("jwm-history-directory-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("note.md");
        std::fs::write(&path, "Before").unwrap();
        let mut notes = Notes::new(Some(path.clone())).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        notes.refresh();
        notes.editor.select_all();
        notes.editor.insert("Current");
        notes.edited();
        notes.save().unwrap();
        let view = notes.history_view().unwrap();
        let outside = dir.with_extension("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::rename(dir.join(".jwm-history"), dir.join("saved-history")).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join(".jwm-history")).unwrap();
        assert!(notes.restore_history(&view, 0).is_err());
        assert_eq!(notes.editor.text, "Current");
        assert!(!notes.dirty);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "Current");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir(outside).unwrap();
    }

    #[test]
    fn id_history_follows_rename_and_restore_keeps_current_wiki_identity() {
        let dir = std::env::temp_dir().join(format!("jwm-history-id-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("note.md");
        std::fs::write(&path, "Before identity").unwrap();
        let mut notes = Notes::new(Some(path.clone())).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        notes.refresh();
        let link = notes.copy_knowledge_link().unwrap();
        let id = knowledge::document_id(&notes.editor.text).unwrap().unwrap();
        notes.editor.cursor = 0;
        notes.editor.anchor = 0;
        notes.editor.insert("Updated ");
        notes.edited();
        notes.save().unwrap();
        drop(notes);
        let moved = dir.join("renamed.md");
        std::fs::rename(&path, &moved).unwrap();
        let mut notes = Notes::new(Some(moved.clone())).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        notes.refresh();
        let mut view = notes.history_view().unwrap();
        let index = (0..view.versions.len())
            .find(|index| {
                view.select(*index).unwrap();
                view.preview == "Before identity"
            })
            .unwrap();
        notes.restore_history(&view, index).unwrap();
        assert_eq!(
            knowledge::document_id(&notes.editor.text)
                .unwrap()
                .as_deref(),
            Some(id.as_str())
        );
        assert_eq!(notes.copy_knowledge_link().unwrap(), link);
        assert!(notes.editor.text.starts_with("Before identity"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn same_query_refresh_invalidates_prior_result_generation() {
        let dir =
            std::env::temp_dir().join(format!("jwm-note-search-generation-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let current = dir.join("current.md");
        std::fs::write(&current, "Current needle").unwrap();
        let mut notes = Notes::new(Some(current)).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        notes.search.text = "needle".into();
        notes.refresh();
        let generation = notes.current_rows().unwrap();
        notes.refresh();
        assert_ne!(notes.current_rows(), Some(generation));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn indexed_activation_rejects_replaced_and_symlink_targets_and_keeps_saved_source() {
        let dir =
            std::env::temp_dir().join(format!("jwm-note-index-identity-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let current = dir.join("current.md");
        let target = dir.join("target.md");
        std::fs::write(&current, "Current").unwrap();
        std::fs::write(&target, "Target needle").unwrap();
        let mut notes = Notes::new(Some(current.clone())).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        notes.search.text = "needle".into();
        notes.refresh();
        let replacement = dir.join("replacement");
        std::fs::write(&replacement, "External replacement needle").unwrap();
        std::fs::rename(replacement, &target).unwrap();
        notes.editor.insert("Saved ");
        notes.edited();
        assert!(notes.open_indexed_result(target.clone()).is_err());
        assert_eq!(notes.editor.text, "Saved Current");
        assert_eq!(std::fs::read_to_string(&current).unwrap(), "Saved Current");
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "External replacement needle"
        );
        notes.refresh();
        let outside = dir.with_extension("outside.md");
        std::fs::write(&outside, "Outside must not open").unwrap();
        std::fs::remove_file(&target).unwrap();
        std::os::unix::fs::symlink(&outside, &target).unwrap();
        assert!(notes.open_indexed_result(target).is_err());
        assert_eq!(notes.editor.text, "Saved Current");
        std::fs::remove_file(outside).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn notebook_tag_filters_reconcile_external_metadata_changes() {
        let dir = std::env::temp_dir().join(format!("jwm-note-tags-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let tagged = dir.join("tagged.md");
        let plain = dir.join("plain.txt");
        std::fs::write(&tagged, "Tagged\nNeedle\n<!-- jwm-tags: work, 中文 -->\n").unwrap();
        std::fs::write(&plain, "Plain needle").unwrap();
        assert_eq!(
            scan_rows(&dir, "tag:work tag:中文 needle", || false),
            vec![(tagged.clone(), "Tagged".into())]
        );
        assert_eq!(scan_rows(&dir, "needle", || false).len(), 2);
        std::fs::write(&tagged, "Tagged\nNeedle\n<!-- jwm-tags: personal -->\n").unwrap();
        assert!(scan_rows(&dir, "tag:work", || false).is_empty());
        assert_eq!(
            scan_rows(&dir, "tag:personal", || false),
            vec![(tagged, "Tagged".into())]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn markdown_notes_are_created_discovered_and_searchable() {
        let dir = std::env::temp_dir().join(format!("jwm-markdown-notes-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let created = create_note(&dir).unwrap();
        assert_eq!(created.extension().unwrap(), "md");
        for name in ["plain.txt", "short.md", "long.MARKDOWN"] {
            std::fs::write(dir.join(name), "# Knowledge\nshared needle [[link]]").unwrap();
        }
        std::fs::write(dir.join("invalid.md"), b"invalid: \xff").unwrap();
        std::fs::write(dir.join("ignored.bin"), "needle").unwrap();
        let rows = scan_rows(&dir, "needle", || false);
        assert_eq!(rows.len(), 3);
        for (path, _) in rows {
            let (_, text) = TextFile::load(gio::File::for_path(path)).unwrap();
            assert_eq!(text, "# Knowledge\nshared needle [[link]]");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn new_note_saves_before_creation_and_refreshes_only_the_new_filter() {
        let dir = std::env::temp_dir().join(format!("jwm-new-note-bg-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let source = dir.join("source.txt");
        let decoy = dir.join("decoy.txt");
        std::fs::write(&source, "needle original").unwrap();
        std::fs::write(&decoy, "other note").unwrap();
        let mut notes = Notes::new(Some(source.clone())).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        notes.search.text = "needle".into();
        notes.refresh();
        assert_eq!(notes.rows, [(source.clone(), "needle original".into())]);
        let scans = notes.refreshes;
        let (send, ready) = mpsc::channel();
        notes.set_search_wake(Arc::new(move || {
            let _ = send.send(());
        }));

        notes.editor = Editor::new("needle saved".into());
        notes.edited();
        notes.new_note().unwrap();
        let created = notes.document.as_ref().unwrap().file.path().unwrap();
        assert_ne!(created, source);
        assert_eq!(std::fs::read(&created).unwrap(), b"");
        assert_eq!(std::fs::read(&source).unwrap(), b"needle saved");
        assert!(notes.editor.text.is_empty() && notes.search.text.is_empty());
        assert!(notes.search_pending());
        assert!(notes.current_rows().is_none() && !notes.painted_refresh());
        assert_eq!(notes.refreshes, scans);
        ready
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        assert!(notes.poll_search());
        assert!(notes.current_rows().is_some());
        assert_eq!(notes.rows.len(), 3);
        assert!(notes.rows.iter().any(|(p, _)| p == &decoy));

        notes.editor.insert("unsaved");
        notes.edited();
        std::fs::write(&created, "external replacement").unwrap();
        let paths = || std::fs::read_dir(&dir).unwrap().count();
        let entries = paths();
        assert!(notes.new_note().is_err());
        assert_eq!(paths(), entries);
        assert_eq!(notes.editor.text, "unsaved");
        assert!(notes.dirty && !notes.search_pending());
        assert_eq!(std::fs::read(&created).unwrap(), b"external replacement");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn new_note_keeps_the_saved_editor_and_old_filter_when_creation_fails() {
        let dir = std::env::temp_dir().join(format!("jwm-new-note-error-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let source = dir.join("source.txt");
        let occupied = dir.join("not-a-directory");
        std::fs::write(&source, "needle old").unwrap();
        std::fs::write(&occupied, "do not replace").unwrap();
        let mut notes = Notes::new(Some(source.clone())).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        notes.search.text = "needle".into();
        notes.refresh();
        let rows = notes.rows.clone();
        let scans = notes.refreshes;
        let (send, ready) = mpsc::channel();
        notes.set_search_wake(Arc::new(move || {
            let _ = send.send(());
        }));

        notes.directory = occupied.clone();
        notes.editor = Editor::new("needle saved".into());
        notes.edited();
        assert!(notes.new_note().is_err());
        assert_eq!(
            notes.document.as_ref().unwrap().file.path(),
            Some(source.clone())
        );
        assert_eq!(notes.editor.text, "needle saved");
        assert_eq!(std::fs::read(&source).unwrap(), b"needle saved");
        assert_eq!(std::fs::read(&occupied).unwrap(), b"do not replace");
        assert_eq!(notes.search.text, "needle");
        assert!(!notes.dirty);
        assert!(notes.painted_refresh() && notes.current_rows().is_none());
        assert_eq!(notes.rows, rows);
        assert_eq!(notes.refreshes, scans);
        ready
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        assert!(notes.poll_search());
        assert!(notes.current_rows().is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reloading_changed_external_text_keeps_the_logical_caret() {
        let dir = std::env::temp_dir().join(format!("jwm-reload-caret-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("external.txt");
        std::fs::write(&path, "old\r\n中e\u{301} suffix\r\nthird").unwrap();
        let mut notes = Notes::new(Some(path.clone())).unwrap();
        let old_caret = "old\n中e\u{301}".len();
        notes.editor.select(0..old_caret);
        assert_eq!(notes.editor.position(), (2, 3));

        let updated = "new header\r\n👩‍💻文 changed\r\nlast";
        std::fs::write(&path, updated).unwrap();
        assert!(notes.reload_external().unwrap());
        assert_eq!(notes.editor.position(), (2, 3));
        let caret = "new header\n👩‍💻文".len();
        assert_eq!(notes.editor.selection(), caret..caret);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), updated);
        assert!(!notes.dirty);

        std::fs::write(&path, "短").unwrap();
        assert!(notes.reload_external().unwrap());
        assert_eq!(notes.editor.position(), (1, 2));
        assert_eq!(notes.editor.selection(), "短".len().."短".len());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn explicit_save_persists_before_refreshing_notebook_off_the_event_loop() {
        let dir =
            std::env::temp_dir().join(format!("jwm-explicit-async-save-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let current = dir.join("current.txt");
        let external = dir.join("external.txt");
        std::fs::write(&current, "source text").unwrap();
        let mut notes = Notes::new(Some(current.clone())).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        notes.refresh();
        let synchronous_scans = notes.refreshes;

        let (wake, ready) = mpsc::channel();
        notes.set_search_wake(Arc::new(move || {
            let _ = wake.send(());
        }));
        notes.search.text = "needle".into();
        notes.update_query();
        ready
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        assert!(notes.current_rows().is_none());

        std::fs::write(&external, "Fresh needle note").unwrap();
        notes.editor.insert("needle ");
        notes.edited();
        notes.save_with_refresh().unwrap();
        assert_eq!(
            std::fs::read_to_string(&current).unwrap(),
            "needle source text"
        );
        assert_eq!(notes.status, "已保存");
        assert!(!notes.dirty && notes.due.is_none());
        assert_eq!(
            notes.refreshes, synchronous_scans,
            "save scanned the notebook on the event loop"
        );
        assert!(notes.current_rows().is_none());
        assert!(
            !notes.poll_search(),
            "pre-save results must not be published"
        );
        ready
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        assert!(notes.poll_search());
        assert!(notes.current_rows().is_some());
        assert_eq!(notes.rows.len(), 2);
        assert!(
            notes
                .rows
                .iter()
                .any(|(path, title)| path == &current && title == "needle source text")
        );
        assert!(notes.rows.iter().any(|(path, _)| path == &external));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn preview_never_unlocks_actions_or_replaces_a_newer_query() {
        use std::time::{Duration, Instant};
        let dir =
            std::env::temp_dir().join(format!("jwm-provisional-notes-{}", std::process::id()));
        let _owned = SearchTestCache(dir.clone());
        std::fs::create_dir(&dir).unwrap();
        let original = dir.join("original.md");
        std::fs::write(&original, "old-query source").unwrap();
        let mut notes = Notes::new(Some(original.clone())).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        notes.search.text = "old-query".into();
        notes.refresh();
        let settled = notes.current_rows().unwrap();

        let (wake, ready) = mpsc::channel();
        notes.set_search_wake(Arc::new(move || {
            let _ = wake.send(());
        }));
        let (old_tx, old_rx) = mpsc::channel();
        notes.search_active = Some(ActiveSearch {
            result: old_rx,
            cancelled: Arc::new(AtomicBool::new(false)),
        });
        old_tx
            .send(SearchUpdate::Preview(search::ProvisionalRows {
                rows: vec![(original.clone(), "old provisional".into())],
            }))
            .unwrap();
        assert!(notes.poll_search());
        assert_eq!(notes.provisional_titles(), ["old provisional"]);
        assert!(notes.search_pending());
        assert_ne!(notes.current_rows(), Some(settled));
        assert!(notes.current_rows().is_none());

        notes.search.text = "new-query".into();
        notes.update_query();
        assert!(notes.provisional_titles().is_empty());
        let new = dir.join("new.md");
        std::fs::write(&new, "new-query exact source").unwrap();
        old_tx
            .send(SearchUpdate::Preview(search::ProvisionalRows {
                rows: vec![(original, "old late preview".into())],
            }))
            .unwrap();
        old_tx
            .send(SearchUpdate::Final(Err("old late failure".into())))
            .unwrap();
        assert!(!notes.poll_search());
        assert!(notes.provisional_titles().is_empty());
        assert_ne!(notes.status, "old late failure");
        assert!(notes.current_rows().is_none());

        let deadline = Instant::now() + Duration::from_secs(3);
        while notes.current_rows().is_none() {
            ready
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            notes.poll_search();
        }
        assert_eq!(notes.rows, [(new.clone(), "new-query exact source".into())]);
        assert!(notes.provisional_titles().is_empty());
        notes.open_indexed_result(new.clone()).unwrap();
        assert_eq!(notes.document.as_ref().unwrap().file.path(), Some(new));
        assert_eq!(notes.editor.text, "new-query exact source");
    }

    #[test]
    fn autosave_persists_before_return_and_publishes_only_the_latest_search() {
        let dir = std::env::temp_dir().join(format!("jwm-autosave-worker-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let current = dir.join("current.txt");
        let other = dir.join("other.txt");
        std::fs::write(&current, "old title").unwrap();
        std::fs::write(&other, "another old title").unwrap();
        let mut notes = Notes::new(Some(current.clone())).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        notes.refresh();
        let sync_refreshes = notes.refreshes;
        let (send, ready) = mpsc::channel();
        notes.set_search_wake(Arc::new(move || {
            let _ = send.send(());
        }));
        let wait = || {
            ready
                .recv_timeout(std::time::Duration::from_secs(3))
                .unwrap()
        };

        notes.search.text = "old".into();
        notes.update_query();
        wait(); // Result is queued but not polled yet.

        notes.editor = Editor::new("intermediate title".into());
        notes.edited();
        notes.save_with_refresh().unwrap();
        assert!(!notes.dirty && notes.due.is_none());
        assert_eq!(
            std::fs::read_to_string(&current).unwrap(),
            "intermediate title"
        );
        assert_eq!(notes.status, "已保存");
        assert!(notes.current_rows().is_none());

        notes.search.text = "latest".into();
        notes.update_query();
        notes.editor = Editor::new("latest title".into());
        notes.edited();
        notes.save_with_refresh().unwrap();
        assert_eq!(std::fs::read_to_string(&current).unwrap(), "latest title");
        assert!(notes.current_rows().is_none());
        assert!(!notes.poll_search()); // Discard the old result and start the newest.
        assert!(notes.current_rows().is_none());
        wait();
        assert!(notes.poll_search());
        assert!(notes.current_rows().is_some());
        assert_eq!(notes.rows, vec![(current, "latest title".into())]);
        assert_eq!(notes.refreshes, sync_refreshes);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_autosave_keeps_settled_rows_painted_but_never_actions_an_outdated_filter() {
        let dir = std::env::temp_dir().join(format!("jwm-autosave-paint-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let current = dir.join("current.txt");
        std::fs::write(&current, "old title").unwrap();
        let mut notes = Notes::new(Some(current.clone())).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        notes.search.text = "old".into();
        notes.refresh();
        let (send, ready) = mpsc::channel();
        notes.set_search_wake(Arc::new(move || {
            let _ = send.send(());
        }));
        let wait = || {
            ready
                .recv_timeout(std::time::Duration::from_secs(3))
                .unwrap()
        };

        notes.editor = Editor::new("new title".into());
        notes.edited();
        notes.save_with_refresh().unwrap();
        assert!(notes.painted_refresh());
        assert_eq!(notes.rows, vec![(current.clone(), "old title".into())]);
        assert!(notes.current_rows().is_none());
        wait();

        notes.search.text = "new".into();
        notes.update_query();
        assert!(!notes.painted_refresh());
        assert!(!notes.poll_search());
        // A wake can now deliver a provisional update instead of final rows.
        // Under that interleaving, the old filter must still stay unavailable.
        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        while notes.current_rows().is_none() {
            ready
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("the newest filter must publish verified rows");
            notes.poll_search();
            assert!(!notes.painted_refresh());
        }
        assert_eq!(notes.search.text, "new");
        assert_eq!(notes.rows, vec![(current, "new title".into())]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn result_switch_opens_before_refresh_and_preserves_the_save_guard() {
        let dir = std::env::temp_dir().join(format!("jwm-result-worker-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let first = dir.join("first.txt");
        let second = dir.join("second.txt");
        let external = dir.join("external.txt");
        std::fs::write(&first, "first needle").unwrap();
        std::fs::write(&second, "second needle").unwrap();
        std::fs::write(&external, "not in the current filter").unwrap();
        let mut notes = Notes::new(Some(first.clone())).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        notes.search.text = "needle".into();
        notes.refresh();
        let original_rows = notes.rows.clone();
        let sync_refreshes = notes.refreshes;
        let (send, ready) = mpsc::channel();
        notes.set_search_wake(Arc::new(move || {
            let _ = send.send(());
        }));
        let wait = || {
            ready
                .recv_timeout(std::time::Duration::from_secs(3))
                .unwrap()
        };

        notes.editor = Editor::new("first needle saved".into());
        notes.edited();
        std::fs::write(&external, "external needle").unwrap();
        notes.open_result(second.clone()).unwrap();
        assert_eq!(notes.editor.text, "second needle");
        assert_eq!(
            std::fs::read_to_string(first).unwrap(),
            "first needle saved"
        );
        assert!(notes.painted_refresh());
        assert_eq!(notes.rows, original_rows);
        assert!(notes.current_rows().is_none());
        wait();
        assert!(notes.poll_search());
        assert!(notes.current_rows().is_some());
        assert!(notes.rows.iter().any(|(p, _)| p == &external));

        // A successful save followed by a failed load still schedules one scan.
        notes.editor = Editor::new("second needle saved".into());
        notes.edited();
        assert!(notes.open_result(dir.join("missing.txt")).is_err());
        assert_eq!(notes.editor.text, "second needle saved");
        assert!(!notes.dirty && notes.current_rows().is_none());
        assert_eq!(
            std::fs::read_to_string(&second).unwrap(),
            "second needle saved"
        );
        wait();
        assert!(notes.poll_search());
        assert!(
            notes
                .rows
                .iter()
                .any(|(p, t)| p == &second && t == "second needle saved")
        );

        // A conflict must prevent loading another note or scheduling a scan.
        notes.editor = Editor::new("unsaved text".into());
        notes.edited();
        std::fs::write(&second, "external replacement with more bytes").unwrap();
        assert!(notes.open_result(external).is_err());
        assert_eq!(notes.editor.text, "unsaved text");
        assert!(notes.dirty && notes.current_rows().is_some());
        assert_eq!(
            std::fs::read_to_string(&second).unwrap(),
            "external replacement with more bytes"
        );
        assert_eq!(notes.refreshes, sync_refreshes);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn open_result_refreshes_once_and_keeps_save_and_load_failures_distinct() {
        let dir = std::env::temp_dir().join(format!("jwm-note-switch-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let first = dir.join("first.txt");
        let second = dir.join("second.txt");
        let decoy = dir.join("decoy.txt");
        std::fs::write(&first, "First").unwrap();
        std::fs::write(&second, "Second needle").unwrap();
        std::fs::write(&decoy, "Different").unwrap();
        let mut notes = Notes::new(Some(first.clone())).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        notes.search.text = "needle".into();
        notes.refresh();
        let scans = notes.refreshes;

        notes.editor.insert("needle ");
        notes.edited();
        std::fs::write(&decoy, "Externally changed needle").unwrap();
        notes.open_result(second.clone()).unwrap();
        assert_eq!(notes.refreshes, scans + 1);
        assert_eq!(notes.editor.text, "Second needle");
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "needle First");
        assert!(notes.rows.iter().any(|(path, _)| path == &decoy));

        // A clean open also refreshes externally edited notes.
        std::fs::write(&decoy, "Removed from results").unwrap();
        notes.open_result(first.clone()).unwrap();
        assert_eq!(notes.refreshes, scans + 2);
        assert!(!notes.rows.iter().any(|(path, _)| path == &decoy));

        notes.editor.insert("new ");
        notes.edited();
        let missing = dir.join("missing.txt");
        assert!(notes.open_result(missing).is_err());
        assert_eq!(notes.refreshes, scans + 3);
        assert_eq!(
            notes.document.as_ref().unwrap().file.path(),
            Some(first.clone())
        );
        assert!(!notes.dirty);
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "new needle First");
        assert!(
            notes
                .rows
                .iter()
                .any(|(path, title)| path == &first && title == "new needle First")
        );

        notes.editor.insert("pending ");
        notes.edited();
        std::fs::write(&first, "external file replacement").unwrap();
        assert!(notes.open_result(second).is_err());
        assert_eq!(notes.refreshes, scans + 3);
        assert_eq!(
            notes.document.as_ref().unwrap().file.path(),
            Some(first.clone())
        );
        assert_eq!(notes.editor.text, "new pending needle First");
        assert!(notes.dirty);
        assert_eq!(
            std::fs::read_to_string(&first).unwrap(),
            "external file replacement"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn file_size_boundary_counts_bom_and_encoded_newlines() {
        let dir = std::env::temp_dir().join(format!("jwm-size-limit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let limit = MAX_TEXT_BYTES as usize;
        for bom in [false, true] {
            let path = dir.join(format!("boundary-{bom}.txt"));
            let body = "a".repeat(limit - if bom { 3 } else { 0 });
            let original = if bom {
                format!("\u{feff}{body}")
            } else {
                body.clone()
            };
            std::fs::write(&path, &original).unwrap();
            let (mut file, loaded) = TextFile::load(gio::File::for_path(&path)).unwrap();
            assert!(
                file.etag.is_some(),
                "local GIO stream must retain etag protection"
            );
            assert_eq!(loaded, body);
            file.save(&loaded).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
            let error = file.save(&format!("{loaded}x")).unwrap_err();
            assert!(matches!(error, SaveError::Other(message) if message.contains("8 MiB")));
            assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
            std::fs::write(&path, format!("{original}x")).unwrap();
            assert!(TextFile::load(gio::File::for_path(&path)).is_err());
        }
        // The editor holds LF but saving a uniform-CRLF document expands it.
        let path = dir.join("crlf.txt");
        std::fs::write(&path, "\u{feff}a\r\n").unwrap();
        let mut notes = Notes::new(Some(path.clone())).unwrap();
        notes.editor.select_all();
        let boundary = format!("{}\n", "a".repeat(limit - 5));
        notes.editor.insert(&boundary);
        notes.edited();
        notes.save().unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), MAX_TEXT_BYTES);
        assert_eq!(
            TextFile::load(gio::File::for_path(&path)).unwrap().1,
            boundary
        );
        let before = std::fs::read(&path).unwrap();
        notes.editor.insert("x");
        notes.edited();
        let text = notes.editor.text.clone();
        let revision = notes.editor.revision;
        assert!(notes.save().unwrap_err().contains("8 MiB"));
        let existing = dir.join("existing.txt");
        std::fs::write(&existing, "do not overwrite").unwrap();
        assert!(notes.save_as(&existing).is_err());
        assert_eq!(
            std::fs::read_to_string(&existing).unwrap(),
            "do not overwrite"
        );
        let absent = dir.join("absent.txt");
        assert!(notes.save_as(&absent).is_err());
        assert!(!absent.exists());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(notes.editor.text, text);
        assert_eq!(notes.editor.revision, revision);
        assert!(notes.dirty);
        // Recovery is possible without closing or discarding the document.
        notes.editor.select_all();
        notes.editor.insert("short\n");
        notes.edited();
        notes.save().unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), "\u{feff}short\r\n");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stale_metadata_cannot_bypass_read_limit_or_read_consistency() {
        let path = std::env::temp_dir().join(format!("jwm-read-race-{}.txt", std::process::id()));
        std::fs::write(&path, "old").unwrap();
        let result = TextFile::load_with_reader(gio::File::for_path(&path), |stream| {
            // Deterministically grow the same file after metadata/open/etag.
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_len(MAX_TEXT_BYTES + 1)
                .unwrap();
            read_limited(stream.into_read())
        });
        assert!(result.err().unwrap().contains("实际内容超过"));
        std::fs::write(&path, "old").unwrap();
        let result = TextFile::load_with_reader(gio::File::for_path(&path), |stream| {
            let replacement = path.with_extension("replacement");
            std::fs::write(&replacement, "new").unwrap();
            std::fs::rename(replacement, &path).unwrap();
            read_limited(stream.into_read())
        });
        assert!(result.err().unwrap().contains("读取期间"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        // Even a reader with no trustworthy metadata consumes only limit + 1.
        let mut reader = std::io::Cursor::new(vec![b'a'; MAX_TEXT_BYTES as usize + 2]);
        assert!(read_limited(&mut reader).is_err());
        assert_eq!(reader.position(), MAX_TEXT_BYTES + 1);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn load_save_preserves_mixed_line_endings_and_bom() {
        let dir = std::env::temp_dir().join(format!("jwm-mixed-eol-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (i, original) in [
            "a\r\nb\nc",
            "a\r\nb\nc\n",
            "a\r\nb\nc\r\n",
            "\u{feff}a\r\nb\nc",
            "\u{feff}a\r\nb\nc\n",
            "\u{feff}a\r\nb\nc\r\n",
            "a\r\nb\r\n",
            "a\nb\n",
        ]
        .iter()
        .enumerate()
        {
            let path = dir.join(format!("{i}.txt"));
            std::fs::write(&path, original).unwrap();
            let (mut file, text) = TextFile::load(gio::File::for_path(&path)).unwrap();
            file.save(&text).unwrap();
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                *original,
                "case {i}"
            );
            file.save(&format!("edit {text}")).unwrap();
            let (bom, body) = if let Some(body) = original.strip_prefix('\u{feff}') {
                ("\u{feff}", body)
            } else {
                ("", *original)
            };
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                format!("{bom}edit {body}")
            );
            let mut notes = Notes::new(Some(path.clone())).unwrap();
            let copy = dir.join(format!("{i}-copy.txt"));
            notes.save_as(&copy).unwrap();
            assert_eq!(std::fs::read(copy).unwrap(), std::fs::read(path).unwrap());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn editing_mixed_crlf_and_bare_cr_does_not_double_inserted_breaks() {
        let dir = std::env::temp_dir().join(format!("jwm-crlf-bare-cr-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("source.txt");
        let original = "\u{feff}甲\r\nsecond\rthird\r\n";
        std::fs::write(&source, original).unwrap();

        let (mut file, text) = TextFile::load(gio::File::for_path(&source)).unwrap();
        assert!(!file.crlf);
        assert_eq!(text, "甲\r\nsecond\rthird\r\n");
        let mut notes = Notes::new(Some(source.clone())).unwrap();
        notes.editor.select(0..0);
        notes.editor.insert("new\r\n");
        let expected = "\u{feff}new\r\n甲\r\nsecond\rthird\r\n";
        let copy = dir.join("copy.txt");
        notes.save_as(&copy).unwrap();
        file.save(&notes.editor.text).unwrap();
        assert_eq!(std::fs::read_to_string(copy).unwrap(), expected);
        assert_eq!(std::fs::read_to_string(source).unwrap(), expected);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_literal_crlf_pairs_select_windows_conversion_mode() {
        assert!(uses_only_crlf("甲\r\nb\r\n"));
        for other in ["none", "\r", "\n", "\r\r\n", "\r\n\r", "\r\n\n"] {
            assert!(!uses_only_crlf(other), "{other:?}");
        }
    }

    #[test]
    fn preserves_bom_and_windows_line_endings() {
        assert_eq!(
            encode_text("备忘\n第二行\n", true, true).unwrap(),
            "\u{feff}备忘\r\n第二行\r\n"
        );
    }

    #[test]
    fn conflict_copy_keeps_bytes_and_skips_long_name_and_symlink_collisions() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let directory =
            std::env::temp_dir().join(format!("jwm-notes-keep-conflict-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let source = directory.join(format!("{}.md", "备".repeat(83)));
        std::fs::write(&source, "\u{feff}first\r\nsecond\r\n").unwrap();
        let mut notes = Notes::new(Some(source.clone())).unwrap();
        notes.editor.text = "我的草稿\n第二行\n".into();
        notes.edited();

        let replacement = directory.join("replacement");
        std::fs::write(&replacement, "outside edit").unwrap();
        std::fs::rename(replacement, &source).unwrap();
        assert!(matches!(
            notes.save_with_refresh(),
            Err(SaveError::Conflict)
        ));

        let occupied = directory.join(recovery_name(&source, 1).unwrap());
        std::fs::write(&occupied, "keep existing").unwrap();
        let symlink_path = directory.join(recovery_name(&source, 2).unwrap());
        let missing = directory.join("not-created");
        symlink(&missing, &symlink_path).unwrap();

        let open_but_missing = directory.join(recovery_name(&source, 3).unwrap());
        let recovered = notes
            .keep_conflict_copy(|path| path == open_but_missing.as_path())
            .unwrap();
        assert!(!open_but_missing.exists());
        assert_eq!(
            recovered,
            directory.join(recovery_name(&source, 4).unwrap())
        );
        assert_eq!(recovered.extension().unwrap(), "md");
        assert!(recovered.file_name().unwrap().to_str().unwrap().len() <= 255);
        assert_eq!(
            std::fs::read_to_string(&recovered).unwrap(),
            "\u{feff}我的草稿\r\n第二行\r\n"
        );
        assert_eq!(
            recovered.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!notes.dirty);
        assert_eq!(
            notes.document.as_ref().unwrap().file.path().as_deref(),
            Some(recovered.as_path())
        );
        assert!(notes.status.contains(&*recovered.to_string_lossy()));
        notes.editor.text.push_str("再次保存\n");
        notes.edited();
        notes.save_with_refresh().unwrap();
        assert_eq!(
            std::fs::read_to_string(recovered).unwrap(),
            "\u{feff}我的草稿\r\n第二行\r\n再次保存\r\n"
        );
        assert_eq!(std::fs::read_to_string(&source).unwrap(), "outside edit");
        assert_eq!(std::fs::read_to_string(occupied).unwrap(), "keep existing");
        assert_eq!(std::fs::read_link(symlink_path).unwrap(), missing);
        assert!(!missing.exists());
        assert!(std::fs::read_dir(&directory).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".jwm-notes-")
        }));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn exhausted_recovery_names_leave_the_original_editor_dirty() {
        let directory =
            std::env::temp_dir().join(format!("jwm-notes-recovery-full-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let source = directory.join("active.txt");
        std::fs::write(&source, "old contents").unwrap();
        let mut notes = Notes::new(Some(source.clone())).unwrap();
        notes.editor.text = "unsaved edit".into();
        notes.edited();
        std::fs::write(&source, "other contents").unwrap();
        for index in 1..=64 {
            let path = directory.join(recovery_name(&source, index).unwrap());
            std::fs::write(path, "already occupied").unwrap();
        }

        assert!(notes.keep_conflict_copy(|_| false).is_err());
        assert!(notes.dirty);
        assert_eq!(notes.editor.text, "unsaved edit");
        assert_eq!(
            notes.document.as_ref().unwrap().file.path().as_deref(),
            Some(source.as_path())
        );
        assert_eq!(std::fs::read_to_string(&source).unwrap(), "other contents");
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 65);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn notes_are_private_unique_and_conflicting_edits_are_preserved() {
        use std::os::unix::fs::PermissionsExt;
        let directory = std::env::temp_dir().join(format!("jwm-notes-test-{}", std::process::id()));
        let path = create_note(&directory).unwrap();
        let second = create_note(&directory).unwrap();
        assert_ne!(path, second);
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let (mut document, _) = TextFile::load(gio::File::for_path(&path)).unwrap();
        document.save("购物清单\n牛奶").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "购物清单\n牛奶");
        // Atomic replacement guarantees a different inode/etag on all filesystems.
        let other = directory.join("other");
        std::fs::write(&other, "changed elsewhere").unwrap();
        std::fs::rename(other, &path).unwrap();
        assert!(document.save("would overwrite").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "changed elsewhere");
        std::fs::remove_dir_all(directory).unwrap();
    }
}

#[cfg(test)]
mod refresh_semantics_tests {
    use super::*;
    #[test]
    fn empty_query_preserves_validation_unicode_order_and_external_changes() {
        use std::{
            fs::{File, FileTimes},
            time::{Duration, SystemTime},
        };
        let dir =
            std::env::temp_dir().join(format!("jwm-refresh-semantics-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        struct Clean(PathBuf);
        impl Drop for Clean {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Clean(dir.clone());
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        let hidden = dir.join(".hidden.txt");
        std::fs::write(&a, "École Αθήνα 中文 ASCII\nbody").unwrap();
        std::fs::write(&b, "Other").unwrap();
        std::fs::write(&hidden, "Hidden title").unwrap();
        std::fs::write(dir.join("invalid.txt"), b"Valid title\ninvalid later: \xff").unwrap();
        std::fs::write(dir.join("ignored.bin"), "Not a managed note").unwrap();
        std::fs::create_dir(dir.join("directory.txt")).unwrap();
        File::create(dir.join("oversize.txt"))
            .unwrap()
            .set_len(MAX_TEXT_BYTES + 1)
            .unwrap();
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        for path in [&a, &b] {
            File::open(path)
                .unwrap()
                .set_times(FileTimes::new().set_modified(old))
                .unwrap();
        }
        File::open(&hidden)
            .unwrap()
            .set_times(FileTimes::new().set_modified(old + Duration::from_secs(1)))
            .unwrap();
        let mut notes = Notes::new(Some(a.clone())).unwrap();
        notes.managed = true;
        notes.directory = dir.clone();
        notes.refresh();
        assert_eq!(
            notes.rows.iter().map(|v| v.0.clone()).collect::<Vec<_>>(),
            vec![hidden.clone(), a.clone(), b.clone()]
        );
        for query in ["ascii", "éCOLE", "ΑΘΉΝΑ", "中文"] {
            notes.search.text = query.into();
            notes.refresh();
            assert_eq!(notes.rows.len(), 1, "{query}");
            assert_eq!(notes.rows[0].0, a);
        }
        std::fs::write(&a, "External replacement").unwrap();
        notes.search.text = "école".into();
        notes.refresh();
        assert!(notes.rows.is_empty());
        let renamed = dir.join("renamed.txt");
        std::fs::rename(&hidden, &renamed).unwrap();
        std::fs::remove_file(&b).unwrap();
        notes.search.text.clear();
        notes.refresh();
        assert_eq!(notes.rows.len(), 2);
        assert!(
            notes
                .rows
                .iter()
                .any(|v| v.0 == renamed && v.1 == "Hidden title")
        );
        assert!(
            notes
                .rows
                .iter()
                .any(|v| v.0 == a && v.1 == "External replacement")
        );
        assert!(!notes.rows.iter().any(|v| v.0 == hidden || v.0 == b));
    }
}
